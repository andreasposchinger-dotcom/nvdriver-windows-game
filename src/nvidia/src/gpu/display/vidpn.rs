//! VidPn topology + mode model built from the real board state (display-plan §4 phase C).
//!
//! Pure, safe, `no_std`: consumes the [`DisplayEngine`](super::DisplayEngine) board/EDID
//! state and produces/fills the pinned `nv_win_abi::wddm` VidPn structs (layouts proven
//! in `src/common/abi/src/wddm.rs` + `abi/wddm/vidpn-structs.json`).
//!
//! Topology model: one present path per connected board output
//! (`source_id` = head index, `target_id` = child uid `CHILD_UID_BASE + output idx`),
//! target modes parsed from the output's real EDID (preferred DTD + standard timings).

use super::dcb::decode_edid_standard_timing;
use super::kms::parse_edid_preferred_mode;
use super::nvdisp_pushbuf::{
    pack_win_present_control, CoreHeadModeset, WindowFlip, DRM_FORMAT_ABGR8888,
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, HEAD_CONTROL_OR_8BPC_RGB,
    OUTPUT_SCALER_TAPS_2, WIN_UPDATE, WIN_USAGE_BOUNDS_DEFAULT,
};
use super::pmgr_i2c::EDID_BLOCK_BYTES;
use super::{DisplayEngine, CHILD_UID_BASE, MAX_DISPLAY_HEADS};
use nv_win_abi::wddm::{
    D3ddiRational, D3dkmdt2dRegion, D3dkmdtColorBasis, D3dkmdtColorCoeffDynamicRanges,
    D3dkmdtGraphicsRenderingFormat, D3dkmdtModePreference, D3dkmdtMonitorCapabilitiesOrigin,
    D3dkmdtMonitorSourceMode, D3dkmdtPixelValueAccessMode, D3dkmdtVidPnSourceMode,
    D3dkmdtVidPnSourceModeType, D3dkmdtVidPnTargetMode, D3dkmdtVideoSignalInfo,
    D3dkmdtWireFormatAndPreference, DxgkVidPnSourceMode, DxgkVidPnTargetMode,
};

/// Max present paths (one per head on NvDisplay C9).
pub const MAX_VIDPN_PATHS: usize = MAX_DISPLAY_HEADS;
/// Max modes advertised per target (preferred DTD + up to 8 standard timings + spare).
pub const MAX_MODES_PER_TARGET: usize = 12;
/// Pixel-clock ceiling validated against, in kHz [A: 2.0 GHz covers DP HBR3x4 4K120 RB].
pub const MAX_PIXEL_CLOCK_KHZ: u32 = 2_000_000;

/// `D3DDIFMT_A8R8G8B8` (d3d9types.h).
pub const D3DDIFMT_A8R8G8B8: u32 = 21;
/// `D3DKMDT_SCANLINEORDERING_PROGRESSIVE` (d3dkmdt.h).
pub const D3DKMDT_SCANLINEORDERING_PROGRESSIVE: u32 = 1;
/// `D3DKMDT_VIDEO_STANDARD` "custom" (d3dkmdt.h).
pub const D3DKMDT_VIDEO_STANDARD_CUSTOM: u32 = 0;

/// One display mode derived from EDID (or a validated source mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VidPnMode {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    /// Pixel clock in kHz (EDID DTD value, or blanking-inclusive estimate).
    pub pixel_clock_khz: u32,
}

/// Rough blanking-inclusive pixel clock estimate for standard timings
/// (~+20 % horizontal, ~+5 % vertical blanking) [A].
pub const fn estimate_pclk_khz(width: u32, height: u32, refresh_hz: u32) -> u32 {
    let w = (width as u64 * 6) / 5;
    let h = (height as u64 * 21) / 20;
    let pclk = (w * h * (refresh_hz as u64)) / 1000;
    if pclk > MAX_PIXEL_CLOCK_KHZ as u64 {
        MAX_PIXEL_CLOCK_KHZ
    } else {
        pclk as u32
    }
}

/// Parses up to `MAX_MODES_PER_TARGET` modes from a verified 128-byte EDID block:
/// the preferred DTD first (id 1), then the 8 standard timings (deduped).
/// Returns the mode count.
pub fn edid_modes(
    edid: &[u8; EDID_BLOCK_BYTES],
    out: &mut [VidPnMode; MAX_MODES_PER_TARGET],
) -> usize {
    let mut n = 0usize;
    if let Ok(m) = parse_edid_preferred_mode(edid) {
        out[n] = VidPnMode {
            id: 1,
            width: u32::from(m.hactive),
            height: u32::from(m.vactive),
            refresh_hz: u32::from(m.refresh_hz),
            pixel_clock_khz: m.pixel_clock_khz,
        };
        n += 1;
    }
    let ver = edid[0x12];
    let rev = edid[0x13];
    let mut i = 0usize;
    while i < 8 && n < MAX_MODES_PER_TARGET {
        let b0 = edid[0x26 + i * 2];
        let b1 = edid[0x27 + i * 2];
        if let Some((w, h, r)) = decode_edid_standard_timing(b0, b1, ver, rev) {
            let dup = out[..n]
                .iter()
                .any(|m| m.width == w && m.height == h && m.refresh_hz == r);
            if !dup {
                out[n] = VidPnMode {
                    id: (n + 1) as u32,
                    width: w,
                    height: h,
                    refresh_hz: r,
                    pixel_clock_khz: estimate_pclk_khz(w, h, r),
                };
                n += 1;
            }
        }
        i += 1;
    }
    n
}

