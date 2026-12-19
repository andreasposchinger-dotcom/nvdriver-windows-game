//! Live display channels (NvDisplay core `0xca7d` / window `0xca7e` on Blackwell2 GB203) and
//! their DMA pushbuffer machinery for `nvdriver_wddm.sys`.
//!
//! Allocation happens once at `PASSIVE_LEVEL` in `DxgkDdiStartDevice` through the live
//! GSP-RM session, mirroring Linux `kernel/gsp_route.rs` (`set_disp_channel_pushbuf`,
//! `0x2080_0a58` + `GSP_RM_ALLOC` for `is_disp_channel_class`):
//! 0. `GSP_RM_ALLOC` of the NvDisplay parent object (`DisplayProfile::disp_class`, `0xca70`
//!    on Blackwell2) under the internal **device** handle with zero param bytes — the
//!    evidence-pinned parent hierarchy [D `nv_win_core::rmapi::allocation` 621.01 registry:
//!    channels require parent family `0xc570`; `0xca70` requires parent `0x0080`] [E
//!    nvdriver-linux `resources.rs` 580.178.04 metadata: `0xca7d` parents = internal class of
//!    `0xca70`]. The stage-1 klog `DispAlEr c=0x36` (`NV_ERR_INVALID_OBJECT_PARENT`) fired
//!    because the channels were allocated directly under the subdevice (`0x2080`) with no
//!    NvDisplay object existing,
//! 1. `DmaAllocation::alloc_coherent` pushbuffer ring in NonPagedPool (16 pre-allocated
//!    4 KiB slots; the DIRQL flip path never allocates),
//! 2. `NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER` (`0x2080_0a58`, 56 B) with the
//!    physical pushbuffer description (`kdispSetPushBufferParamsToPhysical`),
//! 3. `GSP_RM_ALLOC` of the channel class with `NvDispDmaChannelAllocParams` (40 B) under
//!    the NvDisplay object handle from step 0 (never under the subdevice).
//!
//! Method submission (`stage_and_kick`) writes pre-allocated pushbuffer slots and advances
//! the channel BAR0 `PUT` register (`NV_PDISP_CORE_PUT 0x680000` / window user area) — the
//! only operations allowed on the `DxgkDdiSetVidPnSourceAddress` `_KTEXT` DIRQL path:
//! no allocations, no GSP-RM calls, no blocking locks, no paged memory.

use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
use crate::gsp_session::GspRuntimeSession;
use crate::hw_exec::{flush_tlb_gb202, HwExecManager};
use crate::klog;
use crate::nt::{ExAllocatePool2, ExFreePoolWithTag, NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED};
use crate::pci::MappedBar0;
use crate::sync::SpinLock;
use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{fence, Ordering};
use nv_win_abi::NvStatus;
use nv_win_core::gpu::chip_arch::ArchFamily;
use nv_win_core::gpu::display::arch::DisplayProfile;
use nv_win_core::gpu::display::channels::{
    nvdisp_user_area, nvdisp_v0300_channel_num, DispChannelClass, DispUserArea,
    NV_ERR_INVALID_STATE,
};
use nv_win_core::gpu::display::nvdisp_pushbuf::{PushBuf, PushBufError};
use nv_win_core::gpu::MmioAccess;

/// `NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER` (`kdispSetPushBufferParamsToPhysical_IMPL`).
pub const NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER: u32 = 0x2080_0a58;
/// Exact 56-byte params size of `0x2080_0a58` [E gsp_route.rs:8004].
pub const DISP_PB_PARAMS_BYTES: usize = 56;

// Field offsets inside the 56-byte `0x2080_0a58` params [E gsp_route.rs:8004-8121]:
/// `u32` address space: 1 = sysmem, 2 = vidmem.
pub const PB_OFF_ADDR_SPACE: usize = 0x00;
/// `u64` physical address of the pushbuffer.
pub const PB_OFF_PHYS: usize = 0x08;
/// `u64` limit (size - 1) of the pushbuffer region.
pub const PB_OFF_LIMIT: usize = 0x10;
/// `u32` snoop flag (1 = snooped coherent PCIe reads for host sysmem).
pub const PB_OFF_SNOOP: usize = 0x18;
/// `u32` RM channel class (`0xca7d` / `0xca7e`).
pub const PB_OFF_CLASS: usize = 0x1c;
/// `u32` channel instance (HW channel number).
pub const PB_OFF_CH_INST: usize = 0x20;
/// `u8` valid flag (1).
pub const PB_OFF_VALID: usize = 0x24;
/// `u32` aperture (`3` = sysmem snooped, `1` = vidmem, `2` = sysmem non-snooped).
pub const PB_OFF_APERTURE: usize = 0x28;
/// `u32` pushbuffer size in bytes.
pub const PB_OFF_PB_SIZE: usize = 0x2c;
/// `u32` subdevice instance.
pub const PB_OFF_SUBDEV: usize = 0x30;

/// Address-space value for host system memory.
pub const PB_ADDR_SPACE_SYSMEM: u32 = 1;
/// Address-space value for video memory.
pub const PB_ADDR_SPACE_VIDMEM: u32 = 2;
/// Aperture value for snooped host system memory.
pub const PB_APERTURE_SYSMEM_SNOOPED: u32 = 3;

/// Size of the 40-byte `NvDispDmaChannelAllocParams` (`_nv040098rm` DMA alloc params).
pub const DISP_DMA_ALLOC_PARAMS_BYTES: usize = 40;

/// Pushbuffer ring size per display channel: 64 KiB = 16 pre-allocated 4 KiB slots.
/// `validate_pb_size(size, 0)` requires `size >= (1 << 12) - 1`; 64 KiB also satisfies
/// `pb_size_log2 = 4` (`1 << 16`).
pub const DISP_PUSHBUFFER_BYTES: usize = 0x1_0000;
/// One pushbuffer slot (matches `nvdisp_pushbuf::RING_BYTES`).
pub const DISP_PB_SLOT_BYTES: usize = 0x1000;
/// Number of pre-allocated pushbuffer slots per channel ring.
pub const DISP_PB_SLOTS: usize = DISP_PUSHBUFFER_BYTES / DISP_PB_SLOT_BYTES;
/// Ring-tail reserve: wrap to slot 0 before the last `DISP_PB_TAIL_RESERVE` bytes so a
/// window flip (`MAX_WINDOW_FLIP_BYTES`) always fits without splitting across the wrap.
pub const DISP_PB_TAIL_RESERVE: u32 = 0x100;
/// Wrap limit for the CPU-side PUT cursor.
pub const DISP_PB_PUT_LIMIT: u32 = DISP_PUSHBUFFER_BYTES as u32 - DISP_PB_TAIL_RESERVE;

