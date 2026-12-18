//! Pure `#![no_std]`, `#![forbid(unsafe_code)]` WDDM VidPn Display Engine:
//! DCB output enumeration, EDID read, multi-monitor mode commit, primary surface & MPO3 flip,
//! scanline tracking, VSync/CRTC interrupts, DP-AUX, VRR/G-SYNC, and HDCP.

pub mod arch;
pub mod channels;
pub mod dcb;
pub mod dp_aux;
pub mod hdcp;
pub mod kms;
pub mod nvdisp_pushbuf;
pub mod outputs;
pub mod pmgr_i2c;
pub mod vidpn;
pub mod vrr_gsync;

pub use arch::DisplayProfile;

use crate::gpu::MmioAccess;
use dcb::{build_default_4k_edid, DcbDeviceType, DcbOutputEntry, MAX_DCB_OUTPUTS};
use hdcp::HdcpController;
use nv_win_abi::NvStatus;
use outputs::{BoardDisplayInfo, MAX_BOARD_OUTPUTS};
use vrr_gsync::VrrHeadState;

/// Maximum simultaneous WDDM VidPn heads/sources (`NVDisplay` 4 heads).
pub const MAX_DISPLAY_HEADS: usize = 4;

/// BAR0 offset of the VBIOS PROM (expansion ROM) window (`rom.rs::PROM_BASE`).
pub const PROM_BASE: u32 = 0x0030_0000;
/// Legacy 16-bit DCB table pointer word inside the PROM image (`+0x36`).
pub const PROM_DCB_PTR_OFF: usize = 0x36;
/// PROM window staged into the engine for DCB parsing (DCB + CCB + GPIO + connector tables).
pub const PROM_WINDOW_BYTES: usize = 0x4000;
/// Per-head cached EDID (base + one CTA extension = 256 B).
pub const EDID_CACHE_BYTES: usize = 256;
/// `D3DKMDT_VIDEO_OUTPUT_TECHNOLOGY` values used in `DXGK_CHILD_DESCRIPTOR`.
pub const VOT_DVI: u32 = 4;
pub const VOT_HDMI: u32 = 5;
pub const VOT_DISPLAYPORT_EXTERNAL: u32 = 10;
/// `DXGK_CHILD_DEVICE_HPD_AWARENESS` values.
pub const HPD_AWARENESS_POLLED: u32 = 3;
pub const HPD_AWARENESS_INTERRUPTIBLE: u32 = 4;
/// `DXGK_CONNECTION_STATUS` values for `DXGK_CONNECTION_CHANGE`.
pub const CONN_STATUS_UNINITIALIZED: u32 = 0;
pub const CONN_STATUS_TARGET_DISCONNECTED: u32 = 1;
pub const CONN_STATUS_TARGET_CONNECTED: u32 = 2;
/// Base `ChildUid`/VidPn target id of the first enumerated board output.
pub const CHILD_UID_BASE: u32 = 0x100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub bits_per_pixel: u32,
}