/// One VidPn present path: `source_id` (head) drives `target_id` (child uid).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VidPnPath {
    pub source_id: u32,
    pub target_id: u32,
}

/// The recommended/functional VidPn model for the adapter, built from live board state.
#[derive(Clone, Copy, Debug)]
pub struct VidPnModel {
    pub paths: [VidPnPath; MAX_VIDPN_PATHS],
    pub path_count: usize,
    /// Target modes per head (parsed from that head's real EDID cache).
    pub target_modes: [[VidPnMode; MAX_MODES_PER_TARGET]; MAX_DISPLAY_HEADS],
    pub target_mode_count: [usize; MAX_DISPLAY_HEADS],
}

impl VidPnModel {
    pub const fn empty() -> Self {
        Self {
            paths: [VidPnPath {
                source_id: 0,
                target_id: 0,
            }; MAX_VIDPN_PATHS],
            path_count: 0,
            target_modes: [[VidPnMode {
                id: 0,
                width: 0,
                height: 0,
                refresh_hz: 0,
                pixel_clock_khz: 0,
            }; MAX_MODES_PER_TARGET]; MAX_DISPLAY_HEADS],
            target_mode_count: [0; MAX_DISPLAY_HEADS],
        }
    }

    /// Builds the model into `out` — no by-value return, so kernel callers stay
    /// under the 1024 B stack-frame cap (`VidPnModel` is ~1 KB and lives on the heap
    /// inside `WddmAdapterContext`). One path per connected board output
    /// (source = mapped head, target = child uid); target modes from the head's real
    /// EDID cache, or the synthetic EDID when no real read succeeded (fallback).
    #[inline(never)]
    pub fn build_into(engine: &DisplayEngine, out: &mut Self) {
        let model = out;
        model.path_count = 0;
        model.target_mode_count = [0; MAX_DISPLAY_HEADS];
        if !engine.prom_valid {
            // Synthetic fallback: one path on head 0, modes from the synthetic EDID.
            model.paths[0] = VidPnPath {
                source_id: 0,
                target_id: CHILD_UID_BASE,
            };
            model.path_count = 1;
            let mut modes = [VidPnMode {
                id: 0,
                width: 0,
                height: 0,
                refresh_hz: 0,
                pixel_clock_khz: 0,
            }; MAX_MODES_PER_TARGET];
            let n = edid_modes(&engine.edid_block0, &mut modes);
            model.target_modes[0][..n].copy_from_slice(&modes[..n]);
            model.target_mode_count[0] = n;
            return;
        }
        let count = engine.board.outputs.output_count();
        let mut i = 0usize;
        while i < count && model.path_count < MAX_VIDPN_PATHS {
            if engine.out_connected.get(i).copied().unwrap_or(false) {
                let head = engine.out_head.get(i).copied().unwrap_or(0xff);
                if head != 0xff && (head as usize) < MAX_DISPLAY_HEADS {
                    let h = head as usize;
                    model.paths[model.path_count] = VidPnPath {
                        source_id: head as u32,
                        target_id: DisplayEngine::child_uid(i),
                    };
                    model.path_count += 1;
                    // Real EDID cache if read, else synthetic block as fallback.
                    let len = engine.edid_len[h] as usize;
                    if len >= EDID_BLOCK_BYTES {
                        let block: [u8; EDID_BLOCK_BYTES] = engine.edid_cache[h]
                            [..EDID_BLOCK_BYTES]
                            .try_into()
                            .unwrap_or([0; EDID_BLOCK_BYTES]);
                        let n = edid_modes(&block, &mut model.target_modes[h]);
                        model.target_mode_count[h] = n;
                    } else {
                        let n = edid_modes(&engine.edid_block0, &mut model.target_modes[h]);
                        model.target_mode_count[h] = n;
                    }
                }
            }
            i += 1;
        }
    }

    pub fn path_for_source(&self, source_id: u32) -> Option<VidPnPath> {
        self.paths[..self.path_count]
            .iter()
            .copied()
            .find(|p| p.source_id == source_id)
    }