/// Channel indices inside `DispChannelManager::channels`.
pub const DISP_CH_CORE: usize = 0;
pub const DISP_CH_WINDOW: usize = 1;
pub const DISP_CHANNEL_COUNT: usize = 2;

/// Encodes the 56-byte `0x2080_0a58` pushbuffer params for a system-memory pushbuffer
/// (snooped, aperture 3) exactly like Linux `set_disp_channel_pushbuf` [E]. Pure function —
/// unit-tested against the gsp_route.rs field map.
pub fn encode_pushbuf_params(
    out: &mut [u8; DISP_PB_PARAMS_BYTES],
    class: u32,
    channel_num: u32,
    phys: u64,
    size: u64,
    subdev: u32,
) {
    for b in out.iter_mut() {
        *b = 0;
    }
    wr_u32(out, PB_OFF_ADDR_SPACE, PB_ADDR_SPACE_SYSMEM);
    wr_u64(out, PB_OFF_PHYS, phys);
    wr_u64(out, PB_OFF_LIMIT, size.saturating_sub(1));
    wr_u32(out, PB_OFF_SNOOP, 1);
    wr_u32(out, PB_OFF_CLASS, class);
    wr_u32(out, PB_OFF_CH_INST, channel_num);
    out[PB_OFF_VALID] = 1;
    wr_u32(out, PB_OFF_APERTURE, PB_APERTURE_SYSMEM_SNOOPED);
    wr_u32(out, PB_OFF_PB_SIZE, size as u32);
    wr_u32(out, PB_OFF_SUBDEV, subdev);
}

/// Encodes the 40-byte `NvDispDmaChannelAllocParams` for a display DMA channel.
/// `h_object_buffer` stays 0: on Blackwell CA `0x2080_0a58` resolves the pushbuffer
/// physically [E gsp_route.rs:12532]. `flags = 0` -> `connect_pb_at_grab() == true`.
pub fn encode_dma_alloc_params(
    out: &mut [u8; DISP_DMA_ALLOC_PARAMS_BYTES],
    channel_instance: u32,
    initial_get_put_offset: u32,
) {
    for b in out.iter_mut() {
        *b = 0;
    }
    wr_u32(out, 0x00, channel_instance); // channel_instance
                                         // +0x04 h_object_buffer = 0, +0x08 h_object_notify = 0, +0x0c offset = 0
                                         // +0x10 p_control (u64) = 0
                                         // +0x18 flags = 0 (connect_pb_at_grab = true), +0x1c initial_get_put_offset
    wr_u32(out, 0x1c, initial_get_put_offset);
    // +0x20 h_object_error = 0, +0x24 pad = 0
}

#[inline]
fn wr_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn wr_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// One live display channel: RM object handle + NonPaged pushbuffer ring + BAR0 user area.
pub struct DispChannel {
    pub present: bool,
    /// RM class (`0xca7d` core / `0xca7e` window).
    pub class: u32,
    /// NvDisplay v03_00 HW channel number (core = 0, window 0 = 1).
    pub channel_num: u32,
    /// GSP-RM object handle from `GSP_RM_ALLOC`.
    pub object_handle: u32,
    /// BAR0 user-area (PUT/GET) placement from `nvdisp_user_area`.
    pub user_area: DispUserArea,
    /// NonPagedPool coherent pushbuffer ring (16 x 4 KiB slots). Allocated once at PASSIVE.
    pushbuf: Option<DmaAllocation>,
    /// Best-effort GPU VA mapping of the pushbuffer inside the KMD window (0 = unmapped;
    /// Blackwell display FE consumes the physical registration from `0x2080_0a58`).
    pub gpu_va: u64,
    /// CPU-side mirror of the channel PUT byte offset.
    put: u32,
}

impl DispChannel {
    const fn empty() -> Self {
        Self {
            present: false,
            class: 0,
            channel_num: 0,
            object_handle: 0,
            user_area: DispUserArea { offset: 0, size: 0 },
            pushbuf: None,
            gpu_va: 0,
            put: 0,
        }
    }

    pub const fn put(&self) -> u32 {
        self.put
    }

    /// BAR0 `PUT` register offset for this channel.
    pub const fn put_reg(&self) -> u32 {
        self.user_area.offset + DispUserArea::PUT_OFF
    }

    /// BAR0 `GET` register offset for this channel.
    pub const fn get_reg(&self) -> u32 {
        self.user_area.offset + DispUserArea::GET_OFF
    }
}

/// Per-adapter display channel manager (NonPagedPool). Owns the core + window channels and
/// serializes pushbuffer staging across PASSIVE DDIs and the DIRQL flip path.
pub struct DispChannelManager {
    /// Serializes `put` and pushbuffer staging. Taken via `lock_raise_to_dpc` at PASSIVE or
    /// `lock_at_dpc` at >= DISPATCH_LEVEL — never a blocking wait.
    pub lock: SpinLock,
    pub ready: bool,
    pub profile: DisplayProfile,
    next_handle: u32,
    /// RM handle of the NvDisplay parent object (`DisplayProfile::disp_class`, `0xca70` on
    /// Blackwell2) allocated under the internal device before any channel; every display
    /// channel is allocated (and freed) under this handle. 0 = not allocated.
    /// [D `rmapi::allocation` 621.01 registry] [E nvdriver-linux `resources.rs`].
    pub disp_object_handle: u32,
    pub channels: [DispChannel; DISP_CHANNEL_COUNT],
}

/// Narrow RM transport seam for the display alloc sequence so `allocate_live` /
/// `release_live` are unit-testable with a mock GSP ([V]). Implemented by
/// [`GspRuntimeSession`] with the live `forward_rm_*_live` calls; the display code never
/// sees anything else.
pub trait DispRmTransport {
    /// Internal client handle (`static_info.internal_client`).
    fn disp_client(&self) -> u32;
    /// Internal device handle (`static_info.internal_device`, class `0x0080`).
    fn disp_device(&self) -> u32;
    /// Internal subdevice handle (`static_info.internal_subdevice`, class `0x2080`).
    fn disp_subdevice(&self) -> u32;
    /// Flat RM control (routes `0x0080`/`0x2080` commands like `forward_rm_control_live`).
    fn disp_rm_control(
        &mut self,
        bar0: &mut MappedBar0,
        cmd: u32,
        params: &mut [u8],
    ) -> Result<NvStatus, NvStatus>;
    /// `GSP_RM_ALLOC` of `class` under `parent` ([`gsp_session::GspRuntimeSession::forward_rm_alloc_live`]).
    fn disp_rm_alloc(
        &mut self,
        bar0: &mut MappedBar0,
        client: u32,
        parent: u32,
        object: u32,
        class: u32,
        params: &mut [u8],
    ) -> Result<NvStatus, NvStatus>;
    /// `GSP_RM_FREE` of `object` under `parent` ([`gsp_session::GspRuntimeSession::forward_rm_free_live`]).
    fn disp_rm_free(
        &mut self,
        bar0: &mut MappedBar0,
        client: u32,
        parent: u32,
        object: u32,
    ) -> Result<NvStatus, NvStatus>;
}