impl DisplayMode {
    pub const UHD_4K_60: Self = Self {
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        bits_per_pixel: 32,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VidPnHeadState {
    pub connected: bool,
    pub active: bool,
    pub visible: bool,
    pub target_uid: u32,
    pub mode: DisplayMode,
    pub primary_segment: u32,
    pub primary_address: u64,
    pub mpo_planes: u32,
    pub flip_count: u64,
    pub scanline: u32,
    interrupt_reasons: u32,
    pub vrr: VrrHeadState,
}

impl VidPnHeadState {
    pub const fn vsync_enabled(&self) -> bool {
        self.interrupt_reasons & 1 != 0
    }

    pub const fn new(uid: u32) -> Self {
        Self {
            connected: false,
            active: false,
            visible: false,
            target_uid: uid,
            mode: DisplayMode::UHD_4K_60,
            primary_segment: 0,
            primary_address: 0,
            mpo_planes: 0,
            flip_count: 0,
            scanline: 0,
            interrupt_reasons: 0,
            vrr: VrrHeadState::new(),
        }
    }
}

/// Core per-adapter WDDM VidPn display controller (zero heap, zero unsafe).
pub struct DisplayEngine {
    pub heads: [VidPnHeadState; MAX_DISPLAY_HEADS],
    // Track requests separately from the destination head masks. A VidPn
    // source may fan out to more than one head.
    source_heads: [u8; MAX_DISPLAY_HEADS],
    vsync_requests: u8,
    pub dcb_outputs: [DcbOutputEntry; MAX_DCB_OUTPUTS],
    pub dcb_count: usize,
    pub edid_block0: [u8; 128],
    pub hdcp: HdcpController,
    pub vidpn_commits: u64,
    // --- Real board plumbing (Phase B): VBIOS PROM/DCB, per-output connect/EDID/HPD ---
    /// Parsed VBIOS DCB board info (outputs + CCB i2c/aux ports + HPD GPIOs).
    pub board: BoardDisplayInfo,
    /// Staged PROM window (`PROM_BASE..PROM_BASE + PROM_WINDOW_BYTES`) used for DCB parsing.
    pub prom_window: [u8; PROM_WINDOW_BYTES],
    /// True when `board` was parsed from a real PROM image (false = synthetic fallback).
    pub prom_valid: bool,
    /// Per-output real connect state from the last `poll_outputs`.
    pub out_connected: [bool; MAX_BOARD_OUTPUTS],
    /// Per-output head index (`head_mask` bit) — 0xff when unassigned.
    pub out_head: [u8; MAX_BOARD_OUTPUTS],
    /// Per-output SOR index (`or_mask` bit) — 0xff when unassigned.
    pub out_sor: [u8; MAX_BOARD_OUTPUTS],
    /// Per-output SOR protocol (`SOR_PROTOCOL_*`).
    pub out_protocol: [u32; MAX_BOARD_OUTPUTS],
    /// Per-head cached real EDID (base + extension blocks).
    pub edid_cache: [[u8; EDID_CACHE_BYTES]; MAX_DISPLAY_HEADS],
    /// Valid bytes in `edid_cache[head]` (0 = no real EDID read yet).
    pub edid_len: [u16; MAX_DISPLAY_HEADS],
    /// Monotonic `ConnectionChangeId` for `DxgkDdiQueryConnectionChange`.
    pub connection_seq: u64,
    /// Last connect status reported per output (for change detection).
    pub last_reported: [u8; MAX_BOARD_OUTPUTS],
}

impl DisplayEngine {
    pub const fn new() -> Self {
        Self {
            source_heads: [0; MAX_DISPLAY_HEADS],
            vsync_requests: 0,
            heads: [
                VidPnHeadState::new(0x100),
                VidPnHeadState::new(0x101),
                VidPnHeadState::new(0x102),
                VidPnHeadState::new(0x103),
            ],
            dcb_outputs: [DcbOutputEntry::empty(); MAX_DCB_OUTPUTS],
            dcb_count: 0,
            edid_block0: [0u8; 128],
            hdcp: HdcpController::new(),
            vidpn_commits: 0,
            board: BoardDisplayInfo::empty(),
            prom_window: [0u8; PROM_WINDOW_BYTES],
            prom_valid: false,
            out_connected: [false; MAX_BOARD_OUTPUTS],
            out_head: [0xff; MAX_BOARD_OUTPUTS],
            out_sor: [0xff; MAX_BOARD_OUTPUTS],
            out_protocol: [0; MAX_BOARD_OUTPUTS],
            edid_cache: [[0u8; EDID_CACHE_BYTES]; MAX_DISPLAY_HEADS],
            edid_len: [0; MAX_DISPLAY_HEADS],
            connection_seq: 0,
            last_reported: [0; MAX_BOARD_OUTPUTS],
        }
    }

    /// Initializes a zero-filled `DisplayEngine` in-place (zero stack allocation).
    pub fn init_zeroed(&mut self) {
        for (i, h) in self.heads.iter_mut().enumerate() {
            *h = VidPnHeadState::new(0x100 + i as u32);
        }
        self.heads[0].connected = true;
        self.source_heads = [0; MAX_DISPLAY_HEADS];
        self.source_heads[0] = 1;
        self.vsync_requests = 0;
        build_default_4k_edid(&mut self.edid_block0);
        self.hdcp = HdcpController::new();
        self.dcb_count = 1;
        self.dcb_outputs[0] = DcbOutputEntry {
            valid: true,
            device_type: DcbDeviceType::Dp,
            head_mask: 0x0f,
            or_mask: 0x01,
            connector_index: 0,
            i2c_port: 0,
        };
        self.board = BoardDisplayInfo::empty();
        // fill() per element: no multi-KB by-value array temporaries (1024 B frame cap).
        self.prom_window.fill(0);
        self.prom_valid = false;
        self.out_connected = [false; MAX_BOARD_OUTPUTS];
        self.out_head = [0xff; MAX_BOARD_OUTPUTS];
        self.out_sor = [0xff; MAX_BOARD_OUTPUTS];
        self.out_protocol = [0; MAX_BOARD_OUTPUTS];
        for c in self.edid_cache.iter_mut() {
            c.fill(0);
        }
        self.edid_len = [0; MAX_DISPLAY_HEADS];
        self.connection_seq = 0;
        self.last_reported = [0; MAX_BOARD_OUTPUTS];
    }

    // ------------------------------------------------------------------
    // Real board plumbing: PROM/DCB enumeration, connect probe, EDID over DDC
    // ------------------------------------------------------------------

    /// Number of child video-output devices (`DxgkDdiStartDevice::NumberOfChildren`):
    /// one per real DCB output, or 1 for the synthetic fallback.
    pub const fn child_count(&self) -> usize {
        if self.prom_valid && self.board.outputs.output_count() > 0 {
            self.board.outputs.output_count()
        } else {
            1
        }
    }

    /// `ChildUid` of board output `idx` (`CHILD_UID_BASE + idx`).
    pub const fn child_uid(idx: usize) -> u32 {
        CHILD_UID_BASE + idx as u32
    }

    /// Number of VidPn sources (`DxgkDdiStartDevice::NumberOfVideoPresentSources`):
    /// distinct heads driven by board outputs (clamped to `1..=MAX_DISPLAY_HEADS`).
    pub fn source_count(&self) -> usize {
        if !self.prom_valid {
            return 1;
        }
        let mut mask = 0u8;
        let count = self.board.outputs.output_count();
        let mut i = 0usize;
        while i < count {
            let h = self.out_head.get(i).copied().unwrap_or(0xff);
            if h != 0xff && (h as usize) < MAX_DISPLAY_HEADS {
                mask |= 1 << h;
            }
            i += 1;
        }
        let n = mask.count_ones() as usize;
        if n == 0 {
            1
        } else {
            n
        }
    }

    /// Board output index for a `ChildUid`, if any.
    pub const fn output_index_for_uid(&self, uid: u32) -> Option<usize> {
        if uid < CHILD_UID_BASE {
            return None;
        }
        let idx = (uid - CHILD_UID_BASE) as usize;
        if idx < self.child_count() {
            Some(idx)
        } else {
            None
        }
    }

    /// `D3DKMDT_VIDEO_OUTPUT_TECHNOLOGY` for the child descriptor of output `idx`.
    pub fn interface_technology(&self, idx: usize) -> u32 {
        if self.prom_valid {
            if let Some(out) = self.board.outputs.get(idx) {
                if out.is_dp() {
                    return VOT_DISPLAYPORT_EXTERNAL;
                }
                if out.is_tmds() {
                    // TMDS carries HDMI on consumer boards (DCB has no separate HDMI flag).
                    return VOT_HDMI;
                }
                if out.is_lvds() {
                    return 6; // D3DKMDT_VOT_LVDS
                }
            }
        }
        VOT_DISPLAYPORT_EXTERNAL
    }

    /// `DXGK_CHILD_DEVICE_HPD_AWARENESS` for output `idx`: interruptible when the DCB
    /// GPIO table provides an HPD pin for this connector, polled otherwise.
    pub fn hpd_awareness(&self, idx: usize) -> u32 {
        if self.prom_valid && self.board.hpd_gpio_for_output(idx).is_some() {
            HPD_AWARENESS_INTERRUPTIBLE
        } else {
            HPD_AWARENESS_POLLED
        }
    }

    /// Reads the PROM window and parses the real VBIOS DCB board info. On any failure the
    /// synthetic single-DP fallback from `init_zeroed` stays in place (`prom_valid == false`).
    #[inline(never)]
    pub fn probe_board(
        &mut self,
        io: &mut impl MmioAccess,
        family: crate::gpu::chip_arch::ArchFamily,
    ) -> NvStatus {
        use outputs::BoardDisplayInfo;
        // Stage the PROM window (0x300000) dword-wise through the safe MMIO trait.
        let words = PROM_WINDOW_BYTES / 4;
        let mut w = 0usize;
        while w < words {
            let v = io.read32(PROM_BASE + (w as u32) * 4);
            if v == u32::MAX {
                return NvStatus::INSUFFICIENT_RESOURCES; // GPU lost / ROM window absent
            }
            self.prom_window[w * 4..w * 4 + 4].copy_from_slice(&v.to_le_bytes());
            w += 1;
        }
        let dcb_off = usize::from(u16::from_le_bytes([
            self.prom_window[PROM_DCB_PTR_OFF],
            self.prom_window[PROM_DCB_PTR_OFF + 1],
        ]));
        if dcb_off == 0 || dcb_off + 24 > PROM_WINDOW_BYTES {
            return NvStatus::INVALID_DATA;
        }
        // Parse directly into `self.board` (no by-value copy: 1024 B frame cap).
        // On any error the previous board stays unusable because prom_valid is cleared.
        self.prom_valid = false;
        if let Err(e) =
            BoardDisplayInfo::parse_into(&self.prom_window, dcb_off as u32, &mut self.board)
        {
            return e;
        }
        let profile = DisplayProfile::for_family(family);
        if self.board.outputs.output_count() == 0 {
            return NvStatus::INVALID_DATA;
        }
        if self.board.outputs.validate_heads(&profile).is_err() {
            return NvStatus::INVALID_DATA;
        }
        self.prom_valid = true;
        // Map outputs to heads/SORs/protocols and mirror into the legacy DCB array.
        let count = self.board.outputs.output_count();
        let mut i = 0usize;
        while i < count && i < MAX_DCB_OUTPUTS {
            let out = self.board.outputs.get(i).unwrap();
            self.out_head[i] = if out.entry.head_mask != 0 {
                out.entry.head_mask.trailing_zeros() as u8
            } else {
                0xff
            };
            self.out_sor[i] = if out.entry.or_mask != 0 {
                out.entry.or_mask.trailing_zeros() as u8
            } else {
                0xff
            };
            self.out_protocol[i] = self.board.or_protocol_for_output(i);
            self.dcb_outputs[i] = DcbOutputEntry {
                valid: true,
                device_type: out.device_type().unwrap_or(DcbDeviceType::Dp),
                head_mask: out.entry.head_mask,
                or_mask: out.entry.or_mask,
                connector_index: out.entry.connector_index,
                i2c_port: out.entry.i2c_port,
            };
            i += 1;
        }
        self.dcb_count = count;
        // Mirror connect state into head records (default disconnected until polled).
        let mut h = 0usize;
        while h < MAX_DISPLAY_HEADS {
            self.heads[h].target_uid = CHILD_UID_BASE + h as u32;
            self.heads[h].connected = false;
            h += 1;
        }
        i = 0;
        while i < count {
            let head = self.out_head[i];
            if head != 0xff && (head as usize) < MAX_DISPLAY_HEADS {
                self.heads[head as usize].target_uid = Self::child_uid(i);
            }
            i += 1;
        }
        NvStatus::OK
    }

    /// Real connect probe for output `idx`: DP outputs are probed with a native DP-AUX
    /// DPCD read (a present, HPD-asserted sink answers); TMDS/HDMI outputs are probed
    /// with a DDC I2C transaction to the EDID address `0x50` (NoAck = not connected).
    #[inline(never)]
    pub fn probe_connect(
        &mut self,
        io: &mut impl MmioAccess,
        idx: usize,
        delay: &mut impl FnMut(u32),
    ) -> bool {
        if !self.prom_valid {
            // Synthetic fallback: head 0 is "connected" (previous behavior).
            return idx == 0;
        }
        let Some(out) = self.board.outputs.get(idx) else {
            return false;
        };
        if out.is_dp() {
            if let Some(aux) = self.board.aux_port_for_output(idx) {
                let mut dpcd = [0u8; 4];
                if dp_aux::dp_aux_read(io, aux, 0x0000, &mut dpcd).is_ok() && dpcd[0] != 0 {
                    return true;
                }
            }
        }
        // DDC probe over PMGR I2C: read EDID block 0 and check the 8-byte header.
        let port = self.board.pmgr_i2c_port_for_output(idx).or_else(|| {
            let p = out.entry.i2c_port;
            if p != 0xf && p < pmgr_i2c::PMGR_I2C_MAX_PORTS as u8 {
                Some(p)
            } else {
                None
            }
        });
        if let Some(port) = port {
            let mut block = [0u8; pmgr_i2c::EDID_BLOCK_BYTES];
            if pmgr_i2c::i2c_read_edid_block(io, u32::from(port), 0, &mut block, delay).is_ok()
                && dcb::validate_edid_block(&block)
            {
                return true;
            }
        }
        false
    }

    /// Reads the real EDID for output `idx` into the head cache (PMGR I2C per DCB
    /// `i2c_port`, extension blocks included). Returns cached length (0 on failure).
    #[inline(never)]
    pub fn read_output_edid(
        &mut self,
        io: &mut impl MmioAccess,
        idx: usize,
        delay: &mut impl FnMut(u32),
    ) -> usize {
        let head = self.out_head[idx];
        if head == 0xff || (head as usize) >= MAX_DISPLAY_HEADS {
            return 0;
        }
        let Some(out) = self.board.outputs.get(idx) else {
            return 0;
        };
        let port = self.board.pmgr_i2c_port_for_output(idx).or_else(|| {
            let p = out.entry.i2c_port;
            if p != 0xf && p < pmgr_i2c::PMGR_I2C_MAX_PORTS as u8 {
                Some(p)
            } else {
                None
            }
        });
        let Some(port) = port else {
            return 0;
        };
        let mut buf = [0u8; EDID_CACHE_BYTES];
        match pmgr_i2c::i2c_read_edid(io, u32::from(port), &mut buf, delay) {
            Ok(n) if n >= pmgr_i2c::EDID_BLOCK_BYTES && dcb::validate_edid_block(&buf[..128]) => {
                let h = head as usize;
                self.edid_cache[h] = buf;
                self.edid_len[h] = n.min(EDID_CACHE_BYTES) as u16;
                self.edid_len[h] as usize
            }
            _ => 0,
        }
    }

    /// Polls every board output for connect state and refreshes the EDID cache of
    /// connected outputs. Called from `DxgkDdiStartDevice` and `DisplayDetectControl`.
    #[inline(never)]
    pub fn poll_outputs(&mut self, io: &mut impl MmioAccess, delay: &mut impl FnMut(u32)) {
        if !self.prom_valid {
            self.heads[0].connected = true;
            self.out_connected[0] = true;
            return;
        }
        let count = self.board.outputs.output_count();
        let mut i = 0usize;
        while i < count {
            let connected = self.probe_connect(io, i, delay);
            self.out_connected[i] = connected;
            if connected {
                self.read_output_edid(io, i, delay);
            }
            let head = self.out_head[i];
            if head != 0xff && (head as usize) < MAX_DISPLAY_HEADS {
                self.heads[head as usize].connected = connected;
            }
            i += 1;
        }
    }

    /// Serves `DxgkDdiQueryDeviceDescriptor` for child `uid`: real cached EDID of the
    /// mapped head when available, synthetic 4K EDID as documented last resort.
    #[inline(never)]
    pub fn read_child_edid(
        &self,
        uid: u32,
        offset: usize,
        out: &mut [u8],
    ) -> Result<usize, NvStatus> {
        let Some(idx) = self.output_index_for_uid(uid) else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        let head = if self.prom_valid {
            self.out_head.get(idx).copied().unwrap_or(0xff)
        } else {
            0
        };
        if (head as usize) < MAX_DISPLAY_HEADS {
            let len = self.edid_len[head as usize] as usize;
            if len >= 128 && offset < len {
                let n = out.len().min(len - offset);
                out[..n].copy_from_slice(&self.edid_cache[head as usize][offset..offset + n]);
                return Ok(n);
            }
        }
        // Last-resort fallback: synthetic EDID (only when the real DDC read failed).
        self.read_edid(offset, out)
    }

    /// Picks the next pending connection change for `DxgkDdiQueryConnectionChange`:
    /// returns `(change_id, target_uid, status)` or `None` when nothing changed.
    pub fn next_connection_change(&mut self) -> Option<(u64, u32, u32)> {
        let count = self.child_count();
        let mut i = 0usize;
        while i < count {
            let status = if self.out_connected.get(i).copied().unwrap_or(false) {
                CONN_STATUS_TARGET_CONNECTED
            } else {
                CONN_STATUS_TARGET_DISCONNECTED
            };
            let last = u32::from(self.last_reported.get(i).copied().unwrap_or(0));
            if status != last {
                self.last_reported[i] = status as u8;
                self.connection_seq = self.connection_seq.wrapping_add(1);
                return Some((self.connection_seq, Self::child_uid(i), status));
            }
            i += 1;
        }
        None
    }

    pub const fn is_mode_supported(mode: DisplayMode) -> bool {
        mode.width >= 640
            && mode.width <= 7680
            && mode.height >= 480
            && mode.height <= 4320
            && mode.refresh_hz >= 24
            && mode.refresh_hz <= 540
    }

    #[inline(never)]
    pub fn read_edid(&self, offset: usize, out: &mut [u8]) -> Result<usize, NvStatus> {
        if offset >= self.edid_block0.len() {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let n = out.len().min(self.edid_block0.len() - offset);
        out[..n].copy_from_slice(&self.edid_block0[offset..offset + n]);
        Ok(n)
    }

    #[inline(never)]
    pub fn commit_mode(&mut self, source_id: u32, mode: DisplayMode) -> NvStatus {
        let idx = source_id as usize;
        if idx >= MAX_DISPLAY_HEADS || !Self::is_mode_supported(mode) {
            return NvStatus::INVALID_ARGUMENT;
        }
        let h = &mut self.heads[idx];
        h.connected = true;
        h.active = true;
        h.visible = true;
        h.mode = mode;
        // The current mode commit binds each source to its matching head.
        self.source_heads[idx] = 1 << idx;
        self.vidpn_commits = self.vidpn_commits.saturating_add(1);
        NvStatus::OK
    }

    #[inline(never)]
    pub fn flip_primary(
        &mut self,
        source_id: u32,
        segment: u32,
        address: u64,
        planes: u32,
        mmio: Option<&mut impl MmioAccess>,
    ) -> NvStatus {
        let idx = source_id as usize;
        if idx >= MAX_DISPLAY_HEADS {
            return NvStatus::INVALID_ARGUMENT;
        }
        let h = &mut self.heads[idx];
        h.primary_segment = segment;
        h.primary_address = address;
        h.mpo_planes = planes.max(1);
        h.flip_count = h.flip_count.saturating_add(1);
        if h.vrr.enabled {
            if let Some(io) = mmio {
                let _ = h.vrr.release_frame(io, source_id as u8);
            }
        }
        NvStatus::OK
    }

    #[inline(never)]
    pub fn set_visibility(&mut self, source_id: u32, visible: bool) -> NvStatus {
        let idx = source_id as usize;
        if idx >= MAX_DISPLAY_HEADS {
            return NvStatus::INVALID_ARGUMENT;
        }
        self.heads[idx].visible = visible;
        NvStatus::OK
    }

    pub const ALL_SOURCES: u32 = 0xffff_fffd;

    /// Normal CRTC control path (621.01 14170e160). The all-source
    /// operation updates logical requests and head reasons independently.
    /// This records software state. Hardware registration is separate.
    #[inline(never)]
    pub fn control_vsync(&mut self, source_id: u32, enable: bool) -> NvStatus {
        let (sources, targets) = if source_id == Self::ALL_SOURCES {
            let mut sources = 0;
            let mut targets = 0;
            for (i, head) in self.heads.iter().enumerate() {
                if self.source_heads[i] != 0 {
                    sources |= 1 << i;
                }
                if head.connected {
                    targets |= 1 << i;
                }
            }
            (sources, targets)
        } else {
            let Some(&targets) = self.source_heads.get(source_id as usize) else {
                return NvStatus::INVALID_ARGUMENT;
            };
            if targets == 0 {
                return NvStatus::INVALID_ARGUMENT;
            }
            (1 << source_id, targets)
        };
        if enable {
            self.vsync_requests |= sources;
        } else {
            self.vsync_requests &= !sources;
        }
        for (i, head) in self.heads.iter_mut().enumerate() {
            if targets & (1 << i) != 0 {
                if enable {
                    head.interrupt_reasons |= 1;
                } else {
                    head.interrupt_reasons &= !1;
                }
            }
        }
        NvStatus::OK
    }

    pub fn any_vsync_enabled(&self) -> bool {
        self.heads.iter().any(VidPnHeadState::vsync_enabled)
    }

    /// Head bitmask whose VBLANK interrupt state `control_vsync(source_id, ..)`
    /// changes: connected heads for `ALL_SOURCES`, else the source's head mask.
    /// `None` when the source id is invalid. The kernel miniport uses this to
    /// arm/disarm the matching hardware interrupt-enable registers.
    pub fn vsync_target_mask(&self, source_id: u32) -> Option<u32> {
        if source_id == Self::ALL_SOURCES {
            let mut targets = 0u32;
            for (i, head) in self.heads.iter().enumerate() {
                if head.connected {
                    targets |= 1u32 << i;
                }
            }
            Some(targets)
        } else {
            let t = self.source_heads.get(source_id as usize).copied()?;
            if t == 0 {
                None
            } else {
                Some(u32::from(t))
            }
        }
    }

    /// Advances and returns `(scanline, in_vblank)` for `DxgkDdiGetScanLine`.
    #[inline(never)]
    pub fn get_scanline(&mut self, target_id: u32) -> Result<(u32, bool), NvStatus> {
        let idx = (target_id & 0x3) as usize;
        let h = &mut self.heads[idx];
        let vtotal = h.mode.height.max(1080) + 45;
        h.scanline = (h.scanline + 64) % vtotal;
        let in_vblank = h.scanline >= h.mode.height;
        Ok((h.scanline, in_vblank))
    }
}

impl Default for DisplayEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Wave 27 (Linux nvdriver PR #772): returns `true` for headless / display-fused-off SKUs
/// (e.g. CMP 40HX `0x1f0b`, CMP 70HX `0x248a`) that must skip GSP-RM display instance setup.
pub const fn is_display_fused_off(pci_device_id: u16) -> bool {
    matches!(pci_device_id, 0x1f0b | 0x248a)
}

/// Wave 27 (Linux nvdriver PR #820): patches a 128-byte virtual EDID base block so the
/// monitor range descriptor advertises range limits only (`[0x52] = 0x01`, no default GTF)
/// and updates the EDID checksum at `[0x7f]`.
pub fn normalize_virtual_edid_range_limits(edid: &mut [u8; 128]) {
    edid[0x52] = 0x01;
    let sum: u8 = edid[..127].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    edid[0x7f] = 0u8.wrapping_sub(sum);
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use dcb::{parse_dcb4x, validate_edid_block, DCB_SIGNATURE};
    use dp_aux::{
        dp_aux_read, is_link_trained, DpcdCaps, DP_AUX_CTRL, DP_AUX_DATA_IN_0, DP_AUX_STAT,
        DP_AUX_STAT_REPLY_ACK, NV_PMGR_DP_AUX_BASE, NV_PMGR_DP_AUX_STRIDE,
    };
    use std::vec::Vec;
    use vrr_gsync::{NV_PDISP_RG_VRR_RELEASE_BASE, VRR_RELEASE_TRIGGER_BIT};

    struct MockDispMmio {
        last_vrr_reg: u32,
        last_vrr_val: u32,
    }
    impl MmioAccess for MockDispMmio {
        fn read32(&self, offset: u32) -> u32 {
            if offset == NV_PMGR_DP_AUX_BASE + DP_AUX_CTRL {
                0
            } else if offset == NV_PMGR_DP_AUX_BASE + DP_AUX_STAT {
                DP_AUX_STAT_REPLY_ACK
            } else if offset == NV_PMGR_DP_AUX_BASE + DP_AUX_DATA_IN_0 {
                u32::from_le_bytes([0x14, 0x1e, 0x84, 0x01]) // DPCD 1.4, HBR3, 4 lanes
            } else {
                0
            }
        }
        fn write32(&mut self, offset: u32, value: u32) {
            if offset >= NV_PDISP_RG_VRR_RELEASE_BASE {
                self.last_vrr_reg = offset;
                self.last_vrr_val = value;
            }
        }
    }

    #[test]
    fn vsync_preserves_other_head_reasons_and_fans_out() {
        let mut disp = DisplayEngine::new();
        disp.init_zeroed();
        disp.heads[2].connected = true;
        disp.heads[2].interrupt_reasons = 4;
        disp.source_heads[0] = 0b0101;
        assert_eq!(disp.control_vsync(0, true), NvStatus::OK);
        assert_eq!(disp.vsync_requests, 1);
        assert!(disp.heads[0].vsync_enabled());
        assert_eq!(disp.heads[2].interrupt_reasons, 5);
        // A head index is not automatically a valid source.
        assert_eq!(disp.control_vsync(2, false), NvStatus::INVALID_ARGUMENT);
        assert_eq!(disp.heads[2].interrupt_reasons, 5);
        assert_eq!(
            disp.control_vsync(DisplayEngine::ALL_SOURCES, false),
            NvStatus::OK
        );
        assert_eq!(disp.heads[2].interrupt_reasons, 4);
        assert_eq!(disp.vsync_requests, 0);
        assert!(!disp.any_vsync_enabled());
    }

    #[test]
    fn wave11_multi_monitor_4k_vrr_modeset_flip_edid_dcb_and_dp_aux() {
        let mut mmio = MockDispMmio {
            last_vrr_reg: 0,
            last_vrr_val: 0,
        };
        let mut disp = DisplayEngine::new();
        disp.init_zeroed();

        // 1. EDID 1.4 checksum valid & readable
        let mut edid = [0u8; 128];
        assert_eq!(disp.read_edid(0, &mut edid), Ok(128));
        assert!(validate_edid_block(&edid));

        // 2. DP-AUX DPCD 1.4 HBR3 x4 read + CR/EQ training check
        let mut dpcd = [0u8; 4];
        assert_eq!(dp_aux_read(&mut mmio, 0, 0x0000, &mut dpcd), Ok(4));
        let caps = DpcdCaps::parse(&dpcd);
        assert_eq!(caps.dpcd_rev, 0x14);
        assert_eq!(caps.max_lane_count, 4);
        assert!(caps.enhanced_framing);
        assert!(is_link_trained(4, 0x77, 0x77, 0x01));

        // 3. Synthetic VBIOS DCB 4.x parse (DP + TMDS)
        let mut vbios = [0u8; 64];
        vbios[0] = 0x41; // DCB 4.1
        vbios[1] = 24; // header len
        vbios[2] = 2; // 2 entries
        vbios[3] = 8; // entry size
        vbios[6..10].copy_from_slice(&DCB_SIGNATURE.to_le_bytes());
        vbios[24..28].copy_from_slice(&(0x0100_0f06u32).to_le_bytes()); // DP
        vbios[32..36].copy_from_slice(&(0x0200_1f12u32).to_le_bytes()); // TMDS
        let mut outputs = [DcbOutputEntry::empty(); MAX_DCB_OUTPUTS];
        assert_eq!(parse_dcb4x(&vbios, 0, &mut outputs), Ok(2));
        assert_eq!(outputs[0].device_type, DcbDeviceType::Dp);
        assert_eq!(outputs[1].device_type, DcbDeviceType::Tmds);

        // 4. Multi-monitor 4K 240Hz VRR + 4K 60Hz commit + MPO3 flip + VRR trigger + scanline
        let mode_vrr = DisplayMode {
            width: 3840,
            height: 2160,
            refresh_hz: 240,
            bits_per_pixel: 32,
        };
        assert_eq!(disp.commit_mode(0, mode_vrr), NvStatus::OK);
        assert_eq!(disp.commit_mode(1, DisplayMode::UHD_4K_60), NvStatus::OK);
        assert_eq!(disp.heads[0].vrr.configure(48, 240, None), NvStatus::OK);
        assert_eq!(
            disp.flip_primary(0, 2, 0x0010_0000, 3, Some(&mut mmio)),
            NvStatus::OK
        );
        assert_eq!(mmio.last_vrr_reg, NV_PDISP_RG_VRR_RELEASE_BASE);
        assert_eq!(mmio.last_vrr_val, VRR_RELEASE_TRIGGER_BIT);
        assert_eq!(disp.heads[0].flip_count, 1);
        assert_eq!(disp.heads[0].mpo_planes, 3);
        assert_eq!(disp.control_vsync(0, true), NvStatus::OK);
        assert!(disp.heads[0].vsync_enabled());
        let (sl, _) = disp.get_scanline(0).unwrap();
        assert_eq!(sl, 64);

        // 5. HDCP 2.2 head authentication
        assert_eq!(disp.hdcp.load_decrypted_keys(true), NvStatus::OK);
        assert_eq!(
            disp.hdcp
                .authenticate_head(0, hdcp::HdcpVersion::Hdcp22, [0; 5]),
            NvStatus::OK
        );
    }

    #[test]
    fn wave27_pr772_and_pr820_display_helpers() {
        assert!(is_display_fused_off(0x1f0b)); // CMP 40HX
        assert!(is_display_fused_off(0x248a)); // CMP 70HX
        assert!(!is_display_fused_off(0x2b85)); // RTX 5090
        let mut edid = [0u8; 128];
        edid[0] = 0x00;
        edid[1] = 0xff;
        edid[0x52] = 0x00;
        normalize_virtual_edid_range_limits(&mut edid);
        assert_eq!(edid[0x52], 0x01);
        let sum: u8 = edid.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(sum, 0);
    }

    #[test]
    fn wave28_pr828_edid12_standard_timing_aspect_ratio() {
        // 0x81 = (129 + 31) * 8 = 1280px wide, aspect=0, refresh=0 -> 60 Hz
        assert_eq!(
            dcb::decode_edid_standard_timing(0x81, 0x00, 1, 2),
            Some((1280, 1280, 60))
        );
        assert_eq!(
            dcb::decode_edid_standard_timing(0x81, 0x00, 1, 3),
            Some((1280, 800, 60))
        );
        assert_eq!(
            dcb::decode_edid_standard_timing(0x81, 0x40, 1, 3),
            Some((1280, 960, 60))
        );
        assert_eq!(
            dcb::decode_edid_standard_timing(0x81, 0x80, 1, 3),
            Some((1280, 1024, 60))
        );
        assert_eq!(
            dcb::decode_edid_standard_timing(0x81, 0xc0, 1, 4),
            Some((1280, 720, 60))
        );
        assert_eq!(dcb::decode_edid_standard_timing(0x01, 0x01, 1, 3), None);
    }

    // ------------------------------------------------------------------
    // Phase B [T]: real board probe (PROM/DCB), connect probe, DDC EDID,
    // connection-change reporting. All offline against MockMmio.
    // ------------------------------------------------------------------

    use crate::gpu::chip_arch::ArchFamily;
    use nvdisp_pushbuf::{SOR_PROTOCOL_DP_A, SOR_PROTOCOL_SINGLE_TMDS_A};
    use pmgr_i2c::tests::MockBitbangBus;

    /// Synthetic 0x4000-byte VBIOS PROM image: DCB 4.1 at 0x100 with a DP output
    /// (head 0, SOR 0, CCB[0] = i2c port 2 + aux port 0) and a TMDS/HDMI output
    /// (head 1, SOR 1, CCB[1] = i2c port 1), HOTPLUG_A/B GPIOs, connector table.
    fn build_synthetic_prom() -> [u8; PROM_WINDOW_BYTES] {
        let mut img = [0u8; PROM_WINDOW_BYTES];
        let dcb = 0x100usize;
        let i2c_ptr = 0x200usize;
        let gpio_ptr = 0x240usize;
        let conn_ptr = 0x280usize;
        img[PROM_DCB_PTR_OFF..PROM_DCB_PTR_OFF + 2].copy_from_slice(&(dcb as u16).to_le_bytes());
        img[dcb] = 0x41; // DCB 4.1
        img[dcb + 1] = 24; // hdr_len
        img[dcb + 2] = 3; // entry_count
        img[dcb + 3] = 8; // entry_size
        img[dcb + 4..dcb + 6].copy_from_slice(&(i2c_ptr as u16).to_le_bytes());
        img[dcb + 6..dcb + 10].copy_from_slice(&DCB_SIGNATURE.to_le_bytes());
        img[dcb + 10..dcb + 12].copy_from_slice(&(gpio_ptr as u16).to_le_bytes());
        img[dcb + 20..dcb + 22].copy_from_slice(&(conn_ptr as u16).to_le_bytes());
        let e = dcb + 24;
        // DP: dev_type 6, i2c_port(CCB idx) 0, head_mask 1, conn 0, or_mask 1, sor_link 1.
        let dp_path = 6u32 | (1 << 8) | (1 << 24);
        let dp_caps = 1u32 << 4;
        img[e..e + 4].copy_from_slice(&dp_path.to_le_bytes());
        img[e + 4..e + 8].copy_from_slice(&dp_caps.to_le_bytes());
        // TMDS: dev_type 2, i2c_port(CCB idx) 1, head_mask 2, conn 1, or_mask 2.
        let tmds_path = 2u32 | (1 << 4) | (2 << 8) | (1 << 12) | (2 << 24);
        img[e + 8..e + 12].copy_from_slice(&tmds_path.to_le_bytes());
        img[e + 12..e + 16].copy_from_slice(&0u32.to_le_bytes());
        img[e + 16..e + 20].copy_from_slice(&0x0eu32.to_le_bytes()); // EOL
                                                                     // CCB 4.1 table at i2c_ptr.
        img[i2c_ptr] = 0x41;
        img[i2c_ptr + 1] = 4;
        img[i2c_ptr + 2] = 2;
        img[i2c_ptr + 3] = 4;
        img[i2c_ptr + 4..i2c_ptr + 8].copy_from_slice(&2u32.to_le_bytes()); // CCB0: i2c 2, aux 0
        img[i2c_ptr + 8..i2c_ptr + 12].copy_from_slice(&(1u32 | (0x1f << 5)).to_le_bytes()); // CCB1: i2c 1 only
                                                                                             // GPIO 4.1 table at gpio_ptr (5-byte entries).
        img[gpio_ptr] = 0x41;
        img[gpio_ptr + 1] = 4;
        img[gpio_ptr + 2] = 2;
        img[gpio_ptr + 3] = 5;
        let g0 = 0x1eu32 | (0x07u32 << 8); // HOTPLUG_A, pin 0x1e
        img[gpio_ptr + 4..gpio_ptr + 8].copy_from_slice(&g0.to_le_bytes());
        img[gpio_ptr + 8] = 0x40; // on_data = 1 (active high)
        let g1 = 0x1fu32 | (0x08u32 << 8); // HOTPLUG_B, pin 0x1f
        img[gpio_ptr + 9..gpio_ptr + 13].copy_from_slice(&g1.to_le_bytes());
        img[gpio_ptr + 13] = 0x40;
        // Connector table at conn_ptr.
        img[conn_ptr] = 1;
        img[conn_ptr + 1] = 4;
        img[conn_ptr + 2] = 2;
        img[conn_ptr + 3] = 4;
        img[conn_ptr + 4..conn_ptr + 8].copy_from_slice(&(0x0bu32 | (1 << 12)).to_le_bytes()); // DP, hp bit0
        img[conn_ptr + 8..conn_ptr + 12].copy_from_slice(&(0x05u32 | (2 << 12)).to_le_bytes()); // HDMI, hp bit1 (HOTPLUG_B)
        img
    }

    /// Combined mock BAR0: PROM window + DP-AUX block + PMGR I2C bit-bang buses.
    struct BoardMmio {
        prom: [u8; PROM_WINDOW_BYTES],
        buses: Vec<MockBitbangBus>,
        aux_present: bool,
        dpcd_word: u32,
    }

    impl BoardMmio {
        fn new(prom: [u8; PROM_WINDOW_BYTES]) -> Self {
            Self {
                prom,
                buses: Vec::new(),
                aux_present: true,
                // DPCD 0x00..: rev 1.4, max link rate HBR3 (0x1e), max lanes 4.
                dpcd_word: u32::from_le_bytes([0x14, 0x1e, 0x84, 0x01]),
            }
        }
    }

    impl MmioAccess for BoardMmio {
        fn read32(&self, offset: u32) -> u32 {
            if (PROM_BASE..PROM_BASE + PROM_WINDOW_BYTES as u32).contains(&offset) {
                let o = (offset - PROM_BASE) as usize;
                return u32::from_le_bytes([
                    self.prom[o],
                    self.prom[o + 1],
                    self.prom[o + 2],
                    self.prom[o + 3],
                ]);
            }
            if (NV_PMGR_DP_AUX_BASE..NV_PMGR_DP_AUX_BASE + 4 * NV_PMGR_DP_AUX_STRIDE)
                .contains(&offset)
            {
                return match (offset - NV_PMGR_DP_AUX_BASE) % NV_PMGR_DP_AUX_STRIDE {
                    DP_AUX_CTRL => 0, // TRANSACTREQ clear -> transaction complete
                    DP_AUX_STAT => {
                        if self.aux_present {
                            DP_AUX_STAT_REPLY_ACK
                        } else {
                            dp_aux::DP_AUX_STAT_TIMEOUT
                        }
                    }
                    DP_AUX_DATA_IN_0 => self.dpcd_word,
                    _ => 0,
                };
            }
            for b in &self.buses {
                if b.ovr_reg == offset {
                    return b.read32(offset);
                }
            }
            0
        }
        fn write32(&mut self, offset: u32, value: u32) {
            if (NV_PMGR_DP_AUX_BASE..NV_PMGR_DP_AUX_BASE + 4 * NV_PMGR_DP_AUX_STRIDE)
                .contains(&offset)
                || (PROM_BASE..PROM_BASE + PROM_WINDOW_BYTES as u32).contains(&offset)
            {
                return;
            }
            for b in &mut self.buses {
                if b.ovr_reg == offset {
                    b.write32(offset, value);
                }
            }
        }
    }

    /// A checksum-valid 128-byte EDID with zero extension blocks.
    fn valid_edid_128() -> [u8; 128] {
        let mut e = [0u8; 128];
        build_default_4k_edid(&mut e);
        e[126] = 0;
        let sum = e[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        e[127] = 0u8.wrapping_sub(sum);
        assert!(validate_edid_block(&e));
        e
    }

    #[test]
    fn phase_e_vsync_target_mask_matches_control_vsync_targets() {
        let mut disp = DisplayEngine::new();
        disp.init_zeroed();
        disp.heads[0].connected = true;
        disp.heads[2].connected = true;
        // ALL_SOURCES -> connected heads only.
        assert_eq!(
            disp.vsync_target_mask(DisplayEngine::ALL_SOURCES),
            Some(0b101)
        );
        // Specific source: source_heads[id] is the head bitmask; 0 -> invalid.
        disp.source_heads[1] = 0b010;
        assert_eq!(disp.vsync_target_mask(1), Some(0b010));
        assert_eq!(disp.vsync_target_mask(3), None);
        assert_eq!(disp.vsync_target_mask(9), None);
        // control_vsync applies the enable to exactly the masked heads.
        assert_eq!(disp.control_vsync(1, true), NvStatus::OK);
        assert!(disp.heads[1].vsync_enabled());
        assert!(!disp.heads[0].vsync_enabled());
        assert_eq!(disp.control_vsync(3, true), NvStatus::INVALID_ARGUMENT);
    }

    #[test]
    fn phase_b_probe_board_parses_synthetic_vbios_dcb() {
        let mut mmio = BoardMmio::new(build_synthetic_prom());
        let mut disp = DisplayEngine::new();
        disp.init_zeroed();
        assert_eq!(
            disp.probe_board(&mut mmio, ArchFamily::Blackwell2),
            NvStatus::OK
        );
        assert!(disp.prom_valid);
        assert_eq!(disp.child_count(), 2);
        assert_eq!(disp.source_count(), 2);
        assert_eq!(disp.out_head[0], 0);
        assert_eq!(disp.out_head[1], 1);
        assert_eq!(disp.out_sor[0], 0);
        assert_eq!(disp.out_sor[1], 1);
        assert_eq!(disp.out_protocol[0], SOR_PROTOCOL_DP_A);
        assert_eq!(disp.out_protocol[1], SOR_PROTOCOL_SINGLE_TMDS_A);
        assert_eq!(disp.interface_technology(0), VOT_DISPLAYPORT_EXTERNAL);
        assert_eq!(disp.interface_technology(1), VOT_HDMI);
        assert_eq!(disp.hpd_awareness(0), HPD_AWARENESS_INTERRUPTIBLE);
        assert_eq!(disp.hpd_awareness(1), HPD_AWARENESS_INTERRUPTIBLE);
        assert_eq!(DisplayEngine::child_uid(0), CHILD_UID_BASE);
        assert_eq!(disp.output_index_for_uid(CHILD_UID_BASE + 1), Some(1));
        assert_eq!(disp.output_index_for_uid(CHILD_UID_BASE + 5), None);
        assert_eq!(disp.dcb_count, 2);
        assert_eq!(disp.dcb_outputs[0].device_type, DcbDeviceType::Dp);
        assert_eq!(disp.dcb_outputs[1].device_type, DcbDeviceType::Tmds);
        // Head records get the output uids.
        assert_eq!(disp.heads[0].target_uid, CHILD_UID_BASE);
        assert_eq!(disp.heads[1].target_uid, CHILD_UID_BASE + 1);
    }

    #[test]
    fn phase_b_probe_board_rejects_lost_rom_window() {
        struct LostMmio;
        impl MmioAccess for LostMmio {
            fn read32(&self, _offset: u32) -> u32 {
                u32::MAX
            }
            fn write32(&mut self, _offset: u32, _value: u32) {}
        }
        let mut disp = DisplayEngine::new();
        disp.init_zeroed();
        assert_eq!(
            disp.probe_board(&mut LostMmio, ArchFamily::Blackwell2),
            NvStatus::INSUFFICIENT_RESOURCES
        );
        assert!(!disp.prom_valid);
        // Synthetic fallback stays: 1 child / 1 source / DP, polled HPD.
        assert_eq!(disp.child_count(), 1);
        assert_eq!(disp.source_count(), 1);
        assert_eq!(disp.interface_technology(0), VOT_DISPLAYPORT_EXTERNAL);
        assert_eq!(disp.hpd_awareness(0), HPD_AWARENESS_POLLED);
    }

    #[test]
    fn phase_b_poll_outputs_real_aux_ddc_edid_and_connection_changes() {
        let mut mmio = BoardMmio::new(build_synthetic_prom());
        let edid = valid_edid_128();
        let mut bus1 = MockBitbangBus::new(1); // TMDS DDC
        bus1.edid[..128].copy_from_slice(&edid);
        let mut bus2 = MockBitbangBus::new(2); // DP DDC (CCB i2c port 2)
        bus2.edid[..128].copy_from_slice(&edid);
        mmio.buses.push(bus1);
        mmio.buses.push(bus2);

        let mut disp = DisplayEngine::new();
        disp.init_zeroed();
        assert_eq!(
            disp.probe_board(&mut mmio, ArchFamily::Blackwell2),
            NvStatus::OK
        );
        disp.poll_outputs(&mut mmio, &mut |_| {});
        // DP output connected via AUX DPCD probe; TMDS via DDC block0.
        assert!(disp.out_connected[0]);
        assert!(disp.out_connected[1]);
        assert!(disp.heads[0].connected && disp.heads[1].connected);
        // Real EDID cached per head over PMGR I2C bit-bang.
        assert_eq!(disp.edid_len[0] as usize, 128);
        assert_eq!(disp.edid_len[1] as usize, 128);
        assert_eq!(&disp.edid_cache[0][..128], &edid);
        assert_eq!(&disp.edid_cache[1][..128], &edid);
        // QueryDeviceDescriptor path serves the real EDID (full + offset reads).
        let mut buf = [0u8; 256];
        let n = disp
            .read_child_edid(DisplayEngine::child_uid(0), 0, &mut buf)
            .unwrap();
        assert_eq!(n, 128);
        assert_eq!(&buf[..128], &edid);
        let blk: [u8; 128] = buf[..128].try_into().unwrap();
        assert!(validate_edid_block(&blk));
        let mut tail = [0u8; 16];
        assert_eq!(
            disp.read_child_edid(DisplayEngine::child_uid(0), 112, &mut tail),
            Ok(16)
        );
        assert_eq!(&tail, &edid[112..128]);
        // Unknown uid -> INVALID_ARGUMENT.
        assert_eq!(
            disp.read_child_edid(0xdead, 0, &mut buf),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        // Connection changes: two connects in order, then none.
        assert_eq!(
            disp.next_connection_change(),
            Some((1, CHILD_UID_BASE, CONN_STATUS_TARGET_CONNECTED))
        );
        assert_eq!(
            disp.next_connection_change(),
            Some((2, CHILD_UID_BASE + 1, CONN_STATUS_TARGET_CONNECTED))
        );
        assert_eq!(disp.next_connection_change(), None);
        // Unplug the TMDS sink (bus poisoned) -> re-poll -> disconnect change.
        mmio.buses[0].poison = true;
        disp.poll_outputs(&mut mmio, &mut |_| {});
        assert!(disp.out_connected[0]);
        assert!(!disp.out_connected[1]);
        assert_eq!(
            disp.next_connection_change(),
            Some((3, CHILD_UID_BASE + 1, CONN_STATUS_TARGET_DISCONNECTED))
        );
        assert_eq!(disp.next_connection_change(), None);
    }

    #[test]
    fn phase_b_ddc_fallback_and_synthetic_edid_last_resort() {
        // AUX dead (HPD low): DP still probed via DDC on its CCB i2c port.
        let mut mmio = BoardMmio::new(build_synthetic_prom());
        mmio.aux_present = false;
        let edid = valid_edid_128();
        let mut bus2 = MockBitbangBus::new(2);
        bus2.edid[..128].copy_from_slice(&edid);
        mmio.buses.push(bus2); // only port 2 present; port 1 (TMDS) has no sink
        let mut disp = DisplayEngine::new();
        disp.init_zeroed();
        assert_eq!(
            disp.probe_board(&mut mmio, ArchFamily::Blackwell2),
            NvStatus::OK
        );
        disp.poll_outputs(&mut mmio, &mut |_| {});
        assert!(disp.out_connected[0]); // DP via DDC fallback
        assert!(!disp.out_connected[1]); // TMDS: no ACK on port 1
        assert_eq!(disp.edid_len[0] as usize, 128);
        assert_eq!(disp.edid_len[1], 0);
        // Disconnected child without a real EDID -> documented synthetic fallback.
        let mut buf = [0u8; 128];
        let n = disp
            .read_child_edid(DisplayEngine::child_uid(1), 0, &mut buf)
            .unwrap();
        assert_eq!(n, 128);
        assert_eq!(&buf[..8], &[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        assert!(validate_edid_block(&buf));
    }
}