    pub fn path_for_target(&self, target_id: u32) -> Option<VidPnPath> {
        self.paths[..self.path_count]
            .iter()
            .copied()
            .find(|p| p.target_id == target_id)
    }

    /// Modes advertised for `target_id` (empty slice when unknown).
    pub fn modes_for_target(&self, target_id: u32) -> &[VidPnMode] {
        let Some(p) = self.path_for_target(target_id) else {
            return &[];
        };
        let h = p.source_id as usize;
        if h < MAX_DISPLAY_HEADS {
            &self.target_modes[h][..self.target_mode_count[h]]
        } else {
            &[]
        }
    }

    /// Validates a (source, target, source mode, target mode) combination:
    /// the path must exist, both pixel clocks under the ceiling, and the target
    /// mode must be one of the target's real EDID modes (width/height/refresh).
    pub fn is_supported(
        &self,
        source_id: u32,
        target_id: u32,
        src_mode: &VidPnMode,
        tgt_mode: &VidPnMode,
    ) -> bool {
        let Some(p) = self.path_for_source(source_id) else {
            return false;
        };
        if p.target_id != target_id {
            return false;
        }
        if src_mode.pixel_clock_khz > MAX_PIXEL_CLOCK_KHZ
            || tgt_mode.pixel_clock_khz > MAX_PIXEL_CLOCK_KHZ
        {
            return false;
        }
        if src_mode.width == 0
            || src_mode.height == 0
            || tgt_mode.width == 0
            || tgt_mode.height == 0
        {
            return false;
        }
        self.modes_for_target(target_id).iter().any(|m| {
            m.width == tgt_mode.width
                && m.height == tgt_mode.height
                && m.refresh_hz == tgt_mode.refresh_hz
        })
    }
}

/// Maps a `D3DDI_FORMAT` to a DRM fourcc for the window flip (`[A]` common mappings,
/// XRGB8888 default).
pub const fn d3ddi_format_to_fourcc(f: u32) -> u32 {
    match f {
        21 => DRM_FORMAT_ARGB8888, // D3DDIFMT_A8R8G8B8
        22 => DRM_FORMAT_XRGB8888, // D3DDIFMT_X8R8G8B8
        23 => DRM_FORMAT_ABGR8888, // D3DDIFMT_A8B8G8R8
        24 => DRM_FORMAT_XBGR8888, // D3DDIFMT_X8B8G8R8
        _ => DRM_FORMAT_XRGB8888,
    }
}

/// Head index driving `target_id` (child uid), if any.
pub fn head_for_target(engine: &DisplayEngine, target_id: u32) -> Option<u32> {
    let idx = engine.output_index_for_uid(target_id)?;
    let h = engine.out_head.get(idx).copied().unwrap_or(0xff);
    if h != 0xff && (h as usize) < MAX_DISPLAY_HEADS {
        Some(u32::from(h))
    } else {
        None
    }
}

/// Decodes the sync offsets/widths of DTD #1 (bytes 62..66 of the EDID block):
/// `(hsync_off, hsync_width, vsync_off, vsync_width)`.
pub fn edid_dtd_sync(edid: &[u8; EDID_BLOCK_BYTES]) -> (u32, u32, u32, u32) {
    // DTD bytes 62..65: 62/63 = hsync offset/width low 8; 64 = vsync off(hi nibble)/
    // width(lo nibble) low 4; 65 packs the upper 2 bits of all four.
    let hs_off = u32::from(edid[62]) | (u32::from((edid[65] >> 6) & 0x3) << 8);
    let hs_w = u32::from(edid[63]) | (u32::from((edid[65] >> 4) & 0x3) << 8);
    let vs_off = (u32::from(edid[64] >> 4) & 0xf) | (u32::from((edid[65] >> 2) & 0x3) << 4);
    let vs_w = (u32::from(edid[64]) & 0xf) | (u32::from(edid[65] & 0x3) << 4);
    (hs_off, hs_w, vs_off, vs_w)
}