impl DispRmTransport for GspRuntimeSession {
    fn disp_client(&self) -> u32 {
        self.static_info.internal_client
    }
    fn disp_device(&self) -> u32 {
        self.static_info.internal_device
    }
    fn disp_subdevice(&self) -> u32 {
        self.static_info.internal_subdevice
    }
    fn disp_rm_control(
        &mut self,
        bar0: &mut MappedBar0,
        cmd: u32,
        params: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        self.forward_rm_control_live(bar0, cmd, params)
    }
    fn disp_rm_alloc(
        &mut self,
        bar0: &mut MappedBar0,
        client: u32,
        parent: u32,
        object: u32,
        class: u32,
        params: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        self.forward_rm_alloc_live(bar0, client, parent, object, class, params)
    }
    fn disp_rm_free(
        &mut self,
        bar0: &mut MappedBar0,
        client: u32,
        parent: u32,
        object: u32,
    ) -> Result<NvStatus, NvStatus> {
        self.forward_rm_free_live(bar0, client, parent, object)
    }
}

impl DispChannelManager {
    /// Allocates and zero-initializes the manager in NonPagedPool (mirrors
    /// `HwExecManager::alloc_uninit`). `Option<DmaAllocation>` is zero-valid (`None` == null
    /// pointer niche), `SpinLock::uninit` zeroes the raw lock until `init`.
    #[inline(never)]
    pub unsafe fn alloc_uninit() -> *mut Self {
        let raw =
            unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, size_of::<Self>(), NVWIN_POOL_TAG) };
        if raw.is_null() {
            return ptr::null_mut();
        }
        let p = raw.cast::<Self>();
        unsafe {
            ptr::write_bytes(p, 0, 1);
            (*p).next_handle = 0x6d00_0001;
            (*p).lock.init();
        }
        p
    }

    /// Frees the pool block. DMA pushbuffers and RM objects must already be released by
    /// `release_live` (which needs the GSP session).
    pub unsafe fn destroy(ptr: *mut Self) {
        if !ptr.is_null() {
            unsafe {
                let m = &mut *ptr;
                for ch in m.channels.iter_mut() {
                    if let Some(mut pb) = ch.pushbuf.take() {
                        pb.free();
                    }
                }
                ExFreePoolWithTag(ptr.cast(), NVWIN_POOL_TAG);
            }
        }
    }

    /// Offline-test constructor: a ready manager with both channels present and
    /// pre-allocated pushbuffer rings, mirroring the end state of `allocate_live`
    /// without any GSP-RM traffic (test builds only).
    #[cfg(test)]
    pub(crate) fn offline_manager_for_tests() -> Self {
        let mut m = Self {
            lock: SpinLock::uninit(),
            ready: true,
            profile: DisplayProfile::for_family(ArchFamily::Blackwell2),
            next_handle: 0x6d00_0001,
            // Mirrors the fixed `allocate_live` order: the NvDisplay parent object takes
            // the first handle, then core/window channels under it.
            disp_object_handle: 0x6d00_0001,
            channels: [DispChannel::empty(), DispChannel::empty()],
        };
        unsafe { m.lock.init() };
        m.next_handle = 0x6d00_0001 + 1 + DISP_CHANNEL_COUNT as u32;
        for (idx, class) in [0xca7d_u32, 0xca7e].into_iter().enumerate() {
            let kind = DispChannelClass::from_rm_class(class).expect("known class");
            let num = idx as u32;
            let ch = &mut m.channels[idx];
            ch.present = true;
            ch.class = class;
            ch.channel_num = num;
            ch.object_handle = 0x6d00_0001 + 1 + idx as u32;
            ch.user_area = nvdisp_user_area(kind, num);
            ch.pushbuf = Some(
                unsafe {
                    DmaAllocation::alloc_coherent(DISP_PUSHBUFFER_BYTES, DEFAULT_DMA_MAX_PHYS)
                }
                .expect("host mock allocates"),
            );
            ch.gpu_va = 0;
            ch.put = 0;
        }
        m
    }

    /// Offline-test accessor: reads one little-endian pushbuffer word of channel
    /// `ch_idx` at byte offset `byte_off` (test builds only).
    #[cfg(test)]
    pub(crate) fn test_pushbuf_word(&self, ch_idx: usize, byte_off: usize) -> Option<u32> {
        let ch = self.channels.get(ch_idx)?;
        let pb = ch.pushbuf.as_ref()?;
        if byte_off.checked_add(4)? > DISP_PUSHBUFFER_BYTES {
            return None;
        }
        let p = unsafe { pb.as_ptr().add(byte_off) }.cast::<u32>();
        Some(unsafe { p.read_unaligned() })
    }

    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1);
        if self.next_handle < 0x6d00_0001 {
            self.next_handle = 0x6d00_0001;
        }
        h
    }

    /// PASSIVE_LEVEL with `gsp_lock` held: allocates the NvDisplay parent object and the
    /// core (`0xca7d`) / window (`0xca7e`) display channels through the live GSP-RM session.
    ///
    /// The parent hierarchy is evidence-pinned, not guessed: the 621.01 Windows RM registry
    /// table (`nv_win_core::rmapi::allocation`, [D] `1402c5f16..5fde`) requires display
    /// channel classes (`0xca7d`/`0xca7e`, 40-byte params) to be allocated under the
    /// NvDisplay family (`0xc570`), and the NvDisplay object (`0xca70`, 0 param bytes, single
    /// instance) under the device (`0x0080`); the Linux reference's generated 580.178.04 RM
    /// metadata (`resources.rs`, [E]) pins the same edges via internal classes. Allocating a
    /// channel directly under the subdevice (`0x2080`) is rejected by GSP-RM with
    /// `NV_ERR_INVALID_OBJECT_PARENT` (`0x36`) — exactly the stage-1 klog `DispAlEr c=0x36`
    /// [O].
    ///
    /// # Safety
    /// Caller must hold `gsp_lock` at PASSIVE_LEVEL with `gsp.ready == true`.
    #[inline(never)]
    pub unsafe fn allocate_live<T: DispRmTransport>(
        &mut self,
        gsp: &mut T,
        bar0: &mut MappedBar0,
        hw_exec: *mut HwExecManager,
        family: ArchFamily,
    ) -> NvStatus {
        if self.ready {
            return NvStatus::OK;
        }
        let profile = DisplayProfile::for_family(family);
        if !profile.is_nvdisplay {
            return NvStatus::NOT_SUPPORTED;
        }
        let client = gsp.disp_client();
        let device = gsp.disp_device();
        let subdev = gsp.disp_subdevice();
        if client == 0 || device == 0 || subdev == 0 {
            return NvStatus::NOT_SUPPORTED;
        }
        self.profile = profile;
        // 0. NvDisplay parent object (`0xca70` on Blackwell2) under the internal DEVICE,
        //    zero param bytes (registry rule `Class::optional(0, &[0x0080]).single()`).
        let disp_handle = self.alloc_handle();
        let res = gsp.disp_rm_alloc(
            bar0,
            client,
            device,
            disp_handle,
            profile.disp_class,
            &mut [],
        );
        if !matches!(res, Ok(NvStatus::OK)) {
            klog::record(
                b"DispParEr",
                u64::from(profile.disp_class),
                u64::from(disp_handle),
                u64::from(res.unwrap_or_else(|e| e).0),
                0,
            );
            return match res {
                Ok(s) => s,
                Err(e) => e,
            };
        }
        self.disp_object_handle = disp_handle;
        klog::record(
            b"DispPar",
            u64::from(profile.disp_class),
            u64::from(disp_handle),
            u64::from(device),
            0,
        );
        let specs = [
            (profile.core_channel_class, DISP_CH_CORE),
            (profile.window_channel_class, DISP_CH_WINDOW),
        ];
        for (class, idx) in specs {
            let Some(kind) = DispChannelClass::from_rm_class(class).ok() else {
                self.unwind_alloc_locked(gsp, bar0, client, device);
                return NvStatus::NOT_SUPPORTED;
            };
            if !kind.is_dma() {
                self.unwind_alloc_locked(gsp, bar0, client, device);
                return NvStatus::NOT_SUPPORTED;
            }
            let ch_num =
                match nvdisp_v0300_channel_num(kind, 0, profile.head_mask(), profile.window_mask())
                {
                    Ok(v) => v,
                    Err(e) => {
                        self.unwind_alloc_locked(gsp, bar0, client, device);
                        return e;
                    }
                };
            // 1. NonPaged coherent pushbuffer ring (16 x 4 KiB slots, pre-allocated).
            let Some(pb) = (unsafe {
                DmaAllocation::alloc_coherent(DISP_PUSHBUFFER_BYTES, DEFAULT_DMA_MAX_PHYS)
            }) else {
                self.unwind_alloc_locked(gsp, bar0, client, device);
                return NvStatus::INSUFFICIENT_RESOURCES;
            };
            let phys = pb.phys_addr();
            // 2. Register the physical pushbuffer with GSP-RM (0x2080_0a58, to the subdevice).
            let mut pb_params = [0u8; DISP_PB_PARAMS_BYTES];
            encode_pushbuf_params(
                &mut pb_params,
                class,
                ch_num,
                phys,
                DISP_PUSHBUFFER_BYTES as u64,
                subdev,
            );
            let res = gsp.disp_rm_control(
                bar0,
                NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER,
                &mut pb_params[..],
            );
            if !matches!(res, Ok(NvStatus::OK)) {
                klog::record(
                    b"DispPbEr",
                    u64::from(class),
                    u64::from(ch_num),
                    u64::from(res.unwrap_or_else(|e| e).0),
                    0,
                );
                let status = match res {
                    Ok(s) => s,
                    Err(e) => e,
                };
                self.unwind_alloc_locked(gsp, bar0, client, device);
                return status;
            }
            // 3. GSP_RM_ALLOC of the channel class UNDER THE NVDISPLAY OBJECT from step 0
            //    (registry rule `Class::required(40, &[0xc570])`; never the subdevice).
            let handle = self.alloc_handle();
            let mut alloc_params = [0u8; DISP_DMA_ALLOC_PARAMS_BYTES];
            encode_dma_alloc_params(&mut alloc_params, ch_num, 0);
            let res = gsp.disp_rm_alloc(
                bar0,
                client,
                disp_handle,
                handle,
                class,
                &mut alloc_params[..],
            );
            if !matches!(res, Ok(NvStatus::OK)) {
                klog::record(
                    b"DispAlEr",
                    u64::from(class),
                    u64::from(handle),
                    u64::from(res.unwrap_or_else(|e| e).0),
                    0,
                );
                // Preserve the true RM status (e.g. 0x36 INVALID_OBJECT_PARENT) instead of
                // collapsing it to NV_ERR_GENERIC — StartDevice and the klog need it.
                let status = match res {
                    Ok(s) => s,
                    Err(e) => e,
                };
                self.unwind_alloc_locked(gsp, bar0, client, device);
                return status;
            }
            // 4. Best-effort GPU VA mapping into the KMD window (same MMU helpers hw_exec
            //    uses for GR rings). Failure is non-fatal: the display FE uses the physical
            //    registration from step 2 on Blackwell.
            let gpu_va = if !hw_exec.is_null() {
                let hw = unsafe { &mut *hw_exec };
                let va_idx = hw.vaspaces.iter().position(|v| {
                    v.in_use
                        && v.pd_bound
                        && v.root_ap == nv_win_core::mmu::Aperture::SystemCoherent
                });
                match va_idx {
                    Some(i) => unsafe {
                        hw.map_disp_buffer_va(i, phys, DISP_PUSHBUFFER_BYTES)
                            .unwrap_or(0)
                    },
                    None => 0,
                }
            } else {
                0
            };
            if gpu_va != 0 {
                flush_tlb_gb202(bar0);
            }
            let ch = &mut self.channels[idx];
            ch.present = true;
            ch.class = class;
            ch.channel_num = ch_num;
            ch.object_handle = handle;
            ch.user_area = nvdisp_user_area(kind, ch_num);
            ch.pushbuf = Some(pb);
            ch.gpu_va = gpu_va;
            ch.put = 0;
            klog::record(
                b"DispChan",
                u64::from(class),
                u64::from(ch_num),
                u64::from(handle),
                gpu_va,
            );
        }
        self.ready = true;
        NvStatus::OK
    }

    /// Best-effort unwind of everything `allocate_live` allocated so far after a failure:
    /// completed channels (RM free under the NvDisplay object + pushbuffer free), then the
    /// NvDisplay parent object itself (RM free under the device). Children are freed before
    /// their parent. PASSIVE_LEVEL with `gsp_lock` held.
    fn unwind_alloc_locked<T: DispRmTransport>(
        &mut self,
        gsp: &mut T,
        bar0: &mut MappedBar0,
        client: u32,
        device: u32,
    ) {
        let disp_handle = self.disp_object_handle;
        for ch in self.channels.iter_mut() {
            if ch.present && ch.object_handle != 0 && client != 0 && disp_handle != 0 {
                let _ = gsp.disp_rm_free(bar0, client, disp_handle, ch.object_handle);
            }
            ch.object_handle = 0;
            ch.present = false;
            if let Some(mut pb) = ch.pushbuf.take() {
                pb.free();
            }
            ch.put = 0;
        }
        if disp_handle != 0 && client != 0 && device != 0 {
            let _ = gsp.disp_rm_free(bar0, client, device, disp_handle);
        }
        self.disp_object_handle = 0;
    }

    /// PASSIVE_LEVEL with `gsp_lock` held: frees RM channel objects (under the NvDisplay
    /// parent object), the NvDisplay parent object itself (under the device), and the
    /// pushbuffers — children before parent, mirroring the alloc hierarchy.
    ///
    /// # Safety
    /// Caller must hold `gsp_lock` at PASSIVE_LEVEL; `gsp.ready` must still be true.
    #[inline(never)]
    pub unsafe fn release_live<T: DispRmTransport>(&mut self, gsp: &mut T, bar0: &mut MappedBar0) {
        if !self.ready {
            return;
        }
        let client = gsp.disp_client();
        let device = gsp.disp_device();
        let disp_handle = self.disp_object_handle;
        for ch in self.channels.iter_mut() {
            if ch.present && ch.object_handle != 0 && client != 0 && disp_handle != 0 {
                let _ = gsp.disp_rm_free(bar0, client, disp_handle, ch.object_handle);
                ch.object_handle = 0;
            }
            if let Some(mut pb) = ch.pushbuf.take() {
                pb.free();
            }
            ch.present = false;
            ch.put = 0;
        }
        if disp_handle != 0 && client != 0 && device != 0 {
            let _ = gsp.disp_rm_free(bar0, client, device, disp_handle);
        }
        self.disp_object_handle = 0;
        self.ready = false;
    }

    /// Stages one method stream into channel `ch_idx`'s pre-allocated pushbuffer slots and
    /// kicks the channel `PUT` register. Usable at `<= DIRQL` on the
    /// `DxgkDdiSetVidPnSourceAddress` `_KTEXT` path: no allocation, no GSP-RM call, no
    /// blocking lock, no paged memory — only pushbuffer writes + one volatile PUT MMIO write.
    ///
    /// `encode` receives a `PushBuf` positioned at the current PUT and must only append
    /// methods. Returns the new PUT value written to BAR0.
    pub fn stage_and_kick(
        &mut self,
        ch_idx: usize,
        bar0: &mut MappedBar0,
        encode: impl FnOnce(&mut PushBuf<'_>) -> Result<(), PushBufError>,
    ) -> Result<u32, NvStatus> {
        // Take the channel lock at the current IRQL (raises to DPC at PASSIVE, AtDpc above).
        // The guard is taken through a raw place pointer so it does not borrow `self`
        // (the manager outlives this call); the lock still serializes staging.
        let lock = unsafe { &*core::ptr::addr_of!(self.lock) };
        if SpinLock::at_or_above_dpc() {
            let _guard = unsafe { lock.lock_at_dpc() };
            self.stage_locked(ch_idx, bar0, encode)
        } else {
            let _guard = unsafe { lock.lock_raise_to_dpc() };
            self.stage_locked(ch_idx, bar0, encode)
        }
    }

    /// `stage_and_kick` body with the channel lock already held.
    fn stage_locked(
        &mut self,
        ch_idx: usize,
        bar0: &mut MappedBar0,
        encode: impl FnOnce(&mut PushBuf<'_>) -> Result<(), PushBufError>,
    ) -> Result<u32, NvStatus> {
        let ch = self
            .channels
            .get_mut(ch_idx)
            .filter(|c| c.present)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let Some(pb) = ch.pushbuf.as_mut() else {
            return Err(NV_ERR_INVALID_STATE);
        };
        // SAFETY: exclusive access to the pushbuffer is guaranteed by the channel lock;
        // the buffer is NonPagedPool coherent DMA, non-paged at any IRQL.
        let buf = unsafe {
            core::slice::from_raw_parts_mut(
                pb.as_mut_ptr().cast::<u32>(),
                DISP_PUSHBUFFER_BYTES / 4,
            )
        };
        let mut pbw = PushBuf::new_at(buf, (ch.put / 4) as usize);
        // Wrap to ring start when the tail reserve is reached: emit JUMP(0), reset cursor.
        if pbw.byte_offset() >= DISP_PB_PUT_LIMIT {
            pbw.push_jump(0)
                .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
            ch.put = 0;
            pbw = PushBuf::new_at(buf, 0);
        }
        encode(&mut pbw).map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
        let new_put = pbw.byte_offset();
        if (new_put & 3) != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        ch.put = new_put;
        // Make all pushbuffer writes visible before the PUT doorbell.
        fence(Ordering::SeqCst);
        let put_reg = ch.put_reg();
        bar0.write32(put_reg, new_put);
        Ok(new_put)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_win_core::gpu::display::nvdisp_pushbuf::{
        encode_window_flip, pack_win_present_control, WindowFlip, DRM_FORMAT_XRGB8888, WIN_UPDATE,
    };
    use nv_win_core::gpu::MmioAccess;

    // Merge note: the AtDpc-level spinlock mocks formerly defined here were removed;
    // tests/miniport/host.rs (game/main side) now provides KeInitializeSpinLock,
    // KeAcquireSpinLockAtDpcLevel and KeReleaseSpinLockFromDpcLevel crate-wide,
    // including TEST_IRQL assertions. Display tests that acquire the lock at
    // DISPATCH_LEVEL must set the host IRQL accordingly.

    #[test]
    fn pushbuf_params_0x2080_0a58_match_linux_layout() {
        // Field map from Linux gsp_route.rs::set_disp_channel_pushbuf [E].
        let mut p = [0u8; DISP_PB_PARAMS_BYTES];
        encode_pushbuf_params(&mut p, 0xca7d, 0, 0x1_2345_6000, 0x1_0000, 7);
        assert_eq!(u32::from_le_bytes(p[0x00..0x04].try_into().unwrap()), 1); // sysmem
        assert_eq!(
            u64::from_le_bytes(p[0x08..0x10].try_into().unwrap()),
            0x1_2345_6000
        );
        assert_eq!(
            u64::from_le_bytes(p[0x10..0x18].try_into().unwrap()),
            0xffff
        );
        assert_eq!(u32::from_le_bytes(p[0x18..0x1c].try_into().unwrap()), 1); // snoop
        assert_eq!(
            u32::from_le_bytes(p[0x1c..0x20].try_into().unwrap()),
            0xca7d
        );
        assert_eq!(u32::from_le_bytes(p[0x20..0x24].try_into().unwrap()), 0); // ch_inst
        assert_eq!(p[0x24], 1); // valid
        assert_eq!(u32::from_le_bytes(p[0x28..0x2c].try_into().unwrap()), 3); // aperture
        assert_eq!(
            u32::from_le_bytes(p[0x2c..0x30].try_into().unwrap()),
            0x1_0000
        );
        assert_eq!(u32::from_le_bytes(p[0x30..0x34].try_into().unwrap()), 7); // subdev
        assert_eq!(p.len(), 56);
    }

    #[test]
    fn dma_alloc_params_match_nv040098rm_40_bytes() {
        let mut p = [0u8; DISP_DMA_ALLOC_PARAMS_BYTES];
        encode_dma_alloc_params(&mut p, 1, 0);
        assert_eq!(u32::from_le_bytes(p[0x00..0x04].try_into().unwrap()), 1); // channel_instance
        assert_eq!(&p[0x04..0x1c], &[0u8; 0x18]); // h_object_buffer/notify/offset/p_control
        assert_eq!(u32::from_le_bytes(p[0x18..0x1c].try_into().unwrap()), 0); // flags -> connect_pb_at_grab
        assert_eq!(u32::from_le_bytes(p[0x1c..0x20].try_into().unwrap()), 0); // initial get/put
        assert!(p[0x20..].iter().all(|&b| b == 0));
    }

    fn make_manager_with_pb() -> DispChannelManager {
        let mut m = DispChannelManager {
            lock: SpinLock::uninit(),
            ready: true,
            profile: DisplayProfile::for_family(ArchFamily::Blackwell2),
            next_handle: 0x6d00_0001,
            disp_object_handle: 0,
            channels: [DispChannel::empty(), DispChannel::empty()],
        };
        unsafe { m.lock.init() };
        let pb =
            unsafe { DmaAllocation::alloc_coherent(DISP_PUSHBUFFER_BYTES, DEFAULT_DMA_MAX_PHYS) }
                .expect("host mock allocates");
        let ch = &mut m.channels[DISP_CH_WINDOW];
        ch.present = true;
        ch.class = 0xca7e;
        ch.channel_num = 1;
        ch.object_handle = 0x6d00_0001;
        ch.user_area = nvdisp_user_area(DispChannelClass::Window, 1);
        ch.pushbuf = Some(pb);
        ch.gpu_va = 0;
        ch.put = 0;
        m
    }

    #[test]
    fn window_user_area_is_0x690000_and_core_put_is_0x680000() {
        let core = nvdisp_user_area(DispChannelClass::Core, 0);
        assert_eq!(core.offset, 0x0068_0000);
        assert_eq!(core.size, 0x0001_0000);
        let win = nvdisp_user_area(DispChannelClass::Window, 1);
        assert_eq!(win.offset, (1 + 0x68f) * 0x1000);
        assert_eq!(win.offset, 0x0069_0000);
        assert_eq!(win.size, 0x1000);
    }

    #[test]
    fn stage_and_kick_encodes_flip_and_writes_put_no_alloc() {
        let mut m = make_manager_with_pb();
        let bar = unsafe {
            MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
        }
        .expect("mock map");
        let mut bar = bar;
        let flip = WindowFlip {
            width: 1920,
            height: 1080,
            cropped_w: 1920,
            cropped_h: 1080,
            out_w: 1920,
            out_h: 1080,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            block_linear: false,
            log2_gobs_per_block_y: 0,
            pitch_bytes_or_blocks: 1920 * 4,
            ctx_dma_iso: 0,
            surface_addr: 0x1_0000_0000,
            aperture: 1,
            clamp_limited_range: false,
            control: pack_win_present_control(false, 1),
            update_flags: 1,
        };
        // Force the next pool allocation to fail: the DIRQL path must not allocate.
        crate::host::fail_next_allocation();
        let put = m
            .stage_and_kick(DISP_CH_WINDOW, &mut bar, |pb| {
                encode_window_flip(pb, ArchFamily::Blackwell2, &flip)
            })
            .expect("stage ok");
        assert!(put > 0 && put % 4 == 0);
        // PUT register of window channel 1 user area was kicked.
        let put_reg = m.channels[DISP_CH_WINDOW].put_reg();
        assert_eq!(put_reg, 0x0069_0000);
        assert_eq!(bar.read32(put_reg), put);
        assert_eq!(m.channels[DISP_CH_WINDOW].put(), put);
        // The method stream starts with WIN_SET_CONTROL (0x0308) non-inc? push_one ->
        // inc header at method 0x0308 count 1.
        let ch = &m.channels[DISP_CH_WINDOW];
        let pb = ch.pushbuf.as_ref().unwrap();
        let words =
            unsafe { core::slice::from_raw_parts(pb.as_ptr().cast::<u32>(), (put / 4) as usize) };
        // inc header: (count << 18) | method_off.
        assert_eq!(words[0] & 0xfffc, 0x0308); // WIN_SET_CONTROL
        assert_eq!(words[0] >> 18, 1);
        assert!(words.len() >= 4);
        // Last method pair is WIN_UPDATE (0x0200) with the update flags.
        let n = words.len();
        assert_eq!(words[n - 2] & 0xfffc, WIN_UPDATE);
        assert_eq!(words[n - 2] >> 18, 1);
        assert_eq!(words[n - 1], 1);
        unsafe { bar.unmap() };
    }

    #[test]
    fn stage_and_kick_wraps_ring_to_zero_near_tail() {
        let mut m = make_manager_with_pb();
        let bar = unsafe {
            MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
        }
        .unwrap();
        let mut bar = bar;
        // Put the cursor into the tail reserve.
        m.channels[DISP_CH_CORE].present = true;
        m.channels[DISP_CH_CORE].user_area = nvdisp_user_area(DispChannelClass::Core, 0);
        m.channels[DISP_CH_CORE].pushbuf = m.channels[DISP_CH_WINDOW].pushbuf.take();
        m.channels[DISP_CH_CORE].put = DISP_PB_PUT_LIMIT;
        let put = m
            .stage_and_kick(DISP_CH_CORE, &mut bar, |pb| pb.push_one(WIN_UPDATE, 7))
            .expect("wrap+stage");
        // After wrap the cursor reset to 0, wrote 2 dwords (jump word was emitted at old
        // cursor first, but the returned PUT is the post-wrap position).
        assert_eq!(put, 8);
        assert_eq!(bar.read32(0x0068_0000), 8);
        unsafe { bar.unmap() };
    }

    #[test]
    fn stage_and_kick_rejects_unknown_channel() {
        let mut m = make_manager_with_pb();
        m.channels[DISP_CH_WINDOW].present = false;
        let bar = unsafe {
            MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
        }
        .unwrap();
        let mut bar = bar;
        assert_eq!(
            m.stage_and_kick(DISP_CH_WINDOW, &mut bar, |pb| pb.push_one(WIN_UPDATE, 1)),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            m.stage_and_kick(9, &mut bar, |pb| pb.push_one(WIN_UPDATE, 1)),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        unsafe { bar.unmap() };
    }

    // ---- Mock-GSP alloc-sequence tests (stage-1 DispAlEr 0x36 follow-up) [V] ----

    use std::vec::Vec;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum MockCall {
        Control {
            cmd: u32,
            params: Vec<u8>,
        },
        Alloc {
            client: u32,
            parent: u32,
            object: u32,
            class: u32,
            params: Vec<u8>,
        },
        Free {
            client: u32,
            parent: u32,
            object: u32,
        },
    }

    /// Mock GSP-RM transport: records every call; `fail_class` scripts an RM rejection
    /// returned as `Ok(status)` exactly like `forward_rm_alloc_live` does for a firmware
    /// rejection (transport OK, RM status nonzero).
    struct MockDispRm {
        client: u32,
        device: u32,
        subdev: u32,
        calls: Vec<MockCall>,
        fail_class: Option<(u32, NvStatus)>,
    }

    impl MockDispRm {
        fn new() -> Self {
            Self {
                client: 0x100,
                device: 0x200,
                subdev: 0x300,
                calls: Vec::new(),
                fail_class: None,
            }
        }
    }

    impl DispRmTransport for MockDispRm {
        fn disp_client(&self) -> u32 {
            self.client
        }
        fn disp_device(&self) -> u32 {
            self.device
        }
        fn disp_subdevice(&self) -> u32 {
            self.subdev
        }
        fn disp_rm_control(
            &mut self,
            _bar0: &mut MappedBar0,
            cmd: u32,
            params: &mut [u8],
        ) -> Result<NvStatus, NvStatus> {
            self.calls.push(MockCall::Control {
                cmd,
                params: params.to_vec(),
            });
            Ok(NvStatus::OK)
        }
        fn disp_rm_alloc(
            &mut self,
            _bar0: &mut MappedBar0,
            client: u32,
            parent: u32,
            object: u32,
            class: u32,
            params: &mut [u8],
        ) -> Result<NvStatus, NvStatus> {
            self.calls.push(MockCall::Alloc {
                client,
                parent,
                object,
                class,
                params: params.to_vec(),
            });
            if let Some((c, st)) = self.fail_class {
                if c == class {
                    return Ok(st);
                }
            }
            Ok(NvStatus::OK)
        }
        fn disp_rm_free(
            &mut self,
            _bar0: &mut MappedBar0,
            client: u32,
            parent: u32,
            object: u32,
        ) -> Result<NvStatus, NvStatus> {
            self.calls.push(MockCall::Free {
                client,
                parent,
                object,
            });
            Ok(NvStatus::OK)
        }
    }

    fn unready_manager() -> DispChannelManager {
        let m = DispChannelManager {
            lock: SpinLock::uninit(),
            ready: false,
            profile: DisplayProfile::for_family(ArchFamily::Blackwell2),
            next_handle: 0x6d00_0001,
            disp_object_handle: 0,
            channels: [DispChannel::empty(), DispChannel::empty()],
        };
        unsafe { m.lock.init() };
        m
    }

    fn mock_bar0() -> MappedBar0 {
        unsafe {
            MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
        }
        .expect("mock map")
    }

    fn rd_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    /// The corrected sequence: NvDisplay parent object (0xca70) under the device first,
    /// then per channel the 0x2080_0a58 pushbuffer control (to the subdevice) and the
    /// channel alloc UNDER the NvDisplay handle — never under the subdevice. This is the
    /// exact shape the 621.01 registry table and the Linux 580.178.04 metadata pin [D][E];
    /// the pre-fix code allocated the channels under the subdevice, which GSP-RM rejected
    /// with 0x36 INVALID_OBJECT_PARENT (stage-1 klog DispAlEr) [O].
    #[test]
    fn allocate_live_allocates_nvdisplay_parent_then_channels_under_it() {
        let mut m = unready_manager();
        let mut mock = MockDispRm::new();
        let mut bar = mock_bar0();
        let st = unsafe {
            m.allocate_live(
                &mut mock,
                &mut bar,
                core::ptr::null_mut(),
                ArchFamily::Blackwell2,
            )
        };
        assert_eq!(st, NvStatus::OK);
        assert!(m.ready);
        assert_eq!(m.disp_object_handle, 0x6d00_0001);
        assert_eq!(mock.calls.len(), 5, "calls: {:?}", mock.calls);

        // 0. GSP_RM_ALLOC 0xca70 under the DEVICE, zero param bytes.
        match &mock.calls[0] {
            MockCall::Alloc {
                client,
                parent,
                object,
                class,
                params,
            } => {
                assert_eq!(*client, 0x100);
                assert_eq!(*parent, 0x200, "NvDisplay object parent must be the device");
                assert_eq!(*object, 0x6d00_0001);
                assert_eq!(*class, 0xca70);
                assert_eq!(params.len(), 0, "0xca70 registry rule is 0 param bytes");
            }
            other => panic!("expected disp-object alloc first, got {other:?}"),
        }
        // 1. 0x2080_0a58 for the core channel (class 0xca7d, ch 0, subdevice instance).
        match &mock.calls[1] {
            MockCall::Control { cmd, params } => {
                assert_eq!(*cmd, NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER);
                assert_eq!(params.len(), DISP_PB_PARAMS_BYTES);
                assert_eq!(rd_u32(params, PB_OFF_CLASS), 0xca7d);
                assert_eq!(rd_u32(params, PB_OFF_CH_INST), 0);
                assert_eq!(rd_u32(params, PB_OFF_SUBDEV), 0x300);
                assert_eq!(rd_u32(params, PB_OFF_ADDR_SPACE), PB_ADDR_SPACE_SYSMEM);
                assert_eq!(rd_u32(params, PB_OFF_APERTURE), PB_APERTURE_SYSMEM_SNOOPED);
                assert_eq!(params[PB_OFF_VALID], 1);
            }
            other => panic!("expected pushbuf control, got {other:?}"),
        }
        // 2. GSP_RM_ALLOC 0xca7d UNDER THE NVDISPLAY HANDLE, 40-byte params, ch_instance 0.
        match &mock.calls[2] {
            MockCall::Alloc {
                client,
                parent,
                object,
                class,
                params,
            } => {
                assert_eq!(*client, 0x100);
                assert_eq!(
                    *parent, 0x6d00_0001,
                    "channel parent must be the NvDisplay object, not the subdevice"
                );
                assert_eq!(*object, 0x6d00_0002);
                assert_eq!(*class, 0xca7d);
                assert_eq!(params.len(), DISP_DMA_ALLOC_PARAMS_BYTES);
                assert_eq!(rd_u32(params, 0x00), 0, "channel_instance = core channel 0");
            }
            other => panic!("expected core channel alloc, got {other:?}"),
        }
        // 3. 0x2080_0a58 for the window channel (class 0xca7e, ch 1).
        match &mock.calls[3] {
            MockCall::Control { cmd, params } => {
                assert_eq!(*cmd, NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER);
                assert_eq!(rd_u32(params, PB_OFF_CLASS), 0xca7e);
                assert_eq!(rd_u32(params, PB_OFF_CH_INST), 1);
            }
            other => panic!("expected window pushbuf control, got {other:?}"),
        }
        // 4. GSP_RM_ALLOC 0xca7e under the same NvDisplay handle, ch_instance 1.
        match &mock.calls[4] {
            MockCall::Alloc {
                parent,
                object,
                class,
                params,
                ..
            } => {
                assert_eq!(*parent, 0x6d00_0001);
                assert_eq!(*object, 0x6d00_0003);
                assert_eq!(*class, 0xca7e);
                assert_eq!(
                    rd_u32(params, 0x00),
                    1,
                    "channel_instance = window channel 1"
                );
            }
            other => panic!("expected window channel alloc, got {other:?}"),
        }
        assert_eq!(m.channels[DISP_CH_CORE].object_handle, 0x6d00_0002);
        assert_eq!(m.channels[DISP_CH_WINDOW].object_handle, 0x6d00_0003);
        unsafe { bar.unmap() };
    }

    /// A firmware rejection must reach the caller as the TRUE RM status (0x36
    /// INVALID_OBJECT_PARENT — the stage-1 shape), not collapsed to NV_ERR_GENERIC, and the
    /// half-built hierarchy must be unwound (here: only the disp object, under the device).
    #[test]
    fn allocate_live_preserves_rm_status_and_unwinds_on_channel_rejection() {
        let mut m = unready_manager();
        let mut mock = MockDispRm::new();
        mock.fail_class = Some((0xca7d, NvStatus(0x36)));
        let mut bar = mock_bar0();
        let st = unsafe {
            m.allocate_live(
                &mut mock,
                &mut bar,
                core::ptr::null_mut(),
                ArchFamily::Blackwell2,
            )
        };
        assert_eq!(st, NvStatus(0x36), "true RM status must reach StartDevice");
        assert!(!m.ready);
        assert_eq!(m.disp_object_handle, 0);
        assert!(m
            .channels
            .iter()
            .all(|c| !c.present && c.pushbuf.is_none() && c.object_handle == 0));
        // disp alloc, pb control, rejected channel alloc, unwind free of the disp object.
        assert_eq!(mock.calls.len(), 4, "calls: {:?}", mock.calls);
        match &mock.calls[3] {
            MockCall::Free {
                client,
                parent,
                object,
            } => {
                assert_eq!(*client, 0x100);
                assert_eq!(*parent, 0x200, "disp object is freed under the device");
                assert_eq!(*object, 0x6d00_0001);
            }
            other => panic!("expected unwind free, got {other:?}"),
        }
        unsafe { bar.unmap() };
    }

    /// When the SECOND channel is rejected, the unwind frees the completed core channel
    /// under the NvDisplay handle FIRST, then the NvDisplay object under the device
    /// (children before parent).
    #[test]
    fn allocate_live_unwinds_children_before_parent_on_window_rejection() {
        let mut m = unready_manager();
        let mut mock = MockDispRm::new();
        mock.fail_class = Some((0xca7e, NvStatus(0x36)));
        let mut bar = mock_bar0();
        let st = unsafe {
            m.allocate_live(
                &mut mock,
                &mut bar,
                core::ptr::null_mut(),
                ArchFamily::Blackwell2,
            )
        };
        assert_eq!(st, NvStatus(0x36));
        assert!(!m.ready);
        assert_eq!(m.disp_object_handle, 0);
        assert!(m.channels.iter().all(|c| !c.present && c.pushbuf.is_none()));
        // disp alloc, ctl core, alloc core, ctl window, alloc window (rejected),
        // free core under disp, free disp under device.
        assert_eq!(mock.calls.len(), 7, "calls: {:?}", mock.calls);
        match &mock.calls[5] {
            MockCall::Free { parent, object, .. } => {
                assert_eq!(
                    *parent, 0x6d00_0001,
                    "core channel freed under the disp object"
                );
                assert_eq!(*object, 0x6d00_0002);
            }
            other => panic!("expected core channel free, got {other:?}"),
        }
        match &mock.calls[6] {
            MockCall::Free { parent, object, .. } => {
                assert_eq!(*parent, 0x200, "disp object freed under the device last");
                assert_eq!(*object, 0x6d00_0001);
            }
            other => panic!("expected disp object free, got {other:?}"),
        }
        unsafe { bar.unmap() };
    }

    /// `release_live` mirrors the alloc hierarchy: channels freed under the NvDisplay
    /// handle, then the NvDisplay object under the device.
    #[test]
    fn release_live_frees_channels_under_disp_object_then_disp_object_under_device() {
        let mut m = unready_manager();
        let mut mock = MockDispRm::new();
        let mut bar = mock_bar0();
        let st = unsafe {
            m.allocate_live(
                &mut mock,
                &mut bar,
                core::ptr::null_mut(),
                ArchFamily::Blackwell2,
            )
        };
        assert_eq!(st, NvStatus::OK);
        mock.calls.clear();
        unsafe { m.release_live(&mut mock, &mut bar) };
        assert!(!m.ready);
        assert_eq!(m.disp_object_handle, 0);
        assert!(m.channels.iter().all(|c| !c.present && c.pushbuf.is_none()));
        assert_eq!(mock.calls.len(), 3, "calls: {:?}", mock.calls);
        match &mock.calls[0] {
            MockCall::Free { parent, object, .. } => {
                assert_eq!(*parent, 0x6d00_0001);
                assert_eq!(*object, 0x6d00_0002, "core channel");
            }
            other => panic!("expected core free, got {other:?}"),
        }
        match &mock.calls[1] {
            MockCall::Free { parent, object, .. } => {
                assert_eq!(*parent, 0x6d00_0001);
                assert_eq!(*object, 0x6d00_0003, "window channel");
            }
            other => panic!("expected window free, got {other:?}"),
        }
        match &mock.calls[2] {
            MockCall::Free { parent, object, .. } => {
                assert_eq!(*parent, 0x200, "disp object under the device");
                assert_eq!(*object, 0x6d00_0001);
            }
            other => panic!("expected disp object free, got {other:?}"),
        }
        unsafe { bar.unmap() };
    }
}
