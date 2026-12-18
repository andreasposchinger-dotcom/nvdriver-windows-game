//! Live display channels (NvDisplay core `0xca7d` / window `0xca7e` on Blackwell2 GB203) and
//! their DMA pushbuffer machinery for `nvdriver_wddm.sys`.
//!
//! Allocation happens once at `PASSIVE_LEVEL` in `DxgkDdiStartDevice` through the live
//! GSP-RM session, mirroring Linux `kernel/gsp_route.rs` (`set_disp_channel_pushbuf`,
//! `0x2080_0a58` + `GSP_RM_ALLOC` for `is_disp_channel_class`):
//! 1. `DmaAllocation::alloc_coherent` pushbuffer ring in NonPagedPool (16 pre-allocated
//!    4 KiB slots; the DIRQL flip path never allocates),
//! 2. `NV2080_CTRL_CMD_INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER` (`0x2080_0a58`, 56 B) with the
//!    physical pushbuffer description (`kdispSetPushBufferParamsToPhysical`),
//! 3. `GSP_RM_ALLOC` of the channel class with `NvDispDmaChannelAllocParams` (40 B).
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
    nvdisp_user_area, nvdisp_v0300_channel_num, DispChannelClass, DispUserArea, NV_ERR_GENERIC,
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
    pub channels: [DispChannel; DISP_CHANNEL_COUNT],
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
            channels: [DispChannel::empty(), DispChannel::empty()],
        };
        unsafe { m.lock.init() };
        for (idx, class) in [0xca7d_u32, 0xca7e].into_iter().enumerate() {
            let kind = DispChannelClass::from_rm_class(class).expect("known class");
            let num = idx as u32;
            let ch = &mut m.channels[idx];
            ch.present = true;
            ch.class = class;
            ch.channel_num = num;
            ch.object_handle = 0x6d00_0001 + idx as u32;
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

    /// PASSIVE_LEVEL with `gsp_lock` held: allocates the core (`0xca7d`) and window
    /// (`0xca7e`) display channels through the live GSP-RM session.
    ///
    /// # Safety
    /// Caller must hold `gsp_lock` at PASSIVE_LEVEL with `gsp.ready == true`.
    #[inline(never)]
    pub unsafe fn allocate_live(
        &mut self,
        gsp: &mut GspRuntimeSession,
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
        let client = gsp.static_info.internal_client;
        let subdev = gsp.static_info.internal_subdevice;
        if client == 0 || subdev == 0 {
            return NvStatus::NOT_SUPPORTED;
        }
        self.profile = profile;
        let specs = [
            (profile.core_channel_class, DISP_CH_CORE),
            (profile.window_channel_class, DISP_CH_WINDOW),
        ];
        for (class, idx) in specs {
            let Some(kind) = DispChannelClass::from_rm_class(class).ok() else {
                return NvStatus::NOT_SUPPORTED;
            };
            if !kind.is_dma() {
                return NvStatus::NOT_SUPPORTED;
            }
            let ch_num =
                match nvdisp_v0300_channel_num(kind, 0, profile.head_mask(), profile.window_mask())
                {
                    Ok(v) => v,
                    Err(e) => return e,
                };
            // 1. NonPaged coherent pushbuffer ring (16 x 4 KiB slots, pre-allocated).
            let Some(pb) = (unsafe {
                DmaAllocation::alloc_coherent(DISP_PUSHBUFFER_BYTES, DEFAULT_DMA_MAX_PHYS)
            }) else {
                return NvStatus::INSUFFICIENT_RESOURCES;
            };
            let phys = pb.phys_addr();
            // 2. Register the physical pushbuffer with GSP-RM (0x2080_0a58).
            let mut pb_params = [0u8; DISP_PB_PARAMS_BYTES];
            encode_pushbuf_params(
                &mut pb_params,
                class,
                ch_num,
                phys,
                DISP_PUSHBUFFER_BYTES as u64,
                subdev,
            );
            let res = gsp.forward_rm_control_live(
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
                return res.err().unwrap_or(NV_ERR_GENERIC);
            }
            // 3. GSP_RM_ALLOC of the channel class.
            let handle = self.alloc_handle();
            let mut alloc_params = [0u8; DISP_DMA_ALLOC_PARAMS_BYTES];
            encode_dma_alloc_params(&mut alloc_params, ch_num, 0);
            let res = gsp.forward_rm_alloc_live(
                bar0,
                client,
                subdev,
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
                return res.err().unwrap_or(NV_ERR_GENERIC);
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

    /// PASSIVE_LEVEL with `gsp_lock` held: frees RM channel objects and pushbuffers.
    ///
    /// # Safety
    /// Caller must hold `gsp_lock` at PASSIVE_LEVEL; `gsp.ready` must still be true.
    #[inline(never)]
    pub unsafe fn release_live(&mut self, gsp: &mut GspRuntimeSession, bar0: &mut MappedBar0) {
        if !self.ready {
            return;
        }
        let client = gsp.static_info.internal_client;
        let subdev = gsp.static_info.internal_subdevice;
        for ch in self.channels.iter_mut() {
            if ch.present && ch.object_handle != 0 && client != 0 && subdev != 0 {
                let _ = gsp.forward_rm_free_live(bar0, client, subdev, ch.object_handle);
                ch.object_handle = 0;
            }
            if let Some(mut pb) = ch.pushbuf.take() {
                pb.free();
            }
            ch.present = false;
            ch.put = 0;
        }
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

    // Host-test mocks for the AtDpc-level spinlock entry points (tests/miniport/host.rs only
    // provides the RaiseToDpc pair; these are linked only into the offline test binary).
    #[unsafe(no_mangle)]
    unsafe extern "system" fn KeInitializeSpinLock(_: *mut crate::nt::KSpinLock) {}
    #[unsafe(no_mangle)]
    unsafe extern "system" fn KeAcquireSpinLockAtDpcLevel(lock: *mut crate::nt::KSpinLock) {
        use core::sync::atomic::{AtomicUsize, Ordering};
        while unsafe { AtomicUsize::from_ptr(lock) }.swap(1, Ordering::Acquire) != 0 {
            std::thread::yield_now();
        }
    }
    #[unsafe(no_mangle)]
    unsafe extern "system" fn KeReleaseSpinLockFromDpcLevel(lock: *mut crate::nt::KSpinLock) {
        use core::sync::atomic::{AtomicUsize, Ordering};
        unsafe { AtomicUsize::from_ptr(lock) }.store(0, Ordering::Release);
    }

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
}