/// Builds the core-channel modeset for `source_id` (head) at `mode`, using the board
/// output's SOR/protocol/display-id and the head's EDID blanking (real DTD blanking
/// when the mode matches the preferred DTD, else blanking estimates [A]).
pub fn core_modeset_for(
    engine: &DisplayEngine,
    source_id: u32,
    mode: &VidPnMode,
) -> Option<CoreHeadModeset> {
    let head = source_id as usize;
    if head >= MAX_DISPLAY_HEADS {
        return None;
    }
    // Find the board output mapped to this head.
    let mut idx = None;
    let count = engine.child_count();
    let mut i = 0usize;
    while i < count {
        if engine.out_head.get(i).copied().unwrap_or(0xff) == head as u8 {
            idx = Some(i);
            break;
        }
        i += 1;
    }
    let idx = idx?;
    let sor = engine.out_sor.get(idx).copied().unwrap_or(0xff);
    let sor_protocol = engine.out_protocol.get(idx).copied().unwrap_or(0);
    if sor == 0xff {
        return None;
    }
    // Blanking: real DTD values when the mode is the preferred one, else estimate.
    let (hblank, vblank, hs_off, hs_w, vs_off, vs_w) = {
        let len = engine.edid_len.get(head).copied().unwrap_or(0) as usize;
        let edid: Option<[u8; EDID_BLOCK_BYTES]> = if len >= EDID_BLOCK_BYTES {
            Some(
                engine.edid_cache[head][..EDID_BLOCK_BYTES]
                    .try_into()
                    .unwrap_or([0; EDID_BLOCK_BYTES]),
            )
        } else if !engine.prom_valid {
            Some(engine.edid_block0)
        } else {
            None
        };
        if let Some(e) = edid
            && let Ok(m) = parse_edid_preferred_mode(&e)
            && u32::from(m.hactive) == mode.width
            && u32::from(m.vactive) == mode.height
        {
            let (so, sw, vo, vw) = edid_dtd_sync(&e);
            (u32::from(m.hblank), u32::from(m.vblank), so, sw, vo, vw)
        } else {
            (
                mode.width / 5,
                mode.height / 20,
                mode.width / 40,
                mode.width / 80,
                mode.height / 200,
                mode.height / 400,
            )
        }
    };
    let w = mode.width;
    let h = mode.height;
    Some(CoreHeadModeset {
        head: source_id,
        sor: u32::from(sor),
        sor_protocol,
        display_id: 1u32 << idx,
        window: Some(source_id), // primary window index == head on NvDisplay
        window_format_usage_bounds: 0xffff_ffff,
        window_usage_bounds: WIN_USAGE_BOUNDS_DEFAULT,
        h_total: (w + hblank).min(u32::from(u16::MAX)) as u16,
        v_total: (h + vblank).min(u32::from(u16::MAX)) as u16,
        h_sync_end: (w + hs_off + hs_w).min(u32::from(u16::MAX)) as u16,
        v_sync_end: (h + vs_off + vs_w).min(u32::from(u16::MAX)) as u16,
        h_blank_end: (w + hblank).min(u32::from(u16::MAX)) as u16,
        v_blank_end: (h + vblank).min(u32::from(u16::MAX)) as u16,
        h_blank_start: w.min(u32::from(u16::MAX)) as u16,
        v_blank_start: h.min(u32::from(u16::MAX)) as u16,
        pclk_khz: mode.pixel_clock_khz,
        viewport_in_x: 0,
        viewport_in_y: 0,
        viewport_in_w: w.min(u32::from(u16::MAX)) as u16,
        viewport_in_h: h.min(u32::from(u16::MAX)) as u16,
        viewport_out_w: w.min(u32::from(u16::MAX)) as u16,
        viewport_out_h: h.min(u32::from(u16::MAX)) as u16,
        viewport_out_adjust_x: 0,
        viewport_out_adjust_y: 0,
        output_scaler: OUTPUT_SCALER_TAPS_2,
        control_or: HEAD_CONTROL_OR_8BPC_RGB,
        head_control: 0,
        interlaced: false,
        interlock_flags: 0,
        window_interlock_flags: 0,
        update_flags: 0x1, // CORE_UPDATE payload
    })
}

/// Builds the window-channel flip for `source_id` to the surface at `surface_addr`
/// in `aperture` (C9_ADDR_LO_APERTURE_*), `drm_fourcc`/`pitch`/`width`/`height` from the
/// allocation. 1:1 scaling, non-tearing present.
pub fn window_flip_for(
    source_id: u32,
    surface_addr: u64,
    aperture: u32,
    drm_fourcc: u32,
    pitch: u32,
    width: u32,
    height: u32,
) -> Option<WindowFlip> {
    if (source_id as usize) >= MAX_DISPLAY_HEADS {
        return None;
    }
    let w = width.min(u32::from(u16::MAX)) as u16;
    let h = height.min(u32::from(u16::MAX)) as u16;
    Some(WindowFlip {
        width: w,
        height: h,
        cropped_w: w,
        cropped_h: h,
        out_w: w,
        out_h: h,
        drm_fourcc,
        block_linear: false,
        log2_gobs_per_block_y: 0,
        pitch_bytes_or_blocks: pitch,
        ctx_dma_iso: 0,
        surface_addr,
        aperture,
        clamp_limited_range: false,
        control: pack_win_present_control(false, 1),
        update_flags: WIN_UPDATE,
    })
}

/// `D3DKMDT_VIDEO_SIGNAL_INFO` for a mode (progressive, custom video standard).
pub fn video_signal_info(m: &VidPnMode) -> D3dkmdtVideoSignalInfo {
    let htotal = (m.width as u64 * 6) / 5;
    let vtotal = (m.height as u64 * 21) / 20;
    let hsync_hz = u64::from(m.pixel_clock_khz)
        .checked_mul(1000)
        .and_then(|p| p.checked_div(vtotal))
        .map_or(0, |v| v as u32);
    D3dkmdtVideoSignalInfo {
        video_standard: D3DKMDT_VIDEO_STANDARD_CUSTOM,
        total_size: D3dkmdt2dRegion {
            cx: htotal as u32,
            cy: vtotal as u32,
        },
        active_size: D3dkmdt2dRegion {
            cx: m.width,
            cy: m.height,
        },
        vsync_freq: D3ddiRational {
            numerator: m.refresh_hz * 1000,
            denominator: 1000,
        },
        hsync_freq: D3ddiRational {
            numerator: hsync_hz,
            denominator: 1,
        },
        // `PixelRate` is in Hz (d3dkmdt.h); the mode stores kHz.
        pixel_rate: u64::from(m.pixel_clock_khz) * 1000,
        scan_line_ordering: D3DKMDT_SCANLINEORDERING_PROGRESSIVE,
    }
}

/// Fills a `DXGK_VIDPN_SOURCE_MODE` (0x28) for a graphics mode: A8R8G8B8, direct.
pub fn fill_source_mode(m: &VidPnMode, out: &mut DxgkVidPnSourceMode) {
    out.video_present_source_mode = D3dkmdtVidPnSourceMode {
        id: m.id,
        r#type: D3dkmdtVidPnSourceModeType::Graphics as u32,
        format: D3dkmdtGraphicsRenderingFormat {
            prim_surf_size: D3dkmdt2dRegion {
                cx: m.width,
                cy: m.height,
            },
            visible_region_size: D3dkmdt2dRegion {
                cx: m.width,
                cy: m.height,
            },
            stride: m.width * 4,
            pixel_format: D3DDIFMT_A8R8G8B8,
            color_basis: D3dkmdtColorBasis::Srgb as u32,
            pixel_value_access_mode: D3dkmdtPixelValueAccessMode::Direct as u32,
        },
    };
}

/// Fills a `DXGK_VIDPN_TARGET_MODE` (0x50) for a target mode (RGB 8-bit, preferred).
pub fn fill_target_mode(m: &VidPnMode, out: &mut DxgkVidPnTargetMode) {
    out.video_present_target_mode = D3dkmdtVidPnTargetMode {
        id: m.id,
        video_signal_info: video_signal_info(m),
        // Preference bits [1:0] = 1 (preferred), Rgb 8-bit encoding in the upper bits = 0.
        wire_format_and_preference: D3dkmdtWireFormatAndPreference { value: 1 },
        minimum_vsync_freq: D3ddiRational {
            numerator: 0,
            denominator: 0,
        },
    };
}

/// Fills a `D3DKMDT_MONITOR_SOURCE_MODE` (0x60) for `RecommendMonitorModes`.
pub fn fill_monitor_source_mode(
    m: &VidPnMode,
    preferred: bool,
    out: &mut D3dkmdtMonitorSourceMode,
) {
    out.id = m.id;
    out.video_signal_info = video_signal_info(m);
    out.color_basis = D3dkmdtColorBasis::Srgb as u32;
    out.color_coeff_dynamic_ranges = D3dkmdtColorCoeffDynamicRanges {
        first_channel: 0,
        second_channel: 0,
        third_channel: 0,
        fourth_channel: 0,
    };
    out.origin = D3dkmdtMonitorCapabilitiesOrigin::MonitorDescriptor as u32;
    out.preference = if preferred {
        D3dkmdtModePreference::Preferred as u32
    } else {
        D3dkmdtModePreference::NotPreferred as u32
    };
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::display::dcb::build_default_4k_edid;
    use crate::gpu::display::outputs::BoardDisplayInfo;
    use crate::gpu::display::{CONN_STATUS_TARGET_CONNECTED, MAX_BOARD_OUTPUTS};

    fn default_edid() -> [u8; 128] {
        let mut e = [0u8; 128];
        build_default_4k_edid(&mut e);
        e
    }

    #[test]
    fn phase_c_edid_modes_preferred_first_then_standard_timings() {
        let edid = default_edid();
        let mut modes = [VidPnMode {
            id: 0,
            width: 0,
            height: 0,
            refresh_hz: 0,
            pixel_clock_khz: 0,
        }; MAX_MODES_PER_TARGET];
        let n = edid_modes(&edid, &mut modes);
        assert!(n >= 1);
        // First mode is the preferred DTD with its real pixel clock.
        let pref = parse_edid_preferred_mode(&edid).unwrap();
        assert_eq!(modes[0].id, 1);
        assert_eq!(modes[0].width, u32::from(pref.hactive));
        assert_eq!(modes[0].height, u32::from(pref.vactive));
        assert_eq!(modes[0].pixel_clock_khz, pref.pixel_clock_khz);
        // Ids are sequential, no duplicate (w,h,refresh).
        for i in 1..n {
            assert_eq!(modes[i].id, (i + 1) as u32);
            assert!(!modes[..i].iter().any(|m| m.width == modes[i].width
                && m.height == modes[i].height
                && m.refresh_hz == modes[i].refresh_hz));
        }
        // Standard-timing estimates stay under the ceiling.
        assert!(modes[..n]
            .iter()
            .all(|m| m.pixel_clock_khz <= MAX_PIXEL_CLOCK_KHZ));
    }

    #[test]
    fn phase_c_mode_fills_match_pinned_layouts() {
        let m = VidPnMode {
            id: 7,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            pixel_clock_khz: 148_500,
        };
        let mut sm = DxgkVidPnSourceMode {
            video_present_source_mode: D3dkmdtVidPnSourceMode {
                id: 0,
                r#type: 0,
                format: D3dkmdtGraphicsRenderingFormat {
                    prim_surf_size: D3dkmdt2dRegion { cx: 0, cy: 0 },
                    visible_region_size: D3dkmdt2dRegion { cx: 0, cy: 0 },
                    stride: 0,
                    pixel_format: 0,
                    color_basis: 0,
                    pixel_value_access_mode: 0,
                },
            },
        };
        fill_source_mode(&m, &mut sm);
        assert_eq!(sm.video_present_source_mode.id, 7);
        assert_eq!(sm.video_present_source_mode.r#type, 1); // Graphics
        assert_eq!(sm.video_present_source_mode.format.prim_surf_size.cx, 1920);
        assert_eq!(sm.video_present_source_mode.format.stride, 1920 * 4);
        assert_eq!(sm.video_present_source_mode.format.pixel_format, 21); // A8R8G8B8

        let mut tm = DxgkVidPnTargetMode {
            video_present_target_mode: D3dkmdtVidPnTargetMode {
                id: 0,
                video_signal_info: video_signal_info(&m),
                wire_format_and_preference: D3dkmdtWireFormatAndPreference { value: 0 },
                minimum_vsync_freq: D3ddiRational {
                    numerator: 0,
                    denominator: 0,
                },
            },
        };
        fill_target_mode(&m, &mut tm);
        let t = &tm.video_present_target_mode;
        assert_eq!(t.id, 7);
        assert_eq!(t.video_signal_info.active_size.cx, 1920);
        assert_eq!(t.video_signal_info.active_size.cy, 1080);
        assert_eq!(t.video_signal_info.pixel_rate, 148_500_000); // Hz
        assert_eq!(t.video_signal_info.vsync_freq.numerator, 60_000);
        assert_eq!(t.video_signal_info.scan_line_ordering, 1); // progressive
        assert_eq!(t.wire_format_and_preference.value & 0x3, 1); // preferred

        let mut mm = D3dkmdtMonitorSourceMode {
            id: 0,
            video_signal_info: video_signal_info(&m),
            color_basis: 0,
            color_coeff_dynamic_ranges: D3dkmdtColorCoeffDynamicRanges {
                first_channel: 0,
                second_channel: 0,
                third_channel: 0,
                fourth_channel: 0,
            },
            origin: 0,
            preference: 0,
        };
        fill_monitor_source_mode(&m, true, &mut mm);
        assert_eq!(mm.id, 7);
        assert_eq!(mm.preference, 1); // Preferred
        assert_eq!(mm.origin, 2); // MonitorDescriptor
    }

    #[test]
    fn phase_c_model_builds_one_path_per_connected_output() {
        let mut eng = DisplayEngine::new();
        eng.init_zeroed();
        // Simulate a probed 2-output board (DP head 0, TMDS head 1), both connected,
        // each with a real 128 B EDID cached.
        eng.prom_valid = true;
        eng.board = BoardDisplayInfo::empty();
        // The model reads out_connected/out_head plus board.outputs.output_count();
        // set the out_* arrays directly and parse a minimal 2-entry DCB for the count.
        eng.out_connected = [
            true, true, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false,
        ];
        eng.out_head = [
            0, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff,
        ];
        let edid = default_edid();
        eng.edid_cache[0][..128].copy_from_slice(&edid);
        eng.edid_len[0] = 128;
        eng.edid_cache[1][..128].copy_from_slice(&edid);
        eng.edid_len[1] = 128;
        // Parse a minimal 2-entry DCB so board.outputs.output_count() == 2.
        let mut img = [0u8; 64];
        img[0] = 0x41;
        img[1] = 24;
        img[2] = 2; // entry_count
        img[3] = 8;
        img[6..10].copy_from_slice(&crate::gpu::display::dcb::DCB_SIGNATURE.to_le_bytes());
        img[24..28].copy_from_slice(&(6u32 | (1 << 8) | (1 << 24)).to_le_bytes());
        img[28..32].copy_from_slice(&0u32.to_le_bytes());
        img[32..36]
            .copy_from_slice(&(2u32 | (1 << 4) | (2 << 8) | (1 << 12) | (2 << 24)).to_le_bytes());
        img[36..40].copy_from_slice(&0u32.to_le_bytes());
        eng.board.outputs = crate::gpu::display::outputs::BoardOutputs::enumerate(&img, 0).unwrap();
        assert_eq!(eng.board.outputs.output_count(), 2);

        let mut model = VidPnModel::empty();
        VidPnModel::build_into(&eng, &mut model);
        assert_eq!(model.path_count, 2);
        assert_eq!(
            model.path_for_source(0),
            Some(VidPnPath {
                source_id: 0,
                target_id: CHILD_UID_BASE
            })
        );
        assert_eq!(
            model.path_for_source(1),
            Some(VidPnPath {
                source_id: 1,
                target_id: CHILD_UID_BASE + 1
            })
        );
        assert_eq!(
            model.path_for_target(CHILD_UID_BASE + 1).unwrap().source_id,
            1
        );
        let modes = model.modes_for_target(CHILD_UID_BASE);
        assert!(!modes.is_empty());
        assert_eq!(modes[0].width, 3840); // default 4K EDID preferred mode
                                          // Unknown target/source -> no path.
        assert_eq!(model.path_for_target(0xdead), None);
        assert!(model.modes_for_target(0xdead).is_empty());

        // is_supported: preferred target mode OK; non-EDID mode rejected; pclk cap.
        let tgt = modes[0];
        let src = VidPnMode {
            id: 1,
            width: 3840,
            height: 2160,
            refresh_hz: 60,
            pixel_clock_khz: tgt.pixel_clock_khz,
        };
        assert!(model.is_supported(0, CHILD_UID_BASE, &src, &tgt));
        let bogus = VidPnMode {
            id: 99,
            width: 640,
            height: 480,
            refresh_hz: 59,
            pixel_clock_khz: 25_000,
        };
        assert!(!model.is_supported(0, CHILD_UID_BASE, &src, &bogus));
        let hot = VidPnMode {
            id: 1,
            width: 7680,
            height: 4320,
            refresh_hz: 120,
            pixel_clock_khz: MAX_PIXEL_CLOCK_KHZ + 1,
        };
        assert!(!model.is_supported(0, CHILD_UID_BASE, &hot, &tgt));
        assert!(!model.is_supported(3, CHILD_UID_BASE, &src, &tgt)); // no path from source 3
    }

    #[test]
    fn phase_c_model_fallback_when_no_board() {
        let mut eng = DisplayEngine::new();
        eng.init_zeroed();
        assert!(!eng.prom_valid);
        let mut model = VidPnModel::empty();
        VidPnModel::build_into(&eng, &mut model);
        assert_eq!(model.path_count, 1);
        assert_eq!(model.path_for_source(0).unwrap().target_id, CHILD_UID_BASE);
        assert!(!model.modes_for_target(CHILD_UID_BASE).is_empty());
        let _ = CONN_STATUS_TARGET_CONNECTED;
        let _ = MAX_BOARD_OUTPUTS;
    }
}

#[cfg(test)]
mod phase_d_tests {
    extern crate std;
    use super::*;
    use crate::gpu::chip_arch::ArchFamily;
    use crate::gpu::display::dcb::build_default_4k_edid;
    use crate::gpu::display::nvdisp_pushbuf::{
        encode_core_modeset, encode_window_flip, PushBuf, C9_ADDR_LO_APERTURE_VIDMEM,
        SOR_PROTOCOL_DP_A, SOR_PROTOCOL_SINGLE_TMDS_A,
    };

    fn two_output_engine() -> DisplayEngine {
        let mut eng = DisplayEngine::new();
        eng.init_zeroed();
        eng.prom_valid = true;
        eng.board = crate::gpu::display::outputs::BoardDisplayInfo::empty();
        eng.out_connected = [
            true, true, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false,
        ];
        eng.out_head = [
            0, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff,
        ];
        eng.out_sor = [
            0, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff,
        ];
        eng.out_protocol[0] = SOR_PROTOCOL_DP_A;
        eng.out_protocol[1] = SOR_PROTOCOL_SINGLE_TMDS_A;
        let mut edid = [0u8; 128];
        build_default_4k_edid(&mut edid);
        eng.edid_cache[0][..128].copy_from_slice(&edid);
        eng.edid_len[0] = 128;
        eng.edid_cache[1][..128].copy_from_slice(&edid);
        eng.edid_len[1] = 128;
        let mut img = [0u8; 64];
        img[0] = 0x41;
        img[1] = 24;
        img[2] = 2;
        img[3] = 8;
        img[6..10].copy_from_slice(&crate::gpu::display::dcb::DCB_SIGNATURE.to_le_bytes());
        img[24..28].copy_from_slice(&(6u32 | (1 << 8) | (1 << 24)).to_le_bytes());
        img[28..32].copy_from_slice(&0u32.to_le_bytes());
        img[32..36]
            .copy_from_slice(&(2u32 | (1 << 4) | (2 << 8) | (1 << 12) | (2 << 24)).to_le_bytes());
        img[36..40].copy_from_slice(&0u32.to_le_bytes());
        eng.board.outputs = crate::gpu::display::outputs::BoardOutputs::enumerate(&img, 0).unwrap();
        eng
    }

    #[test]
    fn phase_d_core_modeset_builder_uses_board_output_and_edid_timing() {
        let eng = two_output_engine();
        let pref =
            parse_edid_preferred_mode(&eng.edid_cache[0][..128].try_into().unwrap()).unwrap();
        let mode = VidPnMode {
            id: 1,
            width: u32::from(pref.hactive),
            height: u32::from(pref.vactive),
            refresh_hz: u32::from(pref.refresh_hz),
            pixel_clock_khz: pref.pixel_clock_khz,
        };
        let cm = core_modeset_for(&eng, 0, &mode).unwrap();
        assert_eq!(cm.head, 0);
        assert_eq!(cm.sor, 0);
        assert_eq!(cm.sor_protocol, SOR_PROTOCOL_DP_A);
        assert_eq!(cm.display_id, 1); // output 0 -> bit 0
        assert_eq!(cm.window, Some(0));
        assert_eq!(cm.viewport_in_w, mode.width as u16);
        assert_eq!(cm.viewport_in_h, mode.height as u16);
        assert_eq!(cm.pclk_khz, mode.pixel_clock_khz);
        // Real DTD blanking: totals exceed active size.
        assert_eq!(cm.h_total, (mode.width + u32::from(pref.hblank)) as u16);
        assert_eq!(cm.v_total, (mode.height + u32::from(pref.vblank)) as u16);
        assert_eq!(cm.h_blank_start, mode.width as u16);
        assert!(!cm.interlaced);
        // Second output -> head 1 / SOR 1 / TMDS.
        let cm1 = core_modeset_for(&eng, 1, &mode).unwrap();
        assert_eq!(cm1.sor, 1);
        assert_eq!(cm1.sor_protocol, SOR_PROTOCOL_SINGLE_TMDS_A);
        assert_eq!(cm1.display_id, 2);
        // Unknown head -> None.
        assert!(core_modeset_for(&eng, 3, &mode).is_none());
        // The modeset actually encodes into a core-channel pushbuffer.
        let mut buf = [0u32; 4096];
        let mut pb = PushBuf::new(&mut buf);
        encode_core_modeset(&mut pb, ArchFamily::Blackwell2, &cm).unwrap();
        assert!(pb.byte_offset() > 0);
    }

    #[test]
    fn phase_d_window_flip_builder_and_encoding() {
        let eng = two_output_engine();
        assert_eq!(head_for_target(&eng, CHILD_UID_BASE), Some(0));
        assert_eq!(head_for_target(&eng, CHILD_UID_BASE + 1), Some(1));
        assert_eq!(head_for_target(&eng, 0xdead), None);
        let flip = window_flip_for(
            0,
            0x1_0000_0000,
            C9_ADDR_LO_APERTURE_VIDMEM,
            d3ddi_format_to_fourcc(22),
            3840 * 4,
            3840,
            2160,
        )
        .unwrap();
        assert_eq!(flip.surface_addr, 0x1_0000_0000);
        assert_eq!(flip.aperture, C9_ADDR_LO_APERTURE_VIDMEM);
        assert_eq!(flip.drm_fourcc, DRM_FORMAT_XRGB8888);
        assert_eq!(flip.width, 3840);
        assert_eq!(flip.height, 2160);
        assert_eq!(flip.pitch_bytes_or_blocks, 3840 * 4);
        assert_eq!(flip.update_flags, WIN_UPDATE);
        let mut buf = [0u32; 4096];
        let mut pb = PushBuf::new(&mut buf);
        encode_window_flip(&mut pb, ArchFamily::Blackwell2, &flip).unwrap();
        assert!(pb.byte_offset() > 0);
        assert!(window_flip_for(9, 0, 0, 0, 0, 0, 0).is_none());
        assert_eq!(d3ddi_format_to_fourcc(21), DRM_FORMAT_ARGB8888);
        assert_eq!(d3ddi_format_to_fourcc(0xdead), DRM_FORMAT_XRGB8888);
    }
}
