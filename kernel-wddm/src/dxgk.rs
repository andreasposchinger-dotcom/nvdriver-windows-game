//! WDDM display miniport DDI (`displib!DxgkInitialize` + `DRIVER_INITIALIZATION_DATA` + `DxgkDdi*`).
//!
//! Registration uses WDDM 2.6. The allocation includes later slots so its layout
//! can be checked against the full WDK 10.0.28000.0 table as well.

#[path = "dxgk/allocation.rs"]
mod allocation;
#[path = "dxgk/page_table.rs"]
mod page_table;
#[path = "dxgk/paging_sync.rs"]
mod paging_sync;

#[path = "cpu_sample.rs"]
mod cpu_sample;

use crate::admin::{
    clear_active_adapter_ctx, destroy_admin_device, ensure_admin_device_created,
    hook_major_functions, set_active_adapter_ctx,
};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[path = "boot_registry.rs"]
pub mod boot_registry;
#[path = "driver_settings.rs"]
mod driver_settings;
#[path = "rm_pool.rs"]
pub(crate) mod rm_pool;

/// Crate-visible view of the clock/perf SET gate (`EnableClockPerfControl`,
/// default OFF) for the GSP live-forward paths outside this module
/// (`gsp_session::dispatch_escape`, `admin`). Read-only queries ignore it.
pub(crate) fn clock_perf_set_enabled() -> bool {
    driver_settings::clock_perf_set_enabled()
}

/// Crate-visible view of the live power telemetry query gate
/// (`EnableLivePowerTelemetry`, default OFF). Only the PMGR power monitor/policy
/// queries consult it; clock/pstate/temp queries ignore it.
pub(crate) fn live_power_telemetry_enabled() -> bool {
    driver_settings::live_power_telemetry_enabled()
}

static LIVE_ADAPTER_COUNT: AtomicU32 = AtomicU32::new(0);

pub(crate) struct GspLockGuard<'a> {
    lock: &'a AtomicU32,
}
impl<'a> GspLockGuard<'a> {
    fn try_acquire(lock: &'a AtomicU32) -> Option<Self> {
        lock.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self { lock })
    }

    #[inline(never)]
    pub(crate) fn acquire(lock: &'a AtomicU32) -> Self {
        while lock
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // IRQL-safe spin (called at both PASSIVE_LEVEL and DISPATCH_LEVEL):
            // never call KeDelayExecutionThread while state_lock may be held at DISPATCH_LEVEL.
            unsafe { crate::nt::KeStallExecutionProcessor(5) };
            core::hint::spin_loop();
        }
        Self { lock }
    }
}
impl Drop for GspLockGuard<'_> {
    fn drop(&mut self) {
        self.lock.store(0, Ordering::Release);
    }
}
use crate::disp_channel::DispChannelManager;
use crate::gsp_session::GspRuntimeSession;
use crate::hw_exec::HwExecManager;
use crate::klog;
use crate::nt::{
    CmResourceList, DbgPrintEx, DeviceObject, DriverObject, ExAllocatePool2, ExFreePoolWithTag,
    FileObject, Handle, IoBuildDeviceIoControlRequest, IoGetDeviceObjectPointer, IoStatusBlock,
    IofCallDriver, KEvent, KeInitializeEvent, KeQueryUnbiasedInterruptTime, KeSetEvent,
    KeWaitForSingleObject, MmGetPhysicalAddress, NtStatusRaw, ObReferenceObjectByHandle,
    ObfDereferenceObject, PsCreateSystemThread, PsTerminateSystemThread, Pvoid,
    RtlInitUnicodeString, UnicodeString, ZwClose, DPFLTR_ERROR_LEVEL, DPFLTR_IHVVIDEO_ID,
    NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED,
};
use crate::pci::{resources::DeviceResources, MappedBar0};
use crate::sync::SpinLock;
use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use core::sync::atomic::AtomicBool;
use nv_win_abi::wddm::{
    is_supported_dxgk_interface_version, DxgkAllocationList, DxgkArgPresent, QueryAdapterInfoType,
    DRIVER_INITIALIZATION_DATA_SIZE_WDDM3_2, DXGKDDI_INTERFACE_VERSION_WDDM2_0,
    DXGK_PRESENT_ALLOCATION_LIST_ELEMENTS, DXGK_PRESENT_DESTINATION_INDEX, DXGK_PRESENT_FLAG_BLT,
    DXGK_PRESENT_FLAG_BLT_STEREO_USE_RIGHT, DXGK_PRESENT_FLAG_COLOR_FILL,
    DXGK_PRESENT_FLAG_DST_COLOR_KEY, DXGK_PRESENT_FLAG_FLIP, DXGK_PRESENT_FLAG_FLIP_STEREO,
    DXGK_PRESENT_FLAG_FLIP_STEREO_PREFER_RIGHT, DXGK_PRESENT_FLAG_FLIP_STEREO_TEMPORARY_MONO,
    DXGK_PRESENT_FLAG_FLIP_WITH_MULTIPLANE_OVERLAY, DXGK_PRESENT_FLAG_LINEAR_TO_SRGB,
    DXGK_PRESENT_FLAG_REDIRECTED_FLIP, DXGK_PRESENT_FLAG_ROTATE, DXGK_PRESENT_FLAG_SRC_COLOR_KEY,
    DXGK_PRESENT_SOURCE_INDEX, IOCTL_DXGK_INITIALIZE_V1, IOCTL_DXGK_INITIALIZE_V2,
    UMDRIVERPRIVATE_COMPACT_SIZE, UMDRIVERPRIVATE_SIZE_582, UMDRIVERPRIVATE_SIZE_621,
};
use nv_win_abi::NtStatus;
use nv_win_core::gpu::chip_arch::ArchFamily;
use nv_win_core::gpu::display::{DisplayEngine, DisplayMode};
use nv_win_core::gpu::GpuAdapter;
use nv_win_core::gpu::MmioAccess;
use nv_win_core::mmu::process::{Reservation, ReservationPolicy};
use nv_win_core::mmu::{update::Entry as DxgkPte, Aperture};
use nv_win_core::paging;
use nv_win_core::rmapi::{
    dispatch_escape, fill_driver_caps_for_model, fill_gpu_mmu_caps, fill_node_metadata,
    fill_page_table_level_desc, fill_query_segment4_header, fill_segment_descriptor4, RmServer,
};
use nv_win_core::scheduler::{self, Observation, Preemption};
use nv_win_core::segments;
use nv_win_core::wddm_state::publication::{Access, Publication};
use nv_win_core::wddm_state::{gp_lane, reserve_gp_sequence, GpContext, GP_CHANNELS, GP_LANES};
use nv_win_core::wddm_state::{preempt_ready, scheduler_node, WddmAllocationDesc, WddmState};

/// Kernel `dxgkrnl!DxgkInitialize` entry function returned by `\Device\DxgKrnl`
/// internal IOCTL `0x00230047` (or fallback `0x0023003F`).
type DxgkInitializeFn = unsafe extern "system" fn(
    *mut DriverObject,
    *const UnicodeString,
    *mut DriverInitializationData,
) -> NtStatusRaw;

/// WDK `DXGK_DEVICE_INFO` (`0x50` B) returned by `DxgkCbGetDeviceInformation` (`DXGKRNL_INTERFACE+0x18`).
#[repr(C)]
pub struct DxgkDeviceInfo {
    pub miniport_device_context: Pvoid,
    pub physical_device_object: *mut DeviceObject,
    pub device_registry_path: UnicodeString,
    pub translated_resource_list: *const CmResourceList,
    pub system_memory_size: u64,
    pub highest_physical_address: u64,
    pub agp_aperture_base: u64,
    pub agp_aperture_size: usize,
    pub docking_state: u32,
    pub _pad: u32,
}

/// Exact x64 WDK `DXGKARGCB_NOTIFY_INTERRUPT_DATA` (`d3dkmddi.h:1009`) for `DxgkCbNotifyInterrupt`.
/// Union arm starts at `+0x08` (8-byte aligned): `DmaCompleted` puts `SubmissionFenceId` at `+0x08`,
/// `NodeOrdinal` at `+0x0c`, and `EngineOrdinal` at `+0x10`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkArgCbNotifyInterruptData {
    /// `DXGK_INTERRUPT_TYPE`: 1 = `DMA_COMPLETED`, 11 = `MONITORED_FENCE_SIGNALED`.
    pub interrupt_type: u32,
    pub _pad0: u32,
    pub submission_fence_id: u32,
    pub node_ordinal: u32,
    pub engine_ordinal: u32,
    pub _pad1: u32,
    // The largest union arm occupies 64 bytes. VidSch can copy the
    // entire notification, including Flags at +0x48 and the final padding.
    pub payload_tail: [u64; 6],
    pub flags: u32,
    pub _pad2: u32,
}

const _: () = {
    assert!(size_of::<DxgkArgCbNotifyInterruptData>() == 0x50);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, _pad1) == 0x14);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, flags) == 0x48);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, interrupt_type) == 0x00);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, submission_fence_id) == 0x08);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, node_ordinal) == 0x0c);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, engine_ordinal) == 0x10);
};

impl DxgkArgCbNotifyInterruptData {
    /// Builds the `DXGK_INTERRUPT_CRTC_VSYNC` notification (phase F). The WDK
    /// documents this interrupt type as the flip-completion signal ("the pending
    /// flip address was latched into the DAC and scanned out"); its `CrtcVsync`
    /// union arm — the union starts at +0x08 — carries `VidPnTargetId` at +0x08
    /// (the `submission_fence_id` slot of the `DmaCompleted` arm) and the
    /// displaying buffer's `PhysicalAddress` at +0x10 (the `engine_ordinal` /
    /// `_pad1` pair) [A: learn.microsoft.com
    /// `ns-d3dkmddi-_dxgkargcb_notify_interrupt_data`; km header not on host].
    /// `address` is the port's tracked scanout address (a GPU VA where the WDK
    /// arm expects a physical address) — flagged for the first live run.
    fn crtc_vsync(vid_pn_target_id: u32, address: u64) -> Self {
        Self {
            interrupt_type: DXGK_INTERRUPT_CRTC_VSYNC,
            _pad0: 0,
            submission_fence_id: vid_pn_target_id,
            node_ordinal: 0,
            engine_ordinal: address as u32,
            _pad1: (address >> 32) as u32,
            payload_tail: [0; 6],
            flags: 0,
            _pad2: 0,
        }
    }
}

/// Exact x64 WDDM `DXGKRNL_INTERFACE` (`dispmprt.h`) passed as arg 3 to `DxgkDdiStartDevice`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkInterface {
    pub size: u32,
    pub version: u32,
    pub device_handle: Handle,
    /// `+0x10`: `DxgkCbEvalAcpiMethod`
    pub dxgk_cb_eval_acpi_method: Pvoid,
    /// `+0x18`: `DxgkCbGetDeviceInformation`
    pub dxgk_cb_get_device_information:
        Option<unsafe extern "system" fn(Handle, *mut DxgkDeviceInfo) -> NtStatusRaw>,
    /// `+0x20`: `DxgkCbIndicateChildStatus`
    pub dxgk_cb_indicate_child_status: Pvoid,
    /// `+0x28`: `DxgkCbMapMemory`
    pub dxgk_cb_map_memory: Pvoid,
    /// `+0x30`: `DxgkCbQueueDpc`
    pub dxgk_cb_queue_dpc: Option<unsafe extern "system" fn(Handle) -> u8>,
    /// `+0x38`: `DxgkCbQueryServices`
    pub dxgk_cb_query_services: Pvoid,
    /// `+0x40`: `DxgkCbReadDeviceSpace`
    pub dxgk_cb_read_device_space: Pvoid,
    /// `+0x48`: `DxgkCbSynchronizeExecution`
    pub dxgk_cb_synchronize_execution: Option<
        unsafe extern "system" fn(
            Handle,
            unsafe extern "system" fn(Pvoid) -> u8,
            Pvoid,
            u32,
            *mut u8,
        ) -> NtStatusRaw,
    >,
    /// `+0x50`: `DxgkCbUnmapMemory`
    pub dxgk_cb_unmap_memory: Pvoid,
    /// `+0x58`: `DxgkCbWriteDeviceSpace`
    pub dxgk_cb_write_device_space: Pvoid,
    /// `+0x60`: `DxgkCbIsDevicePresent`
    pub dxgk_cb_is_device_present: Pvoid,
    /// `+0x68..+0x78`: `GetHandleData`, `GetHandleParent`, `EnumHandleChildren`
    pub _reserved_68_80: [Pvoid; 3],
    /// `+0x80`: `DxgkCbNotifyInterrupt`
    pub dxgk_cb_notify_interrupt:
        Option<unsafe extern "system" fn(Handle, *mut DxgkArgCbNotifyInterruptData)>,
    /// `+0x88`: `DxgkCbNotifyDpc`
    pub dxgk_cb_notify_dpc: Option<unsafe extern "system" fn(Handle)>,
    /// `+0x90`: `DxgkCbQueryVidPnInterface`
    pub dxgk_cb_query_vid_pn_interface: Pvoid,
    /// `+0x98`: `DxgkCbQueryMonitorInterface`
    pub dxgk_cb_query_monitor_interface: Pvoid,
}

const _: () = {
    assert!(offset_of!(DxgkInterface, device_handle) == 0x08);
    assert!(offset_of!(DxgkInterface, dxgk_cb_get_device_information) == 0x18);
    assert!(offset_of!(DxgkInterface, dxgk_cb_queue_dpc) == 0x30);
    assert!(offset_of!(DxgkInterface, dxgk_cb_synchronize_execution) == 0x48);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_interrupt) == 0x80);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_dpc) == 0x88);
    assert!(offset_of!(DxgkInterface, dxgk_cb_query_vid_pn_interface) == 0x90);
};

type ReserveRange = unsafe extern "system" fn(Handle, *mut Reservation) -> NtStatusRaw;

// 1400a998e. The original prefix remains valid on a shorter interface.
// Read only this trailing function pointer, after version and size checks.
#[repr(C)]
struct DxgkInterfaceV2 {
    prefix: DxgkInterface,
    intervening: [Pvoid; 15],
    reserve: Option<ReserveRange>,
}
const _: () = {
    assert!(size_of::<DxgkInterface>() == 0xa0);
    assert!(offset_of!(DxgkInterfaceV2, reserve) == 0x118);
    assert!(size_of::<DxgkInterfaceV2>() == 0x120);
};

impl DxgkInterface {
    unsafe fn reserve_callback(interface: *const Self) -> Option<ReserveRange> {
        let prefix = unsafe { &*interface };
        if prefix.version < DXGKDDI_INTERFACE_VERSION_WDDM2_0
            || (prefix.size as usize) < size_of::<DxgkInterfaceV2>()
        {
            return None;
        }
        unsafe { (*interface.cast::<DxgkInterfaceV2>()).reserve }
    }

    pub const fn empty() -> Self {
        Self {
            size: 0,
            version: 0,
            device_handle: core::ptr::null_mut(),
            dxgk_cb_eval_acpi_method: core::ptr::null_mut(),
            dxgk_cb_get_device_information: None,
            dxgk_cb_indicate_child_status: core::ptr::null_mut(),
            dxgk_cb_map_memory: core::ptr::null_mut(),
            dxgk_cb_queue_dpc: None,
            dxgk_cb_query_services: core::ptr::null_mut(),
            dxgk_cb_read_device_space: core::ptr::null_mut(),
            dxgk_cb_synchronize_execution: None,
            dxgk_cb_unmap_memory: core::ptr::null_mut(),
            dxgk_cb_write_device_space: core::ptr::null_mut(),
            dxgk_cb_is_device_present: core::ptr::null_mut(),
            _reserved_68_80: [core::ptr::null_mut(); 3],
            dxgk_cb_notify_interrupt: None,
            dxgk_cb_notify_dpc: None,
            dxgk_cb_query_vid_pn_interface: core::ptr::null_mut(),
            dxgk_cb_query_monitor_interface: core::ptr::null_mut(),
        }
    }
}

/// Adapter dispatch FIFO. A preemption uses only its tag, ticket and
/// four argument words. Submissions own decoded spans until dispatch.
#[repr(C)]
// Copy/Clone intentionally not derived: the P0.1 `enqueued_at` handoff field
// is an AtomicU64 (consumed through a shared slot reference at dispatch).
pub struct PendingD3dSub {
    preempt_ticket: u64,
    preempt_flags: u32,
    ticket: u32,
    pub sequence: u32,
    pub lane: u8,
    pub indexed: bool,
    pub ch: u32,
    pub node_ord: u32,
    pub eng_ord: u32,
    pub fence_id: u32,
    pub gp_va: u64,
    pub gp_count: u32,
    pub sub_n: u8,
    pub pre_n: u16,
    kind: u8,
    legacy: bool,
    pub sub_counts: [u32; GP_CHANNELS],
    pub sub_offsets: [u32; GP_CHANNELS],
    pub pre_gp: [u64; paging::DESCRIPTORS],
    /// P0.1 enqueue→dispatch handoff: enqueue time in 100 ns ticks when the
    /// perf sample gate fired at submit enqueue (0 = not sampled). Stamped
    /// before the tail publish; consumed by the poller at dispatch.
    enqueued_at: AtomicU64,
}

/// Depth of the pre-allocated present flip queue. Direct-flip presents are
/// enqueued at PASSIVE_LEVEL in `DxgkDdiPresent` and completed from the vblank
/// DPC; the queue lives inline in `WddmAdapterContext` (NonPagedPool) so
/// neither side ever allocates. Depth 3 covers the advertised
/// `MaxQueuedFlipOnVSync = 1` plus in-flight independent flips.
const PRESENT_FLIP_QUEUE_DEPTH: usize = 3;

/// One tracked direct-flip present. A zeroed slot is free (`pending == false`).
#[derive(Clone, Copy)]
struct PresentFlipRecord {
    seq: u64,
    head: u32,
    address: u64,
    segment: u32,
    pending: bool,
    /// P0.1 present→flip-complete handoff: enqueue time in 100 ns ticks
    /// when the perf sample gate fired at push (0 = not sampled).
    enqueued_at: u64,
}

/// Pre-allocated flip-completion queue mapping direct-flip presents to the
/// vblank that scans them out. Every method requires `ctx.state_lock` held
/// (PASSIVE: `lock_raise_to_dpc`; DPC: `lock_at_dpc`) — the same lock the DPC
/// already takes for `record_dpc_completed`, so no new lock ordering is
/// introduced. Zero-valid.
#[repr(C)]
struct PresentFlipQueue {
    records: [PresentFlipRecord; PRESENT_FLIP_QUEUE_DEPTH],
    next_seq: u64,
    completed: u64,
}

impl PresentFlipQueue {
    const fn new() -> Self {
        Self {
            records: [PresentFlipRecord {
                seq: 0,
                head: 0,
                address: 0,
                segment: 0,
                pending: false,
                enqueued_at: 0,
            }; PRESENT_FLIP_QUEUE_DEPTH],
            next_seq: 0,
            completed: 0,
        }
    }

    /// Enqueues a flip; returns its sequence number, or `None` when every slot
    /// is still pending (vblank completions are not arriving).
    fn push(&mut self, head: u32, address: u64, segment: u32) -> Option<u64> {
        let slot = self.records.iter_mut().find(|r| !r.pending)?;
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        // P0.1: stamp the enqueue time when the perf sample gate fires.
        let enqueued_at = if klog::perf::sample_gate() {
            klog::perf::now_ticks()
        } else {
            0
        };
        *slot = PresentFlipRecord {
            seq,
            head,
            address,
            segment,
            pending: true,
            enqueued_at,
        };
        Some(seq)
    }

    /// Frees the record `seq` when it is still pending (flip programming failed
    /// after the enqueue). A record a vblank already completed is left alone.
    fn rollback(&mut self, seq: u64) {
        if let Some(r) = self.records.iter_mut().find(|r| r.pending && r.seq == seq) {
            r.pending = false;
        }
    }

    /// Completes the oldest pending flip for `head` (lowest sequence number) —
    /// the vblank that just fired scanned that flip out.
    fn complete_oldest(&mut self, head: u32) -> Option<PresentFlipRecord> {
        let idx = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| r.pending && r.head == head)
            .min_by_key(|(_, r)| r.seq)
            .map(|(i, _)| i)?;
        let rec = self.records[idx];
        self.records[idx].pending = false;
        self.completed = self.completed.wrapping_add(1);
        Some(rec)
    }
}

/// Per-adapter kernel context allocated in NonPagedPool during `DxgkDdiAddDevice`.
#[repr(C)]
pub struct WddmAdapterContext {
    pub physical_device_object: *mut DeviceObject,
    pub dxgk_interface: DxgkInterface,
    reserve_range: Option<ReserveRange>,
    handles: allocation::Callbacks,
    allocations: allocation::Store,
    reservation_extra: u64,
    access: Access,
    // 1418A3C47. Adapter lifetime, independent of each StartDevice call.
    marked_objects: AtomicU32,
    dispatch_mutex: crate::sync::DispatchMutex,
    pub state_lock: SpinLock,
    pub bar0_map: MappedBar0,
    resources: DeviceResources,
    pci_bus: Option<crate::pci::bus::Bus>,
    pci_snapshot: crate::pci::bus::Snapshot,
    pub adapter_luid: u64,
    emulator: bool,
    platform: crate::dma::policy::Platform,
    model: driver_settings::DeviceModel,
    vpr_setting: u8,
    preemption_settings: nv_win_core::settings::PreemptionSettings,
    preemption_caps: scheduler::capabilities::Capabilities,
    pub bar1_pa: u64,
    pub bar1_size: u64,
    // Reserved under state_lock across physical and virtual submission.
    gp_sequences: [u32; GP_LANES],
    // Nonpaged. Its all-zero representation denotes no outstanding builds.
    paging_batches: paging::Batches<256>,
    paging_events: paging_sync::Events,
    // 14194aae0. The cleared pool initializes counters and stops to zero.
    paging_mutex: crate::sync::DispatchMutex,
    paging_counts: paging::manager::Counts,
    paging_stops: paging::manager::Stops,
    tracking: [scheduler::Tracking; GP_LANES],
    pub d3d_q: [PendingD3dSub; scheduler::DISPATCH_SLOTS],
    pub d3d_q_head: AtomicU32,
    pub d3d_q_tail: AtomicU32,
    /// Bug 2472 (R2): set when a reset attempt bailed before it could run
    /// the FIFO reconcile because the dispatch-mutex acquisition failed
    /// (no consumer exclusion, so the walk is unsafe there). The next pass
    /// that holds the exclusion — the deferred worker or the next reset
    /// attempt — runs the reconcile and clears the flag, so the reconcile
    /// cannot be skipped. Zero-initialized: no reconcile pending.
    d3d_q_reconcile_pending: AtomicU32,
    pub gsp_session: *mut GspRuntimeSession,
    pub hw_exec: *mut HwExecManager,
    pub disp_channel: *mut DispChannelManager,
    /// Vblank-fired head bitmask handed off from the ISR (DIRQL) to the DPC
    /// (zero-alloc: atomic fetch_or in the ISR, swap in the DPC).
    pub display_vblank_pending: AtomicU32,
    /// Direct-flip present completion queue (phase F); guarded by `state_lock`.
    present_flips: PresentFlipQueue,
    pub poller_thread: Pvoid,
    pub poller_stop: AtomicU32,
    /// P1a poller-wakeup event (roadmap `GAMING_PERF_ROADMAP_MISTRAL_VIBE.md` §P1):
    /// auto-reset (`SynchronizationEvent`) KEVENT initialized in `AddDevice` and
    /// signaled with `KeSetEvent(..., Wait = FALSE)` at every submit/preempt
    /// enqueue so `hw_completion_poller` wakes via `KeWaitForSingleObject`
    /// instead of purely delay-sleeping (Windows timer-tick jitter up to
    /// 15.6 ms [A]). Auto-reset is sufficient for the single poller waiter:
    /// the poller fully re-scans every channel and the shared FIFO on each
    /// wake, so signals that arrive while it is awake collapse into one
    /// pending wakeup and no enqueue can be missed; `KeResetEvent` is
    /// therefore intentionally not imported. `KeSetEvent` with `Wait = FALSE`
    /// is legal at or below `DISPATCH_LEVEL` (WDK), which covers the submit
    /// DDIs even while they hold `state_lock` (raised to `DISPATCH_LEVEL`).
    pub poller_event: KEvent,
    pub gsp_lock: AtomicU32,
    // Owned by this adapter. gp_lane uses 8 * NodeOrdinal + EngineOrdinal.
    lanes: [SchedulerLane; GP_LANES],
    dpc: scheduler::dpc::Delivery,
    pub adapter: GpuAdapter,
    pub rm_server: RmServer,
    device_group: rm_pool::DeviceGroup,
    pub wddm_state: WddmState,
    pub display: DisplayEngine,
    /// Recommended VidPn topology/mode model built from the real board state
    /// (phase C; rebuilt by `DxgkDdiRecommendVidPnTopology`).
    pub vidpn: nv_win_core::gpu::display::vidpn::VidPnModel,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hDevice` from `DxgkDdiCreateDevice`.
#[repr(C)]
struct WddmDeviceWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
    opens: allocation::Device,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hContext` from `DxgkDdiCreateContext`.
#[repr(C)]
struct WddmContextWrapper {
    device: usize,
    factory: nv_win_core::wddm_state::context::Factory,
    policy: nv_win_core::wddm_state::context::Policy,
    adapter: *mut WddmAdapterContext,
    handle: u32,
    node_ordinal: u32,
    physical_adapter: u32,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hKmdProcess` from `DxgkDdiCreateProcess`.
#[repr(C)]
struct WddmProcessWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hAllocation` from `DxgkDdiCreateAllocation`.
/// (Merge: restored from the display M1 side — `DxgkDdiSetVidPnSourceAddress`
/// reads format/pitch/dimensions from it; game/main's allocation model uses
/// `WddmAllocationDesc` in nv-win-core instead.)
#[repr(C)]
struct WddmAllocationWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
    width: u32,
    size: u64,
    height: u32,
    format: u32,
    pitch: u32,
    _pad: u32,
    // DXGK_ALLOCATIONUSAGEHINT is allocation-owned. 1418ca311 zeros
    // 0x28 bytes. 1418d5477 publishes its address, never a stack copy.
    usage_hint: [u64; 5],
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hHwQueue` from `DxgkDdiCreateHwQueue`.
#[repr(C)]
struct WddmHwQueueWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
}

/// Subset of WDDM `DXGK_START_INFO` handed to `DxgkDdiStartDevice`.
#[repr(C)]
pub struct DxgkStartInfo {
    pub required_dma_queue_entry: u32,
    pub adapter_guid: [u8; 16],
    pub adapter_luid_low: u32,
    pub adapter_luid_high: i32,
}

/// Exact WDDM `DXGKARG_ESCAPE` layout verified against `nvlddmkm.sys` (`0x140e4d14d..0x140e4d170`).
#[repr(C)]
pub struct DxgkArgEscape {
    pub h_device: Pvoid,
    pub flags: u32,
    pub _pad0: u32,
    pub private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub _pad1: u32,
    pub h_context: Pvoid,
    pub h_kmd_process_handle: Pvoid,
}

/// Exact WDDM `DXGKARG_QUERYADAPTERINFO` layout verified against `nvlddmkm.sys` (`0x141890de8..0x141890f85`).
#[repr(C)]
pub struct DxgkArgQueryAdapterInfo {
    pub r#type: u32,
    pub _pad0: u32,
    pub input_data: Pvoid,
    pub input_data_size: u32,
    pub _pad1: u32,
    pub output_data: Pvoid,
    pub output_data_size: u32,
    pub flags: u32,
    pub h_kmd_process_handle: Pvoid,
}

/// WDDM `DXGKARG_CREATEDEVICE` (`+0x00`: `hDevice` in/out, `+0x08`: `Flags`).
#[repr(C)]
pub struct DxgkArgCreateDevice {
    pub h_device: Pvoid,
    pub flags: u32,
    pub _pad: u32,
    pub pasid: u32,
    pub _pad1: u32,
    pub h_kmd_process: Pvoid,
}
const _: () = {
    assert!(offset_of!(DxgkArgCreateDevice, h_kmd_process) == 0x18);
    assert!(size_of::<DxgkArgCreateDevice>() == 0x20);
};

/// Exact WDK `DXGK_CONTEXTINFO` (`0x20` B, 4-byte aligned, starts at `+0x24` inside `DXGKARG_CREATECONTEXT`).
#[repr(C)]
pub struct DxgkContextInfo {
    pub dma_buffer_size: u32,
    pub dma_buffer_segment_set: u32,
    pub dma_buffer_private_data_size: u32,
    pub allocation_list_size: u32,
    pub patch_location_list_size: u32,
    pub reserved: u32,
    pub caps: u32,
    pub paging_companion_node_id: u32,
}

/// Exact WDK `DXGKARG_CREATECONTEXT` (`+0x00`: `hContext` in/out, `+0x08`: `NodeOrdinal`,
/// `+0x0c`: `EngineAffinity`, `+0x10`: `Flags`, `+0x18`: `pPrivateDriverData`,
/// `+0x20`: `PrivateDriverDataSize`, `+0x24`: `ContextInfo`).
#[repr(C)]
pub struct DxgkArgCreateContext {
    pub h_context: Pvoid,
    pub node_ordinal: u32,
    pub engine_affinity: u32,
    pub flags: u32,
    pub _pad: u32,
    pub private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub context_info: DxgkContextInfo,
    pub _pad_tail: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(DxgkArgCreateContext, private_driver_data) == 0x18);
    assert!(core::mem::offset_of!(DxgkArgCreateContext, private_driver_data_size) == 0x20);
    assert!(core::mem::offset_of!(DxgkArgCreateContext, context_info) == 0x24);
    assert!(size_of::<DxgkContextInfo>() == 0x20);
    assert!(size_of::<DxgkArgCreateContext>() == 0x48);
};

/// Exact x64 WDK `DXGKARG_SUBMITCOMMAND` (`d3dkmddi.h`, `0x60` B).
#[repr(C)]
pub struct DxgkArgSubmitCommand {
    pub h_context: Pvoid,
    pub dma_buffer_segment_id: u32,
    pub _pad0: u32,
    pub dma_buffer_physical_address: u64,
    pub dma_buffer_size: u32,
    pub dma_buffer_submission_start_offset: u32,
    pub dma_buffer_submission_end_offset: u32,
    pub _pad1: u32,
    pub dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub dma_buffer_private_data_start_offset: u32,
    pub dma_buffer_private_data_end_offset: u32,
    pub submission_fence_id: u32,
    pub vid_pn_source_id: u32,
    pub flip_interval: u32,
    pub flags: u32,
    pub engine_ordinal: u32,
    pub dma_buffer_virtual_address: u64,
    pub node_ordinal: u32,
    pub _pad2: u32,
}

const _: () = {
    assert!(offset_of!(DxgkArgSubmitCommand, dma_buffer_physical_address) == 0x10);
    assert!(offset_of!(DxgkArgSubmitCommand, dma_buffer_size) == 0x18);
    assert!(offset_of!(DxgkArgSubmitCommand, submission_fence_id) == 0x3c);
    assert!(offset_of!(DxgkArgSubmitCommand, engine_ordinal) == 0x4c);
    assert!(offset_of!(DxgkArgSubmitCommand, dma_buffer_virtual_address) == 0x50);
    assert!(offset_of!(DxgkArgSubmitCommand, node_ordinal) == 0x58);
};

/// Exact x64 WDK `DXGKARG_SUBMITCOMMANDVIRTUAL` (`d3dkmddi.h:5344`, `0x40` B).
#[repr(C)]
pub struct DxgkArgSubmitCommandVirtual {
    pub h_context: Pvoid,
    pub dma_buffer_virtual_address: u64,
    pub dma_buffer_size: u32,
    pub _pad0: u32,
    pub dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub dma_buffer_umd_private_data_size: u32,
    pub submission_fence_id: u32,
    pub vid_pn_source_id: u32,
    pub flip_interval: u32,
    pub flags: u32,
    pub engine_ordinal: u32,
    pub node_ordinal: u32,
}

const _: () = {
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, dma_buffer_private_data) == 0x18);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, dma_buffer_private_data_size) == 0x20);
    assert!(
        offset_of!(
            DxgkArgSubmitCommandVirtual,
            dma_buffer_umd_private_data_size
        ) == 0x24
    );
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, submission_fence_id) == 0x28);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, flags) == 0x34);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, engine_ordinal) == 0x38);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, node_ordinal) == 0x3c);
    assert!(size_of::<DxgkArgSubmitCommandVirtual>() == 0x40);
};

/// WDDM `DXGKARG_PREEMPTCOMMAND` subset (`+0x00`: `PreemptionFenceId`, `+0x04`: `NodeOrdinal`).
#[repr(C)]
pub struct DxgkArgPreemptCommand {
    pub preemption_fence_id: u32,
    pub node_ordinal: u32,
    pub engine_ordinal: u32,
    pub flags: u32,
}

/// WDDM `DXGK_CHILD_STATUS` subset (`+0x00`: `Type`, `+0x04`: `ChildUid`, `+0x08`: `HotPlug.Connected`).
#[repr(C)]
pub struct DxgkChildStatus {
    pub r#type: u32,
    pub child_uid: u32,
    pub value: u8,
    pub _pad: [u8; 7],
}

/// WDDM `DXGK_DEVICE_DESCRIPTOR` (`+0x00`: `DescriptorOffset`, `+0x04`: `DescriptorLength`, `+0x08`: `DescriptorBuffer`).
#[repr(C)]
pub struct DxgkDeviceDescriptor {
    pub descriptor_offset: u32,
    pub descriptor_length: u32,
    pub descriptor_buffer: Pvoid,
}

/// WDDM `DXGKARG_ISSUPPORTEDVIDPN` (`+0x00`: `hDesiredVidPn`, `+0x08`: `IsVidPnSupported`).
#[repr(C)]
pub struct DxgkArgIsSupportedVidPn {
    pub h_desired_vid_pn: Pvoid,
    pub is_vid_pn_supported: u8,
    pub _pad: [u8; 7],
}

/// WDDM `DXGKARG_SETVIDPNSOURCEADDRESS` (`+0x00`: `VidPnSourceId`, `+0x04`: `PrimarySegment`, `+0x08`: `PrimaryAddress`).
#[repr(C)]
pub struct DxgkArgSetVidPnSourceAddress {
    pub vid_pn_source_id: u32,
    pub primary_segment: u32,
    pub primary_address: u64,
    pub h_allocation: Pvoid,
    pub context_count: u32,
    pub _pad: u32,
}

/// WDDM `DXGKARG_SETVIDPNSOURCEVISIBILITY` (`+0x00`: `VidPnSourceId`, `+0x04`: `Visible`).
#[repr(C)]
pub struct DxgkArgSetVidPnSourceVisibility {
    pub vid_pn_source_id: u32,
    pub visible: u8,
    pub _pad: [u8; 3],
}

/// WDDM `DXGKARG_GETSCANLINE` (`+0x00`: `VidPnTargetId`, `+0x04`: `InVerticalBlank`, `+0x08`: `ScanLine`).
#[repr(C)]
pub struct DxgkArgGetScanLine {
    pub vid_pn_target_id: u32,
    pub in_vertical_blank: u8,
    pub _pad: [u8; 3],
    pub scan_line: u32,
}

/// WDDM `DXGKARG_CONTROLINTERRUPT2` (`+0x00`: `InterruptType`, `+0x04`: `InterruptState`).
/// Passed **by value** (8 bytes in `RDX` on x64) to `DXGKDDI_CONTROLINTERRUPT2`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkArgControlInterrupt2 {
    pub interrupt_type: u32,
    pub interrupt_state: u32,
}

const _: () = assert!(core::mem::size_of::<DxgkArgControlInterrupt2>() == 8);

/// WDDM `DXGKARG_CONTROLINTERRUPT3` (`+0x00`: `InterruptType`, `+0x04`: `InterruptState`, `+0x08`: `VidPnSourceId`).
#[repr(C)]
pub struct DxgkArgControlInterrupt3 {
    pub interrupt_type: u32,
    pub interrupt_state: u32,
    pub vid_pn_source_id: u32,
}

/// WDDM `DXGKARG_SETVIDPNSOURCEADDRESSWITHMULTIPLANEOVERLAY3` header subset.
#[repr(C)]
pub struct DxgkArgSetVidPnSourceAddressMpo3 {
    pub vid_pn_source_id: u32,
    pub input_flags: u32,
    pub output_flags: u32,
    pub plane_count: u32,
}

/// WDDM `DXGKARG_CREATEPROCESS` (`+0x00`: `hDxgkProcess`, `+0x08`: `hKmdProcess` out, `+0x10`: `Flags`).
#[repr(C)]
pub struct DxgkArgCreateProcess {
    pub h_dxgk_process: Pvoid,
    pub h_kmd_process: Pvoid,
    pub flags: u32,
    pub num_pasid: u32,
    pub pasids: *const u32,
    pub vm_worker: Pvoid,
    pub process_name_length: u32,
    pub process_name: *const u16,
}
const _: () = {
    assert!(size_of::<DxgkArgCreateProcess>() == 0x38);
    assert!(offset_of!(DxgkArgCreateProcess, h_kmd_process) == 8);
    assert!(offset_of!(DxgkArgCreateProcess, flags) == 0x10);
    assert!(offset_of!(DxgkArgCreateProcess, num_pasid) == 0x14);
    assert!(offset_of!(DxgkArgCreateProcess, pasids) == 0x18);
    assert!(offset_of!(DxgkArgCreateProcess, vm_worker) == 0x20);
    assert!(offset_of!(DxgkArgCreateProcess, process_name_length) == 0x28);
    assert!(offset_of!(DxgkArgCreateProcess, process_name) == 0x30);
};

/// WDDM `DXGKARG_GETROOTPAGETABLESIZE` (`+0x00`: `NumberOfPte` in/out, `+0x04`: `PhysicalAdapterIndex`).
#[repr(C)]
pub struct DxgkArgGetRootPageTableSize {
    pub number_of_pte: u32,
    pub physical_adapter_index: u32,
}

const _: () = {
    assert!(size_of::<DxgkArgGetRootPageTableSize>() == 8);
    assert!(offset_of!(DxgkArgGetRootPageTableSize, number_of_pte) == 0);
    assert!(offset_of!(DxgkArgGetRootPageTableSize, physical_adapter_index) == 4);
};

/// WDDM `DXGKARG_SETROOTPAGETABLE` (`+0x00`: `hContext`, `+0x08`: `Address` phys/segment, `+0x18`: `NumEntries`).
#[repr(C)]
pub struct DxgkArgSetRootPageTable {
    pub h_context: Pvoid,
    pub segment_id: u32,
    pub _pad0: u32,
    pub segment_offset: u64,
    pub num_entries: u32,
    pub _pad1: u32,
}

/// WDDM 2.6 map input. The two page arrays use different index widths.
#[repr(C)]
pub struct DxgkArgMapCpuHostAperture {
    pub h_allocation: Pvoid,
    pub segment_id: u16,
    pub physical_adapter_index: u16,
    pub _pad: u32,
    pub number_of_pages: u64,
    pub p_cpu_host_aperture_pages: *const u32,
    pub p_memory_segment_pages: *const u64,
}

#[repr(C)]
pub struct DxgkArgUnmapCpuHostAperture {
    pub number_of_pages: u64,
    pub p_cpu_host_aperture_pages: *const u32,
    pub segment_id: u16,
    pub physical_adapter_index: u16,
    pub _pad: u32,
}

const _: () = {
    assert!(size_of::<DxgkArgMapCpuHostAperture>() == 0x28);
    assert!(offset_of!(DxgkArgMapCpuHostAperture, segment_id) == 0x08);
    assert!(offset_of!(DxgkArgMapCpuHostAperture, physical_adapter_index) == 0x0a);
    assert!(offset_of!(DxgkArgMapCpuHostAperture, number_of_pages) == 0x10);
    assert!(offset_of!(DxgkArgMapCpuHostAperture, p_cpu_host_aperture_pages) == 0x18);
    assert!(offset_of!(DxgkArgMapCpuHostAperture, p_memory_segment_pages) == 0x20);
    assert!(size_of::<DxgkArgUnmapCpuHostAperture>() == 0x18);
    assert!(offset_of!(DxgkArgUnmapCpuHostAperture, number_of_pages) == 0x00);
    assert!(offset_of!(DxgkArgUnmapCpuHostAperture, p_cpu_host_aperture_pages) == 0x08);
    assert!(offset_of!(DxgkArgUnmapCpuHostAperture, segment_id) == 0x10);
    assert!(offset_of!(DxgkArgUnmapCpuHostAperture, physical_adapter_index) == 0x12);
};

/// Exact x64 WDK `DXGK_ALLOCATIONINFO` (`0x58` B).
#[repr(C)]
pub struct DxgkAllocationInfo {
    pub p_private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub alignment: u32,
    pub size: usize,
    pub pitch_aligned_size: usize,
    pub hinted_bank: u32,
    pub preferred_segment: u32,
    pub supported_read_segment_set: u32,
    pub supported_write_segment_set: u32,
    pub eviction_segment_set: u32,
    pub physical_adapter_index: u32,
    pub h_allocation: Pvoid,
    pub flags: u32,
    pub _pad0: u32,
    pub p_allocation_usage_hint: Pvoid,
    pub allocation_priority: u32,
    pub flags2: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(DxgkAllocationInfo, size) == 0x10);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, preferred_segment) == 0x24);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, supported_read_segment_set) == 0x28);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, h_allocation) == 0x38);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, flags) == 0x40);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, p_allocation_usage_hint) == 0x48);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, allocation_priority) == 0x50);
    assert!(size_of::<DxgkAllocationInfo>() == 0x58);
};

/// Exact x64 WDK `DXGKARG_CREATEALLOCATION` (`0x28` B).
#[repr(C)]
pub struct DxgkArgCreateAllocation {
    pub private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub num_allocations: u32,
    pub p_allocation_info: *mut DxgkAllocationInfo,
    pub h_resource: Pvoid,
    pub flags: u32,
    pub _pad: u32,
}

/// Exact x64 WDK `DXGKARG_DESTROYALLOCATION` (`0x20` B).
#[repr(C)]
pub struct DxgkArgDestroyAllocation {
    pub num_allocations: u32,
    pub _pad0: u32,
    pub p_allocation_list: *const Pvoid,
    pub h_resource: Pvoid,
    pub flags: u32,
    pub _pad1: u32,
}

/// Exact x64 WDK `DXGK_OPENALLOCATIONINFO` (`0x20` B).
#[repr(C)]
pub struct DxgkOpenAllocationInfo {
    pub h_allocation: u32,
    pub _pad0: u32,
    pub p_private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub _pad1: u32,
    pub h_device_specific_allocation: Pvoid,
}

/// Exact x64 WDK `DXGKARG_OPENALLOCATION` (`0x38` B).
#[repr(C)]
pub struct DxgkArgOpenAllocation {
    pub num_allocations: u32,
    pub _pad0: u32,
    pub p_open_allocation: *mut DxgkOpenAllocationInfo,
    pub p_private_driver_data: Pvoid,
    pub private_driver_size: u32,
    pub flags: u32,
    pub subresource_index: u32,
    pub _pad1: u32,
    pub subresource_offset: usize,
    pub pitch: u32,
    pub _pad2: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(DxgkArgCreateAllocation, p_allocation_info) == 0x10);
    assert!(core::mem::offset_of!(DxgkArgDestroyAllocation, p_allocation_list) == 0x08);
    assert!(core::mem::offset_of!(DxgkOpenAllocationInfo, h_device_specific_allocation) == 0x18);
    assert!(size_of::<DxgkOpenAllocationInfo>() == 0x20);
    assert!(size_of::<DxgkArgOpenAllocation>() == 0x38);
    assert!(core::mem::offset_of!(DxgkArgOpenAllocation, subresource_index) == 0x20);
    assert!(core::mem::offset_of!(DxgkArgOpenAllocation, subresource_offset) == 0x28);
    assert!(core::mem::offset_of!(DxgkArgOpenAllocation, pitch) == 0x30);
};

/// WDDM `DXGKARG_DESCRIBEALLOCATION` subset (`+0x00`: `hAllocation`, `+0x08`: `Width`, `+0x0c`: `Height`, `+0x10`: `Format`).
#[repr(C)]
pub struct DxgkArgDescribeAllocation {
    pub h_allocation: Pvoid,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub multisample_method: [u32; 2],
    pub refresh_rate: [u32; 2],
    pub private_driver_format_attribute: u32,
    pub flags: u32,
    pub rotation: u32,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_UPDATEPAGETABLE` (`0x68` B, starts at `+0x28` of `DXGKARG_BUILDPAGINGBUFFER`).
#[repr(C)]
pub struct DxgkBuildPagingUpdatePageTable {
    pub page_table_level: u32,
    pub _pad0: u32,
    pub h_allocation: Pvoid,
    pub page_table_address_lo: u64, // CpuVirtual / GpuVirtual / GpuPhysical.SegmentId
    pub page_table_address_hi: u64, // GpuPhysical.SegmentOffset
    pub p_page_table_entries: *const DxgkPte,
    pub start_index: u32,
    pub num_page_table_entries: u32,
    pub reserved0: u32,
    pub flags: u32,
    pub driver_protection: u64,
    pub allocation_offset_in_bytes: u64,
    pub h_process: Pvoid,
    pub update_mode: u32,
    pub _pad1: u32,
    pub p_page_table_entries_64kb: *const DxgkPte,
    pub first_pte_virtual_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_FLUSHTLB` (`0x28` B, starts at `+0x28`).
#[repr(C)]
pub struct DxgkBuildPagingFlushTlb {
    pub root_segment_id: u32,
    pub _pad0: u32,
    pub root_segment_offset: u64,
    pub h_process: Pvoid,
    pub start_virtual_address: u64,
    pub end_virtual_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_FILLVIRTUAL` (`0x28` B, starts at `+0x28`).
#[repr(C)]
pub struct DxgkBuildPagingFillVirtual {
    pub h_allocation: Pvoid,
    pub allocation_offset_in_bytes: u64,
    pub fill_size_in_bytes: u64,
    pub fill_pattern: u32,
    pub _pad0: u32,
    pub destination_virtual_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_TRANSFERVIRTUAL` (`0x40` B, starts at `+0x28`).
#[repr(C)]
pub struct DxgkBuildPagingTransferVirtual {
    pub h_allocation: Pvoid,
    pub allocation_offset_in_bytes: u64,
    pub transfer_size_in_bytes: u64,
    pub source_virtual_address: u64,
    pub destination_virtual_address: u64,
    pub source_page_table: u64,
    pub transfer_direction: u32,
    pub flags: u32,
    pub destination_page_table: u64,
}

/// Exact x64 WDK `DXGKARG_BUILDPAGINGBUFFER` (`0x140` B; union payload at `+0x28`, `0x100` B).
#[repr(C)]
pub struct DxgkArgBuildPagingBuffer {
    pub p_dma_buffer: Pvoid,
    pub dma_size: u32,
    pub _pad0: u32,
    pub p_dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub operation: u32,
    pub multipass_offset: u32,
    pub _pad1: u32,
    pub payload: [u64; 32],
    pub h_system_context: Pvoid,
    pub dma_buffer_gpu_va: u64,
    pub dma_buffer_write_offset: u32,
    pub _pad2: u32,
}

const _: () = {
    assert!(size_of::<DxgkPte>() == 0x10);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, operation) == 0x1c);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, payload) == 0x28);
    assert!(size_of::<DxgkArgBuildPagingBuffer>() == 0x140);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, h_system_context) == 0x128);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, dma_buffer_gpu_va) == 0x130);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, dma_buffer_write_offset) == 0x138);
    assert!(offset_of!(DxgkBuildPagingFillVirtual, destination_virtual_address) == 0x20);
    assert!(offset_of!(DxgkBuildPagingTransferVirtual, transfer_direction) == 0x30);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, page_table_address_lo) == 0x10);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, p_page_table_entries) == 0x20);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, start_index) == 0x28);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, flags) == 0x34);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, h_process) == 0x48);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, update_mode) == 0x50);
    assert!(size_of::<DxgkBuildPagingUpdatePageTable>() == 0x68);
};

/// DXGKARG_CREATEHWQUEUE in WDK 10.0.28000.0. The native progress
/// handle is unused by this miniport.
#[repr(C)]
pub struct DxgkArgCreateHwQueue {
    pub h_hw_queue: Pvoid,
    pub flags: u32,
    pub private_driver_data_size: u32,
    pub p_private_driver_data: Pvoid,
    pub h_hw_queue_progress_fence: u32,
    pub _pad: u32,
    pub hw_queue_progress_fence_cpu_va: Pvoid,
    pub hw_queue_progress_fence_gpu_va: u64,
    pub h_hw_queue_native_progress_fence: Pvoid,
}

/// WDK d3dkmddi.h DXGKARG_SUBMITCOMMANDTOHWQUEUE. The 64-bit progress
/// value precedes the DMA address (621.47, 0x140e617ed and 0x140e617fa).
#[repr(C)]
pub struct DxgkArgSubmitCommandToHwQueue {
    pub h_hw_queue: Pvoid,
    pub hw_queue_progress_fence_id: u64,
    pub dma_buffer_virtual_address: u64,
    pub dma_buffer_size: u32,
    pub dma_buffer_private_data_size: u32,
    pub dma_buffer_private_data: Pvoid,
    pub flags: u32,
    pub _pad: u32,
    pub hw_queue_progress_fence_gpu_va: u64,
    pub hw_queue_progress_fence_cpu_va: Pvoid,
}

#[repr(C)]
struct QueryCurrentFence {
    current_fence: u32,
    node_ordinal: u32,
    engine_ordinal: u32,
}

#[repr(C)]
struct QueryDependentEngineGroup {
    node_ordinal: u32,
    engine_ordinal: u32,
    dependent_node_ordinal_mask: u64,
}

/// Exact x64 WDK `DXGKARG_SIGNALMONITOREDFENCE` (`d3dkmddi.h:5731`, `0x50` B).
#[repr(C)]
pub struct DxgkArgSignalMonitoredFence {
    pub kernel_submission_type: u32,
    pub _pad0: u32,
    pub p_dma_buffer: Pvoid,
    pub dma_buffer_gpu_va: u64,
    pub dma_size: u32,
    pub _pad1: u32,
    pub p_dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub multipass_offset: u32,
    pub monitored_fence_gpu_va: u64,
    pub monitored_fence_value: u64,
    pub monitored_fence_cpu_va: Pvoid,
    pub h_hw_queue: Pvoid,
}

const _: () = {
    assert!(offset_of!(DxgkArgSignalMonitoredFence, p_dma_buffer) == 0x08);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, dma_size) == 0x18);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, p_dma_buffer_private_data) == 0x20);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, monitored_fence_gpu_va) == 0x30);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, monitored_fence_value) == 0x38);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, monitored_fence_cpu_va) == 0x40);
    assert!(size_of::<DxgkArgSignalMonitoredFence>() == 0x50);
};

/// Full `0x608`-byte (1,544-byte) `DRIVER_INITIALIZATION_DATA` verified from
/// `621.47` `nvlddmkm.sys` (`0x1461f0563`, `0x1461f2e10`, `0x1461f3f70`).
///
/// Allocated in NonPagedPool during `DriverEntry` to keep kernel stack frames well below 1,024 bytes.
#[repr(C)]
pub struct DriverInitializationData {
    /// Interface version registered by init_in_place.
    pub version: u32,
    pub _pad0: u32,
    /// `+0x008` (slot 1): `DxgkDdiAddDevice`
    pub dxgk_ddi_add_device:
        Option<unsafe extern "system" fn(*mut DeviceObject, *mut Pvoid) -> NtStatusRaw>,
    /// `+0x010` (slot 2): `DxgkDdiStartDevice`
    pub dxgk_ddi_start_device: Option<
        unsafe extern "system" fn(
            Pvoid,
            *const DxgkStartInfo,
            *const DxgkInterface,
            *mut u32,
            *mut u32,
        ) -> NtStatusRaw,
    >,
    /// `+0x018` (slot 3): `DxgkDdiStopDevice`
    pub dxgk_ddi_stop_device: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x020` (slot 4): `DxgkDdiRemoveDevice`
    pub dxgk_ddi_remove_device: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x028` (slot 5): `DxgkDdiDispatchIoRequest`
    pub dxgk_ddi_dispatch_io_request:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x030` (slot 6): `DxgkDdiInterruptRoutine` (non-paged)
    pub dxgk_ddi_interrupt_routine: Option<unsafe extern "system" fn(Pvoid, u32) -> u8>,
    /// `+0x038` (slot 7): `DxgkDdiDpcRoutine` (non-paged)
    pub dxgk_ddi_dpc_routine: Option<unsafe extern "system" fn(Pvoid)>,
    /// `+0x040` (slot 8): `DxgkDdiQueryChildRelations` (`0x141988f00`)
    pub dxgk_ddi_query_child_relations:
        Option<unsafe extern "system" fn(Pvoid, Pvoid, u32) -> NtStatusRaw>,
    /// `+0x048` (slot 9): `DxgkDdiQueryChildStatus` (`0x141989240`)
    pub dxgk_ddi_query_child_status:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkChildStatus, u8) -> NtStatusRaw>,
    /// `+0x050` (slot 10): `DxgkDdiQueryDeviceDescriptor` (`0x141989600`)
    pub dxgk_ddi_query_device_descriptor:
        Option<unsafe extern "system" fn(Pvoid, u32, *mut DxgkDeviceDescriptor) -> NtStatusRaw>,
    /// `+0x058` (slot 11): `DxgkDdiSetPowerState` (`0x141989e80`)
    pub dxgk_ddi_set_power_state:
        Option<unsafe extern "system" fn(Pvoid, u32, u32, u32) -> NtStatusRaw>,
    /// `+0x060` (slot 12): `DxgkDdiNotifyAcpiEvent`
    pub dxgk_ddi_notify_acpi_event:
        Option<unsafe extern "system" fn(Pvoid, u32, u32, Pvoid, *mut u32) -> NtStatusRaw>,
    /// `+0x068` (slot 13): `DxgkDdiResetDevice` (non-paged)
    pub dxgk_ddi_reset_device: Option<unsafe extern "system" fn(Pvoid)>,
    /// `+0x070` (slot 14): `DxgkDdiUnload`
    pub dxgk_ddi_unload: Option<unsafe extern "system" fn()>,
    /// `+0x078..+0x080`: `QueryInterface`, `ControlEtwLogging` (2 slots)
    pub dxgk_ddi_query_interface: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub dxgk_ddi_control_etw_logging: Option<unsafe extern "system" fn(u8, u32, u8)>,
    /// `+0x088` (slot 17): `DxgkDdiQueryAdapterInfo` (`0x141890db0`)
    pub dxgk_ddi_query_adapter_info:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgQueryAdapterInfo) -> NtStatusRaw>,
    /// `+0x090` (slot 18): `DxgkDdiCreateDevice` (`0x14188a770`)
    pub dxgk_ddi_create_device:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateDevice) -> NtStatusRaw>,
    /// `+0x098` (slot 19): `DxgkDdiCreateAllocation` (`0x141889f60`)
    pub dxgk_ddi_create_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0a0` (slot 20): `DxgkDdiDestroyAllocation` (`0x14188b710`)
    pub dxgk_ddi_destroy_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0a8` (slot 21): `DxgkDdiDescribeAllocation` (`0x14188b4b0`)
    pub dxgk_ddi_describe_allocation:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0b0` (slot 22): `DxgkDdiGetStandardAllocationDriverData` (`0x14188ea70`)
    pub dxgk_ddi_get_standard_allocation_driver_data:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0b8` (slot 23): `DxgkDdiAcquireSwizzlingRange`
    pub dxgk_ddi_acquire_swizzling_range:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0c0` (slot 24): `DxgkDdiReleaseSwizzlingRange`
    pub dxgk_ddi_release_swizzling_range:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0c8` (slot 25): `DxgkDdiPatch`
    pub dxgk_ddi_patch: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0d0` (slot 26): `DxgkDdiSubmitCommand` (non-paged)
    pub dxgk_ddi_submit_command:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgSubmitCommand) -> NtStatusRaw>,
    /// `+0x0d8` (slot 27): `DxgkDdiPreemptCommand` (non-paged)
    pub dxgk_ddi_preempt_command:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgPreemptCommand) -> NtStatusRaw>,
    /// `+0x0e0` (slot 28): `DxgkDdiBuildPagingBuffer`
    pub dxgk_ddi_build_paging_buffer:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0e8` (slot 29): `DxgkDdiSetPalette`
    pub dxgk_ddi_set_palette: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0f0` (slot 30): `DxgkDdiSetPointerPosition`
    pub dxgk_ddi_set_pointer_position:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0f8` (slot 31): `DxgkDdiSetPointerShape`
    pub dxgk_ddi_set_pointer_shape: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x100` (slot 32): `DxgkDdiResetFromTimeout`
    pub dxgk_ddi_reset_from_timeout: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x108` (slot 33): `DxgkDdiRestartFromTimeout`
    pub dxgk_ddi_restart_from_timeout: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x110` (slot 34): `DxgkDdiEscape`
    pub dxgk_ddi_escape:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgEscape) -> NtStatusRaw>,
    /// `+0x118` (slot 35): `DxgkDdiCollectDbgInfo`
    pub dxgk_ddi_collect_dbg_info: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x120` (slot 36): `DxgkDdiQueryCurrentFence` (WDK `dispmprt.h`)
    pub dxgk_ddi_query_current_fence:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x128` (slot 37): `DxgkDdiIsSupportedVidPn`
    pub dxgk_ddi_is_supported_vid_pn:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgIsSupportedVidPn) -> NtStatusRaw>,
    /// `+0x130` (slot 38): `DxgkDdiRecommendFunctionalVidPn` (WDK `dispmprt.h`)
    pub dxgk_ddi_recommend_functional_vid_pn:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x138` (slot 39): `DxgkDdiEnumVidPnCofuncModality`
    pub dxgk_ddi_enum_vid_pn_cofunc_modality:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x140` (slot 40): `DxgkDdiSetVidPnSourceAddress` (non-paged)
    pub dxgk_ddi_set_vid_pn_source_address: Option<
        unsafe extern "system" fn(Pvoid, *const DxgkArgSetVidPnSourceAddress) -> NtStatusRaw,
    >,
    /// `+0x148` (slot 41): `DxgkDdiSetVidPnSourceVisibility`
    pub dxgk_ddi_set_vid_pn_source_visibility: Option<
        unsafe extern "system" fn(Pvoid, *const DxgkArgSetVidPnSourceVisibility) -> NtStatusRaw,
    >,
    /// `+0x150` (slot 42): `DxgkDdiCommitVidPn`
    pub dxgk_ddi_commit_vid_pn: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x158` (slot 43): `DxgkDdiUpdateActiveVidPnPresentPath`
    pub dxgk_ddi_update_active_vid_pn_present_path:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x160` (slot 44): `DxgkDdiRecommendMonitorModes` (WDK `dispmprt.h`)
    pub dxgk_ddi_recommend_monitor_modes:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x168` (slot 45): `DxgkDdiRecommendVidPnTopology` (WDK `dispmprt.h`)
    pub dxgk_ddi_recommend_vid_pn_topology:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x170` (slot 46): `DxgkDdiGetScanLine`
    pub dxgk_ddi_get_scan_line:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgGetScanLine) -> NtStatusRaw>,
    /// `+0x178` (slot 47): `DxgkDdiStopCapture`
    pub dxgk_ddi_stop_capture: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x180` (slot 48): `DxgkDdiControlInterrupt`
    pub dxgk_ddi_control_interrupt:
        Option<unsafe extern "system" fn(Pvoid, u32, u8) -> NtStatusRaw>,
    /// `+0x188` (slot 49): `DxgkDdiCreateOverlay`
    pub _reserved_188: Pvoid,
    /// `+0x190` (slot 50): `DxgkDdiDestroyDevice`
    pub dxgk_ddi_destroy_device: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x198` (slot 51): `DxgkDdiOpenAllocation`
    pub dxgk_ddi_open_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1a0` (slot 52): `DxgkDdiCloseAllocation`
    pub dxgk_ddi_close_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1a8` (slot 53): `DxgkDdiRender`
    pub dxgk_ddi_render: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1b0` (slot 54): `DxgkDdiPresent`
    pub dxgk_ddi_present: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1b8..+0x1c8`: `UpdateOverlay`, `FlipOverlay`, `DestroyOverlay` (3 slots)
    pub _reserved_1b8_1d0: [Pvoid; 3],
    /// `+0x1d0` (slot 58): `DxgkDdiCreateContext`
    pub dxgk_ddi_create_context:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateContext) -> NtStatusRaw>,
    /// `+0x1d8` (slot 59): `DxgkDdiDestroyContext`
    pub dxgk_ddi_destroy_context: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x1e0..+0x228`: WDDM 1.1 slots (10 slots)
    pub _reserved_1e0_230: [Pvoid; 10],
    /// `+0x230` (slot 70): `DxgkDdiQueryVidPnHWCapability`
    pub dxgk_ddi_query_vid_pn_hw_capability:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x238` (slot 71): `DxgkDdiSetPowerComponentFState`
    pub _reserved_238: Pvoid,
    /// `+0x240` (slot 72): `DxgkDdiQueryDependentEngineGroup`
    pub dxgk_ddi_query_dependent_engine_group:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x248` (slot 73): `DxgkDdiQueryEngineStatus`
    pub dxgk_ddi_query_engine_status:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x250` (slot 74): `DxgkDdiResetEngine`
    pub dxgk_ddi_reset_engine: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x258` (slot 75): `DxgkDdiStopDeviceAndReleasePostDisplayOwnership`
    pub dxgk_ddi_stop_device_and_release_post_display_ownership:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x260` (slot 76): `DxgkDdiSystemDisplayEnable`
    pub dxgk_ddi_system_display_enable: Option<
        unsafe extern "system" fn(Pvoid, u32, Pvoid, *mut u32, *mut u32, *mut u32) -> NtStatusRaw,
    >,
    /// `+0x268` (slot 77): `DxgkDdiSystemDisplayWrite`
    pub dxgk_ddi_system_display_write:
        Option<unsafe extern "system" fn(Pvoid, Pvoid, u32, u32, u32, u32, u32)>,
    /// `+0x270` (slot 78): `DxgkDdiCancelCommand`
    pub dxgk_ddi_cancel_command: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x278..+0x288`: `GetChildContainerId`, `PowerRuntimeControlRequest`, `SetVidPnMpo` (3 slots)
    pub _reserved_278_290: [Pvoid; 3],
    /// `+0x290` (slot 82): `DxgkDdiNotifySurpriseRemoval`
    pub dxgk_ddi_notify_surprise_removal:
        Option<unsafe extern "system" fn(Pvoid, u32) -> NtStatusRaw>,
    /// `+0x298` (slot 83): `DxgkDdiGetNodeMetadata`
    pub dxgk_ddi_get_node_metadata:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x2a0` (slot 84): `DxgkDdiSetPowerPState`
    pub _reserved_2a0: Pvoid,
    /// `+0x2a8` (slot 85): `DxgkDdiControlInterrupt2` (8-byte struct passed by value in `RDX`)
    pub dxgk_ddi_control_interrupt2:
        Option<unsafe extern "system" fn(Pvoid, DxgkArgControlInterrupt2) -> NtStatusRaw>,
    /// `+0x2b0` (slot 86): `DxgkDdiCheckMultiPlaneOverlaySupport`
    pub _reserved_2b0: Pvoid,
    /// `+0x2b8` (slot 87): `DxgkDdiCalibrateGpuClock` (mandatory in WDDM 2.0+)
    pub dxgk_ddi_calibrate_gpu_clock:
        Option<unsafe extern "system" fn(Pvoid, u32, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x2c0..+0x2c8`: `FormatHistoryBuffer`, `RenderGdi` (2 slots)
    pub dxgk_ddi_format_history_buffer:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub _reserved_2c8: Pvoid,
    /// `+0x2d0` (slot 90): `DxgkDdiSubmitCommandVirtual` (non-paged)
    pub dxgk_ddi_submit_command_virtual:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgSubmitCommandVirtual) -> NtStatusRaw>,
    /// `+0x2d8` (slot 91): `DxgkDdiSetRootPageTable`
    pub dxgk_ddi_set_root_page_table:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgSetRootPageTable)>,
    /// `+0x2e0` (slot 92): `DxgkDdiGetRootPageTableSize`
    pub dxgk_ddi_get_root_page_table_size:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgGetRootPageTableSize) -> usize>,
    /// `+0x2e8` (slot 93): `DxgkDdiMapCpuHostAperture`
    pub dxgk_ddi_map_cpu_host_aperture:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgMapCpuHostAperture) -> NtStatusRaw>,
    /// `+0x2f0` (slot 94): `DxgkDdiUnmapCpuHostAperture`
    pub dxgk_ddi_unmap_cpu_host_aperture:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgUnmapCpuHostAperture) -> NtStatusRaw>,
    /// `+0x2f8` (slot 95): `DxgkDdiCheckMultiPlaneOverlaySupport2`
    pub _reserved_2f8: Pvoid,
    /// `+0x300` (slot 96): `DxgkDdiCreateProcess`
    pub dxgk_ddi_create_process:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateProcess) -> NtStatusRaw>,
    /// `+0x308` (slot 97): `DxgkDdiDestroyProcess`
    pub dxgk_ddi_destroy_process: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x310..+0x328`: `SetVidPnMpo2`, `Reserved1`, `Reserved2`, `PowerRuntimeSetDeviceHandle` (4 slots)
    pub _reserved_310_330: [Pvoid; 4],
    /// `+0x330` (slot 102): `DxgkDdiSetStablePowerState` (mandatory in WDDM 2.0+)
    pub dxgk_ddi_set_stable_power_state: Option<unsafe extern "system" fn(Pvoid, Pvoid)>,
    /// `+0x338..+0x340`: `SetVideoProtectedRegion`, `CheckMultiPlaneOverlaySupport3` (2 slots)
    pub dxgk_ddi_set_video_protected_region:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub dxgk_ddi_check_multi_plane_overlay_support3:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x348` (slot 105): `DxgkDdiSetVidPnSourceAddressWithMultiPlaneOverlay3` (non-paged)
    pub dxgk_ddi_set_vid_pn_source_address_mpo3: Option<
        unsafe extern "system" fn(Pvoid, *mut DxgkArgSetVidPnSourceAddressMpo3) -> NtStatusRaw,
    >,
    /// `+0x350..+0x368`: WDDM 2.1 slots (4 slots)
    pub dxgk_ddi_post_multi_plane_overlay_present:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub _reserved_358: Pvoid,
    // ControlModeBehavior and UpdateMonitorLinkInfo are separate display DDIs.
    pub _reserved_360_370: [Pvoid; 2],
    /// `+0x370` (slot 110): `DxgkDdiCreateHwContext`
    pub dxgk_ddi_create_hw_context: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x378` (slot 111): `DxgkDdiDestroyHwContext`
    pub dxgk_ddi_destroy_hw_context: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x380` (slot 112): `DxgkDdiCreateHwQueue`
    pub dxgk_ddi_create_hw_queue:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateHwQueue) -> NtStatusRaw>,
    /// `+0x388` (slot 113): `DxgkDdiDestroyHwQueue`
    pub dxgk_ddi_destroy_hw_queue: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x390` (slot 114): `DxgkDdiSubmitCommandToHwQueue` (non-paged)
    pub dxgk_ddi_submit_command_to_hw_queue: Option<
        unsafe extern "system" fn(Pvoid, *const DxgkArgSubmitCommandToHwQueue) -> NtStatusRaw,
    >,
    /// `+0x398` (slot 115): `DxgkDdiSwitchToHwContextList`
    pub _reserved_398: Pvoid,
    /// `+0x3a0` (slot 116): `DxgkDdiResetHwEngine` (WDK `dispmprt.h`)
    pub dxgk_ddi_reset_hw_engine: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3a8..+0x3b0`: `CreatePeriodicFrameNotification`, `DestroyPeriodicFrameNotification` (2 slots)
    pub dxgk_ddi_create_periodic_frame_notification:
        Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    pub dxgk_ddi_destroy_periodic_frame_notification:
        Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x3b8` (slot 119): `DxgkDdiSetTimingsFromVidPn` (mandatory in WDDM 2.2+)
    pub dxgk_ddi_set_timings_from_vid_pn:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3c0` (slot 120): `DxgkDdiSetTargetGamma`
    pub dxgk_ddi_set_target_gamma: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3c8` (slot 121): `DxgkDdiSetTargetContentType`
    pub dxgk_ddi_set_target_content_type:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3d0` (slot 122): `DxgkDdiSetTargetAnalogCopyProtection`
    pub dxgk_ddi_set_target_analog_copy_protection:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3d8` (slot 123): `DxgkDdiSetTargetAdjustedColorimetry`
    pub dxgk_ddi_set_target_adjusted_colorimetry:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x3e0` (slot 124): `DxgkDdiDisplayDetectControl`
    pub dxgk_ddi_display_detect_control:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3e8` (slot 125): `DxgkDdiQueryConnectionChange`
    pub dxgk_ddi_query_connection_change:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3f0` (slot 126): `DxgkDdiExchangePreStartInfo`
    pub dxgk_ddi_exchange_pre_start_info:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub dxgk_ddi_get_multi_plane_overlay_caps:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub dxgk_ddi_get_post_composition_caps:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub _reserved_408_480: [Pvoid; 15],
    /// `+0x480` (slot 144): `DxgkDdiSignalMonitoredFence` (WDK `dispmprt.h`, non-paged)
    pub dxgk_ddi_signal_monitored_fence:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgSignalMonitoredFence) -> NtStatusRaw>,
    /// `+0x488` (slot 145): `DxgkDdiPresentToHwQueue` (WDK `dispmprt.h`)
    pub dxgk_ddi_present_to_hw_queue:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub _reserved_490_4b8: [Pvoid; 5],
    pub dxgk_ddi_collect_diagnostic_info:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    pub _reserved_4c0: Pvoid,
    /// `+0x4c8` (slot 153): `DxgkDdiControlInterrupt3`
    pub dxgk_ddi_control_interrupt3:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgControlInterrupt3) -> NtStatusRaw>,
    pub _reserved_4d0_608: [Pvoid; 39],
}

// Compile-time layout proofs verified 1:1 against WDK 10.0.28000.0 `km\dispmprt.h`.
const _: () = {
    assert!(size_of::<DriverInitializationData>() == DRIVER_INITIALIZATION_DATA_SIZE_WDDM3_2);
    assert!(offset_of!(DriverInitializationData, version) == 0x000);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_add_device) == 0x008);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_start_device) == 0x010);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_stop_device) == 0x018);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_remove_device) == 0x020);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_dispatch_io_request) == 0x028);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_interrupt_routine) == 0x030);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_dpc_routine) == 0x038);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_child_relations) == 0x040);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_child_status) == 0x048);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_device_descriptor) == 0x050);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_power_state) == 0x058);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_notify_acpi_event) == 0x060);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_device) == 0x068);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_unload) == 0x070);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_interface) == 0x078);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_etw_logging) == 0x080);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_adapter_info) == 0x088);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_device) == 0x090);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_allocation) == 0x098);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_allocation) == 0x0a0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_describe_allocation) == 0x0a8);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_get_standard_allocation_driver_data
        ) == 0x0b0
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_acquire_swizzling_range) == 0x0b8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_release_swizzling_range) == 0x0c0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_patch) == 0x0c8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_submit_command) == 0x0d0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_preempt_command) == 0x0d8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_build_paging_buffer) == 0x0e0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_palette) == 0x0e8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_pointer_position) == 0x0f0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_pointer_shape) == 0x0f8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_from_timeout) == 0x100);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_restart_from_timeout) == 0x108);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_escape) == 0x110);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_collect_dbg_info) == 0x118);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_current_fence) == 0x120);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_is_supported_vid_pn) == 0x128);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_recommend_functional_vid_pn
        ) == 0x130
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_enum_vid_pn_cofunc_modality
        ) == 0x138
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_vid_pn_source_address) == 0x140);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_vid_pn_source_visibility
        ) == 0x148
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_commit_vid_pn) == 0x150);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_update_active_vid_pn_present_path
        ) == 0x158
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_recommend_monitor_modes) == 0x160);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_recommend_vid_pn_topology) == 0x168);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_scan_line) == 0x170);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_stop_capture) == 0x178);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_interrupt) == 0x180);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_device) == 0x190);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_open_allocation) == 0x198);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_close_allocation) == 0x1a0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_render) == 0x1a8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_present) == 0x1b0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_context) == 0x1d0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_context) == 0x1d8);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_query_vid_pn_hw_capability
        ) == 0x230
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_stop_device_and_release_post_display_ownership
        ) == 0x258
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_system_display_enable) == 0x260);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_system_display_write) == 0x268);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_cancel_command) == 0x270);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_notify_surprise_removal) == 0x290);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_node_metadata) == 0x298);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_interrupt2) == 0x2a8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_calibrate_gpu_clock) == 0x2b8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_format_history_buffer) == 0x2c0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_submit_command_virtual) == 0x2d0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_root_page_table) == 0x2d8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_root_page_table_size) == 0x2e0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_map_cpu_host_aperture) == 0x2e8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_unmap_cpu_host_aperture) == 0x2f0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_process) == 0x300);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_process) == 0x308);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_stable_power_state) == 0x330);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_video_protected_region
        ) == 0x338
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_check_multi_plane_overlay_support3
        ) == 0x340
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_vid_pn_source_address_mpo3
        ) == 0x348
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_post_multi_plane_overlay_present
        ) == 0x350
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_hw_context) == 0x370);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_hw_context) == 0x378);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_hw_queue) == 0x380);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_hw_queue) == 0x388);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_submit_command_to_hw_queue
        ) == 0x390
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_hw_engine) == 0x3a0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_timings_from_vid_pn) == 0x3b8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_target_gamma) == 0x3c0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_target_content_type) == 0x3c8);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_target_analog_copy_protection
        ) == 0x3d0
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_target_adjusted_colorimetry
        ) == 0x3d8
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_display_detect_control) == 0x3e0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_connection_change) == 0x3e8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_exchange_pre_start_info) == 0x3f0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_signal_monitored_fence) == 0x480);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_present_to_hw_queue) == 0x488);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_interrupt3) == 0x4c8);

    assert!(offset_of!(DxgkInterface, device_handle) == 0x08);
    assert!(offset_of!(DxgkInterface, dxgk_cb_get_device_information) == 0x18);
    assert!(offset_of!(DxgkInterface, dxgk_cb_queue_dpc) == 0x30);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_interrupt) == 0x80);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_dpc) == 0x88);
    assert!(offset_of!(DxgkDeviceInfo, translated_resource_list) == 0x20);
    assert!(offset_of!(DxgkDeviceInfo, system_memory_size) == 0x28);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_query_dependent_engine_group
        ) == 0x240
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_engine_status) == 0x248);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_engine) == 0x250);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_create_periodic_frame_notification
        ) == 0x3a8
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_destroy_periodic_frame_notification
        ) == 0x3b0
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_get_multi_plane_overlay_caps
        ) == 0x3f8
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_post_composition_caps) == 0x400);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_collect_diagnostic_info) == 0x4b8);
    assert!(size_of::<DxgkArgCreateHwQueue>() == 0x38);
    assert!(offset_of!(DxgkArgCreateHwQueue, h_hw_queue_native_progress_fence) == 0x30);
    assert!(offset_of!(DxgkArgCreateAllocation, flags) == 0x20);
    assert!(size_of::<DxgkArgCreateAllocation>() == 0x28);
    assert!(offset_of!(DxgkArgCreateHwQueue, flags) == 0x08);
    assert!(offset_of!(DxgkArgCreateHwQueue, private_driver_data_size) == 0x0c);
    assert!(offset_of!(DxgkArgCreateHwQueue, p_private_driver_data) == 0x10);
    assert!(offset_of!(DxgkArgCreateHwQueue, h_hw_queue_progress_fence) == 0x18);
    assert!(offset_of!(DxgkArgCreateHwQueue, hw_queue_progress_fence_cpu_va) == 0x20);
    assert!(offset_of!(DxgkArgCreateHwQueue, hw_queue_progress_fence_gpu_va) == 0x28);
    assert!(size_of::<DxgkArgSubmitCommandToHwQueue>() == 0x40);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, h_hw_queue) == 0x00);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, hw_queue_progress_fence_id) == 0x08);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_virtual_address) == 0x10);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_size) == 0x18);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_private_data_size) == 0x1c);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_private_data) == 0x20);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, flags) == 0x28);
    assert!(
        offset_of!(
            DxgkArgSubmitCommandToHwQueue,
            hw_queue_progress_fence_gpu_va
        ) == 0x30
    );
    assert!(
        offset_of!(
            DxgkArgSubmitCommandToHwQueue,
            hw_queue_progress_fence_cpu_va
        ) == 0x38
    );
    assert!(size_of::<QueryCurrentFence>() == 0x0c);
    assert!(offset_of!(QueryCurrentFence, current_fence) == 0x00);
    assert!(offset_of!(QueryCurrentFence, node_ordinal) == 0x04);
    assert!(offset_of!(QueryCurrentFence, engine_ordinal) == 0x08);
    assert!(size_of::<QueryDependentEngineGroup>() == 0x10);
    assert!(offset_of!(QueryDependentEngineGroup, dependent_node_ordinal_mask) == 0x08);

    assert!(size_of::<DxgkStartInfo>() == 0x1c);
    assert!(offset_of!(DxgkStartInfo, adapter_luid_low) == 0x14);
    assert!(size_of::<DxgkArgEscape>() == 0x30);
    assert!(offset_of!(DxgkArgEscape, h_kmd_process_handle) == 0x28);
    assert!(offset_of!(DxgkArgEscape, h_device) == 0x00);
    assert!(offset_of!(DxgkArgEscape, flags) == 0x08);
    assert!(offset_of!(DxgkArgEscape, private_driver_data) == 0x10);
    assert!(offset_of!(DxgkArgEscape, private_driver_data_size) == 0x18);
    assert!(offset_of!(DxgkArgEscape, h_context) == 0x20);

    assert!(offset_of!(DxgkArgQueryAdapterInfo, r#type) == 0x00);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, input_data) == 0x08);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, input_data_size) == 0x10);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, output_data) == 0x18);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, output_data_size) == 0x20);

    assert!(offset_of!(DxgkArgSubmitCommandVirtual, h_context) == 0x00);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, submission_fence_id) == 0x28);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, engine_ordinal) == 0x38);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, node_ordinal) == 0x3c);
};

// The 621.01 negotiation table includes versions beyond the set of
// DDIs registered by this miniport. Use the actual registration as the
// upper bound until the higher-version contracts are implemented.
const REGISTERED_INTERFACE: u32 = nv_win_abi::wddm::DXGKDDI_INTERFACE_VERSION_WDDM2_6;

impl DriverInitializationData {
    /// Initializes a zeroed NonPagedPool `DriverInitializationData` in-place (zero stack footprint).
    pub unsafe fn init_in_place(dst: *mut Self) {
        unsafe {
            core::ptr::write_bytes(dst, 0, 1);
            let table = &mut *dst;
            table.version = REGISTERED_INTERFACE;
            table.dxgk_ddi_add_device = Some(dxgk_ddi_add_device);
            table.dxgk_ddi_start_device = Some(dxgk_ddi_start_device);
            table.dxgk_ddi_stop_device = Some(dxgk_ddi_stop_device);
            table.dxgk_ddi_remove_device = Some(dxgk_ddi_remove_device);
            table.dxgk_ddi_dispatch_io_request = Some(dxgk_ddi_dispatch_io_request);
            table.dxgk_ddi_interrupt_routine = Some(dxgk_ddi_interrupt_routine);
            table.dxgk_ddi_dpc_routine = Some(dxgk_ddi_dpc_routine);
            table.dxgk_ddi_query_child_relations = Some(dxgk_ddi_query_child_relations);
            table.dxgk_ddi_query_child_status = Some(dxgk_ddi_query_child_status);
            table.dxgk_ddi_query_device_descriptor = Some(dxgk_ddi_query_device_descriptor);
            table.dxgk_ddi_set_power_state = Some(dxgk_ddi_set_power_state);
            table.dxgk_ddi_reset_device = Some(dxgk_ddi_reset_device);
            table.dxgk_ddi_unload = Some(dxgk_ddi_unload);
            table.dxgk_ddi_query_adapter_info = Some(dxgk_ddi_query_adapter_info);
            table.dxgk_ddi_create_device = Some(dxgk_ddi_create_device);
            table.dxgk_ddi_create_allocation = Some(dxgk_ddi_create_allocation);
            table.dxgk_ddi_destroy_allocation = Some(dxgk_ddi_destroy_allocation);
            table.dxgk_ddi_describe_allocation = Some(dxgk_ddi_describe_allocation);
            table.dxgk_ddi_get_standard_allocation_driver_data =
                Some(dxgk_ddi_get_standard_allocation_driver_data);
            table.dxgk_ddi_acquire_swizzling_range = Some(dxgk_ddi_acquire_swizzling_range);
            table.dxgk_ddi_release_swizzling_range = Some(dxgk_ddi_release_swizzling_range);
            table.dxgk_ddi_patch = Some(dxgk_ddi_patch);
            table.dxgk_ddi_submit_command = Some(dxgk_ddi_submit_command);
            table.dxgk_ddi_preempt_command = Some(dxgk_ddi_preempt_command);
            table.dxgk_ddi_build_paging_buffer = Some(dxgk_ddi_build_paging_buffer);
            table.dxgk_ddi_set_palette = Some(dxgk_ddi_set_palette);
            table.dxgk_ddi_set_pointer_position = Some(dxgk_ddi_set_pointer_position);
            table.dxgk_ddi_set_pointer_shape = Some(dxgk_ddi_set_pointer_shape);
            table.dxgk_ddi_reset_from_timeout = Some(dxgk_ddi_reset_from_timeout);
            table.dxgk_ddi_restart_from_timeout = Some(dxgk_ddi_restart_from_timeout);
            table.dxgk_ddi_escape = Some(dxgk_ddi_escape);
            table.dxgk_ddi_collect_dbg_info = Some(dxgk_ddi_collect_dbg_info);
            table.dxgk_ddi_query_current_fence = Some(dxgk_ddi_query_current_fence);
            table.dxgk_ddi_is_supported_vid_pn = Some(dxgk_ddi_is_supported_vid_pn);
            table.dxgk_ddi_recommend_functional_vid_pn = Some(dxgk_ddi_recommend_functional_vid_pn);
            table.dxgk_ddi_enum_vid_pn_cofunc_modality = Some(dxgk_ddi_enum_vid_pn_cofunc_modality);
            table.dxgk_ddi_set_vid_pn_source_address = Some(dxgk_ddi_set_vid_pn_source_address);
            table.dxgk_ddi_set_vid_pn_source_visibility =
                Some(dxgk_ddi_set_vid_pn_source_visibility);
            table.dxgk_ddi_commit_vid_pn = Some(dxgk_ddi_commit_vid_pn);
            table.dxgk_ddi_update_active_vid_pn_present_path =
                Some(dxgk_ddi_update_active_vid_pn_present_path);
            table.dxgk_ddi_recommend_monitor_modes = Some(dxgk_ddi_recommend_monitor_modes);
            table.dxgk_ddi_recommend_vid_pn_topology = Some(dxgk_ddi_recommend_vid_pn_topology);
            table.dxgk_ddi_get_scan_line = Some(dxgk_ddi_get_scan_line);
            table.dxgk_ddi_control_interrupt = Some(dxgk_ddi_control_interrupt);
            table.dxgk_ddi_destroy_device = Some(dxgk_ddi_destroy_device);
            table.dxgk_ddi_open_allocation = Some(dxgk_ddi_open_allocation);
            table.dxgk_ddi_close_allocation = Some(dxgk_ddi_close_allocation);
            table.dxgk_ddi_render = Some(dxgk_ddi_render);
            table.dxgk_ddi_present = Some(dxgk_ddi_present);
            table.dxgk_ddi_create_context = Some(dxgk_ddi_create_context);
            table.dxgk_ddi_destroy_context = Some(dxgk_ddi_destroy_context);
            table.dxgk_ddi_query_vid_pn_hw_capability = Some(dxgk_ddi_query_vid_pn_hw_capability);
            table.dxgk_ddi_query_dependent_engine_group =
                Some(dxgk_ddi_query_dependent_engine_group);
            table.dxgk_ddi_query_engine_status = Some(dxgk_ddi_query_engine_status);
            table.dxgk_ddi_reset_engine = Some(dxgk_ddi_reset_engine);
            table.dxgk_ddi_stop_device_and_release_post_display_ownership =
                Some(dxgk_ddi_stop_device_and_release_post_display_ownership);
            table.dxgk_ddi_system_display_enable = Some(dxgk_ddi_system_display_enable);
            table.dxgk_ddi_system_display_write = Some(dxgk_ddi_system_display_write);
            // SchedulingCaps.CancelCommandAware is clear (0x4f). Stock
            // leaves slot 0x270 empty. CancelCommand carries byte ranges,
            // not node/engine ordinals or a submitted fence to retire.
            table.dxgk_ddi_notify_surprise_removal = Some(dxgk_ddi_notify_surprise_removal);
            table.dxgk_ddi_get_node_metadata = Some(dxgk_ddi_get_node_metadata);
            table.dxgk_ddi_control_interrupt2 = Some(dxgk_ddi_control_interrupt2);
            table.dxgk_ddi_calibrate_gpu_clock = Some(dxgk_ddi_calibrate_gpu_clock);
            table.dxgk_ddi_submit_command_virtual = Some(dxgk_ddi_submit_command_virtual);
            table.dxgk_ddi_set_root_page_table = Some(dxgk_ddi_set_root_page_table);
            table.dxgk_ddi_get_root_page_table_size = Some(dxgk_ddi_get_root_page_table_size);
            table.dxgk_ddi_map_cpu_host_aperture = Some(dxgk_ddi_map_cpu_host_aperture);
            table.dxgk_ddi_unmap_cpu_host_aperture = Some(dxgk_ddi_unmap_cpu_host_aperture);
            table.dxgk_ddi_create_process = Some(dxgk_ddi_create_process);
            table.dxgk_ddi_destroy_process = Some(dxgk_ddi_destroy_process);
            table.dxgk_ddi_set_stable_power_state = Some(dxgk_ddi_set_stable_power_state);
            table.dxgk_ddi_set_vid_pn_source_address_mpo3 =
                Some(dxgk_ddi_set_vid_pn_source_address_mpo3);
            table.dxgk_ddi_create_hw_context = Some(dxgk_ddi_create_hw_context);
            table.dxgk_ddi_destroy_hw_context = Some(dxgk_ddi_destroy_hw_context);
            table.dxgk_ddi_create_hw_queue = Some(dxgk_ddi_create_hw_queue);
            table.dxgk_ddi_destroy_hw_queue = Some(dxgk_ddi_destroy_hw_queue);
            table.dxgk_ddi_submit_command_to_hw_queue = Some(dxgk_ddi_submit_command_to_hw_queue);
            table.dxgk_ddi_reset_hw_engine = Some(dxgk_ddi_reset_hw_engine);
            table.dxgk_ddi_set_timings_from_vid_pn = Some(dxgk_ddi_set_timings_from_vid_pn);
            table.dxgk_ddi_set_target_gamma = Some(dxgk_ddi_set_target_gamma);
            table.dxgk_ddi_set_target_content_type = Some(dxgk_ddi_set_target_content_type);
            table.dxgk_ddi_set_target_analog_copy_protection =
                Some(dxgk_ddi_set_target_analog_copy_protection);
            table.dxgk_ddi_set_target_adjusted_colorimetry =
                Some(dxgk_ddi_set_target_adjusted_colorimetry);
            table.dxgk_ddi_display_detect_control = Some(dxgk_ddi_display_detect_control);
            table.dxgk_ddi_query_connection_change = Some(dxgk_ddi_query_connection_change);
            table.dxgk_ddi_exchange_pre_start_info = Some(dxgk_ddi_exchange_pre_start_info);
            table.dxgk_ddi_signal_monitored_fence = Some(dxgk_ddi_signal_monitored_fence);
            table.dxgk_ddi_present_to_hw_queue = Some(dxgk_ddi_present_to_hw_queue);
            table.dxgk_ddi_control_interrupt3 = Some(dxgk_ddi_control_interrupt3);
            table.dxgk_ddi_notify_acpi_event = Some(dxgk_ddi_notify_acpi_event);
            table.dxgk_ddi_query_interface = Some(dxgk_ddi_query_interface);
            table.dxgk_ddi_control_etw_logging = Some(dxgk_ddi_control_etw_logging);
            table.dxgk_ddi_stop_capture = Some(dxgk_ddi_stop_capture);
            table.dxgk_ddi_format_history_buffer = Some(dxgk_ddi_format_history_buffer);
            table.dxgk_ddi_set_video_protected_region = Some(dxgk_ddi_set_video_protected_region);
            table.dxgk_ddi_check_multi_plane_overlay_support3 =
                Some(dxgk_ddi_check_multi_plane_overlay_support3);
            table.dxgk_ddi_post_multi_plane_overlay_present =
                Some(dxgk_ddi_post_multi_plane_overlay_present);
            table.dxgk_ddi_create_periodic_frame_notification =
                Some(dxgk_ddi_create_periodic_frame_notification);
            table.dxgk_ddi_destroy_periodic_frame_notification =
                Some(dxgk_ddi_destroy_periodic_frame_notification);
            table.dxgk_ddi_collect_diagnostic_info = Some(dxgk_ddi_collect_diagnostic_info);
            table.dxgk_ddi_get_multi_plane_overlay_caps =
                Some(dxgk_ddi_get_multi_plane_overlay_caps);
            table.dxgk_ddi_get_post_composition_caps = Some(dxgk_ddi_get_post_composition_caps);
        }
    }
}

/// Sends an internal IOCTL to `\Device\DxgKrnl` requesting the 8-byte `pfnDxgkInitialize` pointer.
unsafe fn query_dxgkrnl_init_fn(
    dev_obj: *mut DeviceObject,
    ioctl_code: u32,
) -> Result<DxgkInitializeFn, NtStatus> {
    let mut pfn_raw: usize = 0;
    let mut event = KEvent::zeroed();
    let mut iosb = IoStatusBlock::default();
    unsafe { KeInitializeEvent(&mut event, 0, 0) };

    let irp = unsafe {
        IoBuildDeviceIoControlRequest(
            ioctl_code,
            dev_obj,
            core::ptr::null_mut(),
            0,
            (&mut pfn_raw as *mut usize).cast::<c_void>(),
            size_of::<usize>() as u32,
            1, // InternalDeviceIoControl
            &mut event,
            &mut iosb,
        )
    };
    if irp.is_null() {
        return Err(NtStatus::INSUFFICIENT_RESOURCES);
    }

    let call_st = unsafe { IofCallDriver(dev_obj, irp) };
    let final_st = if call_st == NtStatus::PENDING.raw() {
        unsafe {
            KeWaitForSingleObject(
                (&mut event as *mut KEvent).cast(),
                0,
                0,
                0,
                core::ptr::null(),
            );
        }
        NtStatus(iosb.status)
    } else {
        NtStatus(call_st)
    };

    if !final_st.is_success() {
        return Err(final_st);
    }
    if pfn_raw == 0 {
        return Err(NtStatus::UNSUCCESSFUL);
    }
    Ok(unsafe { core::mem::transmute::<usize, DxgkInitializeFn>(pfn_raw) })
}

/// Exact REA-verified `displib!DxgkInitialize` sequence (`0x1400e2b1c`).
pub unsafe fn dxgk_initialize(
    driver_object: *mut DriverObject,
    registry_path: *const UnicodeString,
    init_data: *mut DriverInitializationData,
) -> NtStatus {
    if driver_object.is_null() || registry_path.is_null() || init_data.is_null() {
        return NtStatus::INVALID_PARAMETER;
    }
    let version = unsafe { (*init_data).version };
    if !is_supported_dxgk_interface_version(version) {
        return NtStatus::REVISION_MISMATCH;
    }

    const DXGKRNL_NAME: [u16; 16] = [
        b'\\' as u16,
        b'D' as u16,
        b'e' as u16,
        b'v' as u16,
        b'i' as u16,
        b'c' as u16,
        b'e' as u16,
        b'\\' as u16,
        b'D' as u16,
        b'x' as u16,
        b'g' as u16,
        b'K' as u16,
        b'r' as u16,
        b'n' as u16,
        b'l' as u16,
        0,
    ];

    let mut dev_name = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut dev_name, DXGKRNL_NAME.as_ptr()) };

    let mut file_obj: *mut FileObject = core::ptr::null_mut();
    let mut dev_obj: *mut DeviceObject = core::ptr::null_mut();
    let st = unsafe {
        IoGetDeviceObjectPointer(
            &dev_name,
            0xC000_0000, // GENERIC_READ | GENERIC_WRITE
            &mut file_obj,
            &mut dev_obj,
        )
    };
    if st < 0 || dev_obj.is_null() {
        return NtStatus(st);
    }

    let pfn_res = match unsafe { query_dxgkrnl_init_fn(dev_obj, IOCTL_DXGK_INITIALIZE_V2) } {
        Err(NtStatus::INVALID_DEVICE_REQUEST) => unsafe {
            query_dxgkrnl_init_fn(dev_obj, IOCTL_DXGK_INITIALIZE_V1)
        },
        other => other,
    };

    unsafe { ObfDereferenceObject(file_obj.cast()) };

    match pfn_res {
        Ok(pfn) => NtStatus(unsafe { pfn(driver_object, registry_path, init_data) }),
        Err(err) => err,
    }
}

/// Allocates `DriverInitializationData` in NonPagedPool, populates it, runs `dxgk_initialize`,
/// hooks `\Device\NvAdminDevice`, and frees the init table.
pub unsafe fn initialize_miniport_driver(
    driver_object: *mut DriverObject,
    registry_path: *const UnicodeString,
) -> NtStatus {
    unsafe { klog::init() };
    if !driver_object.is_null() && !registry_path.is_null() {
        unsafe {
            driver_settings::init(driver_object, &*registry_path);
            if let Err(status) = boot_registry::publish(driver_object, &*registry_path) {
                return status;
            }
        }
    }
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<DriverInitializationData>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        unsafe { boot_registry::unpublish() };
        return NtStatus::INSUFFICIENT_RESOURCES;
    }

    let init_data = raw.cast::<DriverInitializationData>();
    unsafe { DriverInitializationData::init_in_place(init_data) };
    let ddi_ver = unsafe { (*init_data).version };
    let status = unsafe { dxgk_initialize(driver_object, registry_path, init_data) };
    klog::record(
        b"DxgkInit",
        u64::from(ddi_ver),
        u64::from(status.raw() as u32),
        0,
        0,
    );
    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] DriverEntry DxgkInitialize(ver=0x%x) -> 0x%08x\n"
                .as_ptr()
                .cast(),
            DXGKDDI_INTERFACE_VERSION_WDDM2_0,
            status.raw() as u32,
        );
    }
    unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
    if status.is_success() {
        let hook_st = unsafe { hook_major_functions(driver_object) };
        klog::record(b"HookMJ", u64::from(hook_st.raw() as u32), 0, 0, 0);
    } else {
        unsafe { boot_registry::unpublish() };
    }
    status
}

unsafe extern "system" fn dxgk_ddi_add_device(
    physical_device_object: *mut DeviceObject,
    miniport_device_context: *mut Pvoid,
) -> NtStatusRaw {
    if physical_device_object.is_null() || miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }

    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmAdapterContext>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }

    // 1418C3480. A single interface reference survives stop/start
    // and is released in RemoveDevice, after the last PCI user.
    let bus = match unsafe { crate::pci::bus::Bus::attach(physical_device_object) } {
        Ok(bus) => bus,
        Err(status) => {
            unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
            return status.raw();
        }
    };
    let ctx = raw.cast::<WddmAdapterContext>();
    unsafe {
        core::ptr::write_bytes(ctx, 0, 1);
        (&raw mut (*ctx).device_group).write(rm_pool::DeviceGroup::default());
        let c = &mut *ctx;
        c.physical_device_object = physical_device_object;
        c.pci_bus = Some(bus);
        c.emulator = driver_settings::emulator();
        c.platform = driver_settings::platform();
        c.model = driver_settings::DeviceModel::default();
        c.vpr_setting = driver_settings::vpr_setting();
        c.preemption_settings = driver_settings::preemption();
        c.dxgk_interface = DxgkInterface::empty();
        c.state_lock = SpinLock::uninit();
        c.state_lock.init();
        c.dispatch_mutex.init();
        c.paging_mutex.init();
        c.paging_events.init();
        c.bar0_map = MappedBar0::unmapped();
        c.resources = DeviceResources::empty();
        c.bar1_pa = 0;
        c.bar1_size = 0;
        // Queue and per-engine records are zero-valid in the cleared pool.
        c.d3d_q_head = AtomicU32::new(0);
        c.d3d_q_tail = AtomicU32::new(0);
        // P1a: auto-reset (SynchronizationEvent = 1), initially non-signaled.
        // Initialized here at PASSIVE_LEVEL before the adapter is published.
        KeInitializeEvent(&mut c.poller_event, 1, 0);
        c.display_vblank_pending = AtomicU32::new(0);
        c.present_flips = PresentFlipQueue::new();
        c.marked_objects = AtomicU32::new(0);
        c.gsp_session = GspRuntimeSession::alloc_uninit();
        c.hw_exec = HwExecManager::alloc_uninit();
        c.disp_channel = DispChannelManager::alloc_uninit();
        c.adapter = GpuAdapter::new_added();
        rm_pool::initialize(&mut c.rm_server);
        c.wddm_state.init_zeroed();
        c.display.init_zeroed();
        c.vidpn = nv_win_core::gpu::display::vidpn::VidPnModel::empty();
        *miniport_device_context = raw;
    }
    LIVE_ADAPTER_COUNT.fetch_add(1, Ordering::AcqRel);
    let admin_st = unsafe { ensure_admin_device_created() };
    klog::record(b"AddDevice", u64::from(admin_st.raw() as u32), 0, 0, 0);
    NtStatus::SUCCESS.raw()
}

const _: () = {
    assert!(size_of::<DxgkDeviceInfo>() == 0x50);
    assert!(core::mem::offset_of!(DxgkDeviceInfo, device_registry_path) == 0x10);
    assert!(core::mem::offset_of!(DxgkDeviceInfo, translated_resource_list) == 0x20);
};

/// 1419361F0. PASSIVE_LEVEL, exclusive StartDevice with a live
/// DXGKRNL_INTERFACE. Return the original successful callback status.
#[inline(never)]
unsafe fn capture_device_info(ctx: &mut WddmAdapterContext) -> NtStatusRaw {
    let mut dev_info = DxgkDeviceInfo {
        miniport_device_context: core::ptr::null_mut(),
        physical_device_object: core::ptr::null_mut(),
        device_registry_path: UnicodeString::empty(),
        translated_resource_list: core::ptr::null(),
        system_memory_size: 0,
        highest_physical_address: 0,
        agp_aperture_base: 0,
        agp_aperture_size: 0,
        docking_state: 0,
        _pad: 0,
    };

    let Some(get_info) = ctx.dxgk_interface.dxgk_cb_get_device_information else {
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    };
    let st = unsafe { get_info(ctx.dxgk_interface.device_handle, &mut dev_info) };
    klog::record(
        b"GetDevInf",
        u64::from(st as u32),
        dev_info.translated_resource_list as u64,
        0,
        0,
    );
    if st < 0 {
        return st;
    }
    if let Err(err) = unsafe {
        ctx.resources.capture(
            dev_info.translated_resource_list,
            &dev_info.device_registry_path,
        )
    } {
        return err.raw();
    }
    ctx.rm_server.system_memory_bytes = dev_info.system_memory_size;
    st
}

/// 141938158 -> 141937530. PASSIVE_LEVEL after users have stopped,
/// including unwind of partial StartDevice initialization.
unsafe fn release_device_info(ctx: &mut WddmAdapterContext) {
    // 1400F6871/6886 and 1400F53FB/5402 withdraw the object before
    // releasing the group. Registration retirement is a later stage.
    ctx.rm_server.detach_gpu();
    ctx.device_group.end(&mut ctx.rm_server);
    unsafe {
        ctx.resources.release();
        ctx.bar0_map.unmap();
    }
    ctx.bar1_pa = 0;
    ctx.bar1_size = 0;
}

/// Stage-1 0x10E follow-up (independent pre-live review finding F-1,
/// `target/agent-notes/prelive-review.md` §3): unwind a live GSP-RM session
/// on a StartDevice clean-fail exit BEFORE `release_device_info` unmaps
/// BAR0. Previously the DispFail/PgGate gate paths returned with GSP-RM
/// still running — WPR2 left locked (a same-boot re-attempt then failed the
/// `is_wpr2_up` pre-flight with STATE_IN_USE) and firmware still holding
/// DMA registrations (e.g. the display pushbuffer registered in
/// `disp_channel::allocate_live` step 2 before the step-3 alloc rejection
/// of the incident shape) that `DxgkDdiRemoveDevice` would free underneath
/// the running firmware.
///
/// Order mirrors `dxgk_ddi_stop_device`: (1) free the display-channel GSP-RM
/// objects and pushbuffers while GSP-RM is still live, (2) `stop_live`
/// (GSP_UNLOAD -> wait RISC-V HALTED -> release session DMA only when
/// halted; otherwise the DMA stays pinned with a `GspLeakDm` klog) — all
/// while BAR0 is still mapped. The hw_exec/disp_channel pool blocks are
/// left for `DxgkDdiRemoveDevice`: AddDevice allocated them once and a
/// failed StartDevice can be re-attempted without an intervening
/// RemoveDevice.
///
/// PASSIVE_LEVEL, exclusive StartDevice lifecycle, BAR0 mapped.
unsafe fn unwind_live_gsp_on_clean_fail(ctx: &mut WddmAdapterContext) {
    // 1. Display channels: GSP-RM free + pushbuffer free while GSP-RM lives.
    if !ctx.disp_channel.is_null() && !ctx.gsp_session.is_null() {
        let dc = unsafe { &mut *ctx.disp_channel };
        let gsp = unsafe { &mut *ctx.gsp_session };
        if dc.ready && gsp.ready {
            let _disp_gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
            unsafe { dc.release_live(gsp, &mut ctx.bar0_map) };
        }
    }
    // 2. GSP-RM session: GSP_UNLOAD -> HALTED wait -> DMA release.
    if !ctx.gsp_session.is_null() {
        let gsp = unsafe { &mut *ctx.gsp_session };
        let was_live = gsp.ready || gsp.fsp_sent;
        unsafe { gsp.stop_live(&mut ctx.bar0_map) };
        klog::record(
            b"GspClean",
            u64::from(was_live),
            u64::from(gsp.ready),
            u64::from(gsp.fsp_sent),
            0,
        );
    }
}

/// Fresh GB202 device. 140680460 takes the low revision byte and
/// two full IDs. The snapshot is the header read from this device's PDO.
/// 14019C180 reacquires the PCI token for STB separately from BAR discovery.
#[inline(never)]
fn boot_board(
    ctx: &WddmAdapterContext,
    platform: nv_win_core::rmapi::virtualization::Platform,
    device: nv_win_core::rmapi::virtualization::Device,
) -> crate::gsp_session::BootBoard {
    let mut record = nv_win_core::gpu::gsp_boot::request::PlatformRecord {
        selector: platform.hypervisor.map(|vendor| vendor as u32),
        stb: 0,
    };
    if device.passthrough {
        if let Some(bus) = &ctx.pci_bus {
            if let Some(head) = bus.config_word(0).and_then(|_| bus.capabilities()) {
                record.scan_stb(head, |off| bus.config_word(off));
            }
        }
    }
    let header = &ctx.pci_snapshot.config;
    let dword = |off: usize| {
        u32::from_le_bytes([
            header[off],
            header[off + 1],
            header[off + 2],
            header[off + 3],
        ])
    };
    crate::gsp_session::BootBoard {
        location: ctx.pci_snapshot.location(),
        identity: [dword(0), dword(0x2c), u32::from(header[8])],
        passthrough: device.passthrough,
        platform: record,
    }
}

/// PASSIVE_LEVEL. The caller serializes adapter start and stop.
/// 1400F648C → 1400F698F → 1400F3D75 → 14193A792. The session owns
/// boot retries. Only an initialized session can be published. A failed
/// start has no completion poller, published children or hardware contexts.
/// The caller holds the exclusive StartDevice lifecycle and a mapped BAR0.
#[inline(never)]
unsafe fn start_gsp(
    ctx: &mut WddmAdapterContext,
    boot: impl FnOnce(&mut GspRuntimeSession, &mut MappedBar0) -> Result<(), nv_win_abi::NvStatus>,
) -> Result<(), NtStatus> {
    use nv_win_abi::NvStatus;
    let result = match unsafe { ctx.gsp_session.as_mut() } {
        None => Err(NvStatus::INSUFFICIENT_RESOURCES),
        Some(session) if session.fsp_sent || session.ready => Err(NvStatus::STATE_IN_USE),
        Some(session) => boot(session, &mut ctx.bar0_map),
    };
    if let Err(cause) = result {
        // 1418B51E1 reads the mark count before unwinding. The adapter
        // count is distinct from the RM reason reported at 1400F698A.
        let status = if ctx.marked_objects.load(Ordering::Acquire) != 0 {
            NtStatus::UNSUCCESSFUL
        } else {
            NtStatus::INSUFFICIENT_RESOURCES
        };
        klog::record(
            b"GspFail",
            u64::from(cause.0),
            u64::from(status.raw() as u32),
            0,
            0,
        );
        ctx.access.unbind();
        ctx.adapter.stop();
        // Never reclaim memory still exposed to the device here. The
        // session survives the failed start and owns any outstanding DMA.
        if let Some(session) = unsafe { ctx.gsp_session.as_mut() } {
            session.release_inactive();
        }
        unsafe { release_device_info(ctx) };
        return Err(status);
    }
    Ok(())
}

/// Preflight selfcheck finding F-3 (stage-1 incident class, defense-in-depth):
/// NTSTATUS-level guard for every `DxgkDdiStartDevice` clean-fail exit that
/// returns a carried status. WDK contract (`DxgkDdiStartDevice`,
/// dispmprt.h): STATUS_SUCCESS means the adapter started; a failure return
/// must be an error NTSTATUS from Ntstatus.h — dxgkrnl then fails the
/// device start (Code 10) instead of proceeding to VidMm/paging setup on a
/// half-initialized adapter (the 2026-12-18 stage-1 shape). Any success or
/// otherwise non-failure status is substituted with STATUS_UNSUCCESSFUL —
/// the same deliberate failure `start_gsp` and the boot_probe-None exit
/// already return on this function's clean-fail paths, and the same
/// catch-all `NtStatus::from_nv_status` uses for every unmapped error
/// status. Fixed-constant exits (INVALID_PARAMETER / INSUFFICIENT_RESOURCES
/// / UNSUCCESSFUL / NOT_SUPPORTED PgGate) already return deliberate valid
/// failures and need no guard; the two `st < 0` resource-capture exits are
/// structurally guarded (the return is only reachable when `st < 0`).
const fn start_device_fail_ntstatus(status: NtStatus) -> NtStatus {
    if status.is_success() {
        NtStatus::UNSUCCESSFUL
    } else {
        status
    }
}

/// F-3 guard at the NvStatus-carrying clean-fail exits (ProbeErr,
/// Device::probe, DispFail): `from_nv_status(NvStatus::OK)` is SUCCESS, so
/// the mapped status must pass the NTSTATUS-level guard before it crosses
/// the DDI boundary.
const fn start_device_clean_fail_status(nv: nv_win_abi::NvStatus) -> NtStatus {
    start_device_fail_ntstatus(NtStatus::from_nv_status(nv))
}

/// Stage-1 fix (b) + preflight F-3: the DispFail clean-fail exit decision
/// and its return status, extracted so offline tests drive the exact exit
/// with mocked `allocate_live` outcomes. `Some(status)` = take the exit
/// (always a valid failure NTSTATUS — a carried `NvStatus::OK` with
/// `ready == false`, e.g. a future `allocate_live` regression, is
/// substituted with STATUS_UNSUCCESSFUL so StartDevice can never report
/// SUCCESS on a torn-down adapter); `None` = continue startup.
const fn disp_alloc_clean_fail_exit(res: nv_win_abi::NvStatus, ready: bool) -> Option<NtStatus> {
    // Raw-field comparison: the derived PartialEq on NvStatus is not const.
    if res.0 != nv_win_abi::NvStatus::OK.0 || !ready {
        Some(start_device_clean_fail_status(res))
    } else {
        None
    }
}

unsafe extern "system" fn dxgk_ddi_start_device(
    miniport_device_context: Pvoid,
    dxgk_start_info: *const DxgkStartInfo,
    dxgk_interface: *const DxgkInterface,
    number_of_video_present_sources: *mut u32,
    number_of_children: *mut u32,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || dxgk_interface.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }

    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    if unsafe { (*dxgk_interface).size } < size_of::<DxgkInterface>() as u32 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    if ctx.resources.active() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    ctx.dxgk_interface = unsafe { *dxgk_interface };
    ctx.reserve_range = unsafe { DxgkInterface::reserve_callback(dxgk_interface) };
    ctx.handles = unsafe { allocation::Callbacks::load(dxgk_interface) };
    ctx.reservation_extra = 0;
    ctx.access = Access::default();
    if !dxgk_start_info.is_null() {
        let si = unsafe { &*dxgk_start_info };
        ctx.adapter_luid =
            (u64::from(si.adapter_luid_high as u32) << 32) | u64::from(si.adapter_luid_low);
    }
    for lane in &mut ctx.lanes {
        *lane = SchedulerLane::new();
    }
    for records in &mut ctx.tracking {
        records.clear();
    }
    ctx.gp_sequences.fill(0);
    ctx.d3d_q_head.store(0, Ordering::Release);
    ctx.d3d_q_tail.store(0, Ordering::Release);
    ctx.gsp_lock.store(0, Ordering::Release);
    rm_pool::initialize(&mut ctx.rm_server);
    // Snapshot once at PASSIVE_LEVEL, outside the RM and hardware locks.
    // 621.01 0x1401cbf20 and 0x1400fac60. The WDK all-groups query
    // supplies the sum of active masks without restricting it to group 0.
    let processors = unsafe { crate::nt::KeQueryActiveProcessorCountEx(u16::MAX) };
    let cr4: u64;
    // SAFETY: read only the current processor's OSFXSR state.
    unsafe { core::arch::asm!("mov {}, cr4",out(reg) cr4,options(nomem,nostack,preserves_flags)) };
    let cpu = cpu_sample::capture(processors, cr4 & 0x200 != 0, || {
        let mut frequency = 0i64;
        let ticks = unsafe { crate::nt::KeQueryPerformanceCounter(&mut frequency) };
        (ticks as u64, frequency as u64)
    });
    ctx.rm_server.set_cpu_info(cpu);

    let st = unsafe { capture_device_info(ctx) };
    if st < 0 {
        return st;
    }
    // 1419364D0 captures the ordinary PCI header after GetDeviceInformation
    // and before decoding the translated ranges. Never use a partial read.
    let st = unsafe { ctx.pci_snapshot.capture(ctx.physical_device_object) };
    if st < 0 {
        unsafe { release_device_info(ctx) };
        return st;
    }
    if let Err(err) = unsafe { ctx.resources.decode() } {
        unsafe { release_device_info(ctx) };
        // F-3: a clean-fail exit never returns a non-failure status.
        return start_device_fail_ntstatus(err).raw();
    }
    let bar0 = ctx.resources.memory(0);
    let bar1 = ctx.resources.memory(1);
    let bar2 = ctx.resources.memory(2);
    let (ports, shared) = ctx.resources.attributes();
    klog::record(
        b"StartBAR0",
        bar0.physical_address,
        bar0.size,
        u64::from(ports),
        u64::from(shared),
    );
    ctx.bar1_pa = bar1.physical_address;
    ctx.bar1_size = bar1.size;
    klog::record_u64x2(b"StartBAR1", bar1.physical_address, bar1.size);
    klog::record_u64x2(b"StartBAR2", bar2.physical_address, bar2.size);
    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] StartDevice BAR0=0x%llx(0x%llx) BAR1=0x%llx(0x%llx) BAR2=0x%llx(0x%llx)\n"
                .as_ptr()
                .cast(),
            bar0.physical_address,
            bar0.size,
            bar1.physical_address,
            bar1.size,
            bar2.physical_address,
            bar2.size,
        );
    }
    // 1419365A9 starts with a zero limit on the optional second
    // mapping. There is no proven nonzero override on this path.
    if !unsafe { ctx.bar0_map.map_ranges(bar0, bar1, 0) } {
        unsafe { release_device_info(ctx) };
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    // 1418B4965 initializes the provider. 14193A623 then preserves
    // the adapter choice if a type-29 query already published one.
    // StartDevice owns the context exclusively at PASSIVE_LEVEL.
    unsafe {
        ctx.model.select(
            ctx.platform.os,
            ctx.physical_device_object,
            ctx.resources.path(),
            ctx.dxgk_interface.version.min(REGISTERED_INTERFACE),
            true,
        );
    }

    let location = ctx.pci_snapshot.location();
    if ctx
        .rm_server
        .register_gpu(location, bar0.physical_address)
        .is_err()
    {
        unsafe { release_device_info(ctx) };
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    let instance = match ctx.device_group.begin(&mut ctx.rm_server) {
        Ok(instance) => instance,
        Err(cause) => {
            klog::record(b"GroupFail", u64::from(cause.0), 0, 0, 0);
            unsafe { release_device_info(ctx) };
            return NtStatus::INSUFFICIENT_RESOURCES.raw();
        }
    };
    let identity = match ctx.adapter.start_with_pci(
        bar0,
        bar1,
        bar2,
        &ctx.bar0_map,
        Some(&ctx.pci_snapshot.config),
    ) {
        Ok(id) => id,
        Err(nv_err) => {
            klog::record(b"ProbeErr", u64::from(nv_err.0), 0, 0, 0);
            unsafe {
                DbgPrintEx(
                    DPFLTR_IHVVIDEO_ID,
                    DPFLTR_ERROR_LEVEL,
                    c"[nvdriver_wddm] StartDevice probe failed nv=0x%x\n"
                        .as_ptr()
                        .cast(),
                    nv_err.0,
                );
                release_device_info(ctx);
            }
            // F-3: guard the carried status — never SUCCESS on a clean fail.
            return start_device_clean_fail_status(nv_err).raw();
        }
    };

    // The host RM is attached to this adapter after PCI and BAR admission.
    // As at 1400f6b69, this is independent of subsequent GSP startup.
    let platform = cpu_sample::platform();
    let Some(boot) = ctx.adapter.boot_probe else {
        unsafe { release_device_info(ctx) };
        return NtStatus::UNSUCCESSFUL.raw();
    };
    let device = match nv_win_core::rmapi::virtualization::Device::probe(
        boot,
        platform,
        &ctx.bar0_map,
        |offset| ctx.pci_bus.as_ref()?.config_word(offset),
    ) {
        Ok(device) => device,
        Err(status) => {
            unsafe { release_device_info(ctx) };
            // F-3: guard the carried status — never SUCCESS on a clean fail.
            return start_device_clean_fail_status(status).raw();
        }
    };
    ctx.rm_server.attach_instance(instance);
    ctx.rm_server.set_virtualization(device);
    klog::record(
        b"ProbeOK",
        u64::from(identity.boot0),
        u64::from(identity.boot42),
        u64::from(identity.boot_id.chip_id),
        u64::from(identity.arch_family as u32),
    );

    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] StartDevice probed boot0=0x%08x boot42=0x%08x chip_id=0x%x arch=%u\n"
                .as_ptr()
                .cast(),
            identity.boot0,
            identity.boot42,
            identity.boot_id.chip_id,
            identity.arch_family as u32,
        );
    }

    // The live session implementation supports Blackwell2. A terminal
    // error on this path cannot fall through to adapter publication.
    let mut uuid = None;
    // Stage-1 0x10E fix (b): carries a failed display channel alloc out of
    // the Blackwell2 block so StartDevice can fail cleanly below instead of
    // letting dxgkrnl proceed to VidMm/paging setup on a half-initialized
    // adapter (the 2026-12-18 GB203 crash shape: DispAlEr 0xca7d rejected,
    // DispInit 0xffff, yet StartDevice returned SUCCESS).
    let mut disp_alloc_error = None;
    if identity.arch_family == nv_win_core::gpu::chip_arch::ArchFamily::Blackwell2 {
        let board = boot_board(ctx, platform, device);
        let result = unsafe {
            start_gsp(ctx, |session, bar| {
                session.try_start_live(bar, identity, bar0, bar1, bar2, &board)
            })
        };
        if let Err(status) = result {
            return status.raw();
        }
        let gsp = unsafe { &mut *ctx.gsp_session };
        if gsp.ready && gsp.static_info.fb_length != 0 {
            ctx.rm_server.set_vram_total(gsp.static_info.fb_length);
        }
        // PASSIVE_LEVEL, after the internal subdevice has been negotiated
        // and before publishing this adapter to the admin interface.
        if gsp.ready && identity.gsp_abi == nv_win_core::gpu::gsp_rpc::GspAbiVersion::R620 {
            uuid = gsp.ordinary_uuid();
            let mut last_cmd = 0;
            let status = ctx.rm_server.engines.discover(|cmd, p| {
                last_cmd = cmd;
                gsp.forward_rm_control_live(&mut ctx.bar0_map, cmd, p)
            });
            // 14196B4F0, 14196CA50. Query the GR0 relationships once,
            // after CE class filtering. Preserve the per-association
            // status for local 906F0101 and reuse the WDDM selection in
            // channel construction. Both belong to this adapter attach.
            if identity.boot_id.chip_id == 0x1b2 && status == nv_win_abi::NvStatus::OK {
                ctx.rm_server.engines.discover_associations(|cmd, p| {
                    gsp.forward_rm_control_live(&mut ctx.bar0_map, cmd, p)
                });
            }
            gsp.r620_engines = Some(ctx.rm_server.engines);
            // 1400f6475, 1401b6db4 and 140564ee0. This physical
            // adapter's R620 client completed GSP_INIT. A PCI ID
            // or the presence of firmware alone is insufficient.
            ctx.reservation_extra = ReservationPolicy {
                gsp_managed: true,
                flag_5475: false,
                flag_547f: false,
            }
            .extra();
            if status != nv_win_abi::NvStatus::OK {
                klog::record(b"EngQuery", u64::from(status.0), u64::from(last_cmd), 0, 0);
            }
        }

        // Allocate the NvDisplay core (0xca7d) + window (0xca7e) pushbuffer channels
        // through the live GSP-RM session (0x2080_0a58 + GSP_RM_ALLOC). PASSIVE_LEVEL
        // under gsp_lock. Stage-1 0x10E fix (b): failure is no longer non-fatal —
        // a rejected alloc is carried out of this block and fails StartDevice
        // cleanly below (display-plan.md risk #3: GSP-RM may reject display
        // allocs; the driver must handle that gracefully, not crash the OS).
        // (Merge: kept from the display M1 side; game/main removed the destructive
        // BAR1 read/write probe + FLR reset that used to follow — those stay removed.)
        if gsp.ready
            && !ctx.disp_channel.is_null()
            && !nv_win_core::gpu::display::is_display_fused_off(ctx.adapter.pci_device_id)
        {
            let _disp_gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
            let dc = unsafe { &mut *ctx.disp_channel };
            let res = unsafe {
                dc.allocate_live(gsp, &mut ctx.bar0_map, ctx.hw_exec, identity.arch_family)
            };
            klog::record(
                b"DispInit",
                u64::from(res.0),
                u64::from(u8::from(dc.ready)),
                0,
                0,
            );
            // F-3: the exit decision and its guarded return status are
            // computed together here (pinned by offline tests) so no
            // carried outcome — including a future OK-with-not-ready
            // `allocate_live` regression — can return SUCCESS.
            if let Some(exit) = disp_alloc_clean_fail_exit(res, dc.ready) {
                disp_alloc_error = Some((res, exit));
            }
        }
        // Ensure GB202 BAR1 is in PHYSICAL VID_MEM mode (base 0) so CPU BAR1 writes
        // (D3DKMTLock2 on the local segment) land 1:1 at the exact VRAM offset mapped by GPU PTEs.
        let b1_lo_before = ctx.bar0_map.read32(0x00b8_0f60);
        if gsp.ready && b1_lo_before != u32::MAX && (b1_lo_before & 0x200) != 0 {
            ctx.bar0_map.write32(0x00b8_0f60, 0);
            ctx.bar0_map.write32(0x00b8_0f64, 0);
            let mut spins = 0u32;
            while (ctx.bar0_map.read32(0x00b8_0f60) & 0x3) != 0 && spins < 10_000 {
                core::hint::spin_loop();
                spins += 1;
            }
        }
    }

    // Stage-1 0x10E fix: compute the preemption caps before the startup gates
    // that depend on them (moved up from below access.bind(); the assignment
    // itself is unchanged and still precedes adapter publication).
    ctx.preemption_caps = nv_win_core::rmapi::native_preemption_for_model(
        identity,
        ctx.preemption_settings,
        ctx.model.adapter(),
    );

    // Fix (b): the display core/window channel alloc was attempted and
    // rejected (klog DispAlEr/DispInit). Fail StartDevice cleanly with a
    // proper error NTSTATUS so dxgkrnl never proceeds to VidMm/paging setup
    // on a half-initialized adapter — the device shows Code 10 and the
    // desktop stays on the iGPU instead of bugchecking 0x10E later.
    if let Some((nv, status)) = disp_alloc_error {
        klog::record(
            b"DispFail",
            u64::from(nv.0),
            u64::from(identity.boot_id.chip_id),
            0,
            0,
        );
        // Reviewer F-1: stop the live GSP-RM session (display-channel
        // GSP-RM free + GSP_UNLOAD) BEFORE release_device_info unmaps BAR0,
        // so the clean fail leaves no live session and no firmware-held DMA
        // registrations behind.
        unsafe { unwind_live_gsp_on_clean_fail(ctx) };
        unsafe { release_device_info(ctx) };
        // F-3: the guarded status computed at the carry site — a valid
        // failure NTSTATUS by construction, never SUCCESS.
        return status.raw();
    }

    // Fix (c): paging servability gate. The paging advertisement is filled
    // per probed identity from the shared table (`rmapi::paging_caps_for`,
    // stage-1 follow-up closing review finding A4), and the FLUSH_TLB path
    // can only build its channel flush command for identities whose
    // preemption caps came from the verified GB202/R620 producer
    // (native_preemption_for_model) — both sides consume the same
    // `paging_identity_class` table, pinned by test. On any unserved
    // identity (e.g. the GB203 stage-1 card, chip 0x1b3) dxgmms2 would
    // issue FLUSH_TLB requests this driver cannot serve, so fail StartDevice
    // before VidMm setup; remove this gate only when a verified non-GB202
    // flush producer exists AND the table entry for that class is updated
    // from a stock capture at the same time.
    if !ctx.preemption_caps.paging_flush_servable() {
        klog::record(
            b"PgGate",
            u64::from(identity.boot_id.chip_id),
            u64::from(u8::from(ctx.preemption_caps.architecture_1b0)),
            u64::from(u8::from(ctx.preemption_caps.wide_signal)),
            0,
        );
        // Reviewer F-1: same teardown as DispFail — stop the live GSP-RM
        // session BEFORE release_device_info unmaps BAR0.
        unsafe { unwind_live_gsp_on_clean_fail(ctx) };
        unsafe { release_device_info(ctx) };
        return NtStatus::NOT_SUPPORTED.raw();
    }

    // The last available result on successful single-adapter startup.
    // Earlier stage results are independent of instance attachment.
    ctx.rm_server
        .complete_gpu_init(nv_win_abi::NvStatus::OK, uuid.unwrap_or_default());
    ctx.access.bind();
    set_active_adapter_ctx(ctx as *mut WddmAdapterContext);
    unsafe { start_hw_completion_poller(ctx) };

    // Real board probe at PASSIVE_LEVEL: stage the VBIOS PROM window, parse the DCB
    // board info (outputs + CCB i2c/aux ports + HPD GPIOs), then poll every output for
    // connect state and read its real EDID over PMGR DDC. On any failure the synthetic
    // single-DP fallback from AddDevice stays in place.
    {
        let mut delay = |us: u32| unsafe { crate::nt::KeStallExecutionProcessor(us) };
        let st = ctx
            .display
            .probe_board(&mut ctx.bar0_map, identity.arch_family);
        klog::record(
            b"DispBrd",
            u64::from(st.0),
            ctx.display.child_count() as u64,
            u64::from(ctx.display.source_count() as u32),
            0,
        );
        if st == nv_win_abi::NvStatus::OK {
            ctx.display.poll_outputs(&mut ctx.bar0_map, &mut delay);
        }
    }
    if !number_of_video_present_sources.is_null() {
        unsafe { *number_of_video_present_sources = ctx.display.source_count() as u32 };
    }
    if !number_of_children.is_null() {
        unsafe { *number_of_children = ctx.display.child_count() as u32 };
    }
    unsafe { klog::flush_to_file() };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_stop_device(miniport_device_context: Pvoid) -> NtStatusRaw {
    klog::record(b"StopDevice", 0, 0, 0, 0);
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    unsafe { (*ctx_ptr).access.unbind() };
    clear_active_adapter_ctx(ctx_ptr);
    let ctx = unsafe { &mut *ctx_ptr };
    unsafe { stop_hw_completion_poller(ctx) };
    // Preserve the queried progress until StartDevice resets this adapter.
    for records in &mut ctx.tracking {
        records.clear();
    }
    ctx.gp_sequences.fill(0);
    ctx.d3d_q_head.store(0, Ordering::Release);
    ctx.d3d_q_tail.store(0, Ordering::Release);
    if !ctx.hw_exec.is_null() {
        let gsp_opt = if ctx.gsp_session.is_null() {
            None
        } else {
            Some(unsafe { &mut *ctx.gsp_session })
        };
        unsafe { HwExecManager::teardown_and_free(ctx.hw_exec, gsp_opt, &mut ctx.bar0_map) };
        ctx.hw_exec = core::ptr::null_mut();
    }
    // Release display channels (GSP-RM free + pushbuffer free) while GSP-RM is still live.
    if !ctx.disp_channel.is_null() {
        let dc = unsafe { &mut *ctx.disp_channel };
        if dc.ready && !ctx.gsp_session.is_null() {
            let gsp = unsafe { &mut *ctx.gsp_session };
            if gsp.ready {
                let _disp_gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
                unsafe { dc.release_live(gsp, &mut ctx.bar0_map) };
            }
        }
        unsafe { DispChannelManager::destroy(ctx.disp_channel) };
        ctx.disp_channel = core::ptr::null_mut();
    }
    if !ctx.gsp_session.is_null() {
        unsafe { (*ctx.gsp_session).stop_live(&mut ctx.bar0_map) };
    }
    ctx.rm_server.recovery.clear();
    ctx.rm_server.engines = nv_win_core::rmapi::engines::EngineInventory::EMPTY;
    ctx.adapter.stop();
    unsafe { release_device_info(ctx) };
    ctx.rm_server.unregister_gpu();
    unsafe { klog::flush_to_file() };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_remove_device(miniport_device_context: Pvoid) -> NtStatusRaw {
    klog::record(b"RemoveDevice", 0, 0, 0, 0);
    unsafe { klog::flush_to_file() };
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    unsafe { (*ctx_ptr).access.unbind() };
    clear_active_adapter_ctx(ctx_ptr);
    let ctx = unsafe { &mut *ctx_ptr };
    unsafe { stop_hw_completion_poller(ctx) };
    if !ctx.hw_exec.is_null() {
        unsafe { HwExecManager::teardown_and_free(ctx.hw_exec, None, &mut ctx.bar0_map) };
        ctx.hw_exec = core::ptr::null_mut();
    }
    if !ctx.disp_channel.is_null() {
        unsafe { DispChannelManager::destroy(ctx.disp_channel) };
        ctx.disp_channel = core::ptr::null_mut();
    }
    if !ctx.gsp_session.is_null() {
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        ctx.gsp_session = core::ptr::null_mut();
    }
    unsafe { allocation::drain(ctx) };
    ctx.adapter.remove();
    unsafe { release_device_info(ctx) };
    ctx.rm_server.unregister_gpu();
    drop(ctx.pci_bus.take());
    unsafe { ExFreePoolWithTag(miniport_device_context, NVWIN_POOL_TAG) };
    if LIVE_ADAPTER_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
        unsafe { destroy_admin_device() };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_dispatch_io_request(
    _miniport_device_context: Pvoid,
    _vid_pn_source_id: u32,
    _video_request_packet: Pvoid,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_query_child_relations(
    miniport_device_context: Pvoid,
    child_relations: Pvoid,
    child_relations_size: u32,
) -> NtStatusRaw {
    // Exact x64 WDK `sizeof(DXGK_CHILD_DESCRIPTOR) == 0x1c` (28 B).
    // `StartDevice` reports `*number_of_children = 1`, so `dxgkrnl` allocates `2 * 0x1c = 0x38` B
    // (1 child descriptor + 1 zero-terminated `TypeUninitialized` sentinel).
    const CHILD_DESC_SIZE: usize = 0x1c;
    if miniport_device_context.is_null()
        || child_relations.is_null()
        || (child_relations_size as usize) < CHILD_DESC_SIZE * 2
    {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let count = ctx.display.child_count();
    if (child_relations_size as usize) < (count + 1) * CHILD_DESC_SIZE {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let buf = unsafe {
        core::slice::from_raw_parts_mut(child_relations.cast::<u8>(), child_relations_size as usize)
    };
    for b in buf.iter_mut() {
        *b = core::hint::black_box(0);
    }
    // One descriptor per real DCB board output (fallback: the single synthetic DP output),
    // followed by the zeroed TypeUninitialized sentinel.
    for i in 0..count {
        let d = &mut buf[i * CHILD_DESC_SIZE..(i + 1) * CHILD_DESC_SIZE];
        d[0x00..0x04].copy_from_slice(&1u32.to_le_bytes()); // ChildDeviceType = TypeVideoOutput
        d[0x04..0x08].copy_from_slice(&ctx.display.interface_technology(i).to_le_bytes());
        d[0x08..0x0c].copy_from_slice(&1u32.to_le_bytes()); // MonitorOrientationAwareness = MOA_NONE
        d[0x0c] = 0; // SupportsSdtvModes = FALSE
        d[0x10..0x14].copy_from_slice(&ctx.display.hpd_awareness(i).to_le_bytes());
        d[0x14..0x18].copy_from_slice(&0u32.to_le_bytes()); // AcpiUid = 0
        d[0x18..0x1c]
            .copy_from_slice(&nv_win_core::gpu::display::DisplayEngine::child_uid(i).to_le_bytes());
    }
    klog::record(
        b"ChildRel",
        u64::from(child_relations_size),
        count as u64,
        0,
        0,
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_child_status(
    miniport_device_context: Pvoid,
    child_status: *mut DxgkChildStatus,
    _non_destructive_only: u8,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || child_status.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let uid = unsafe { (*child_status).child_uid };
    // Real connect state from the last board poll (HPD/DDC probe per DCB output).
    let connected = ctx
        .display
        .output_index_for_uid(uid)
        .and_then(|i| ctx.display.out_connected.get(i).copied())
        .unwrap_or_else(|| {
            ctx.display
                .heads
                .iter()
                .any(|h| h.target_uid == uid && h.connected)
        });
    unsafe { (*child_status).value = u8::from(connected) };
    klog::record(b"ChildStat", u64::from(uid), u64::from(connected), 0, 0);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_device_descriptor(
    miniport_device_context: Pvoid,
    _child_uid: u32,
    descriptor: *mut DxgkDeviceDescriptor,
) -> NtStatusRaw {
    klog::record(b"QDevDesc", u64::from(_child_uid), 0, 0, 0);
    if miniport_device_context.is_null() || descriptor.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let desc = unsafe { &*descriptor };
    if desc.descriptor_buffer.is_null() || desc.descriptor_length == 0 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let out = unsafe {
        core::slice::from_raw_parts_mut(
            desc.descriptor_buffer.cast::<u8>(),
            desc.descriptor_length as usize,
        )
    };
    // Real EDID from the per-output DDC cache (PMGR I2C per DCB i2c_port); the
    // synthetic 4K EDID remains only as last-resort fallback inside read_child_edid.
    match ctx
        .display
        .read_child_edid(_child_uid, desc.descriptor_offset as usize, out)
    {
        Ok(_) => NtStatus::SUCCESS.raw(),
        Err(e) => NtStatus::from_nv_status(e).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_recommend_functional_vid_pn(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::DxgkArgRecommendFunctionalVidPn;
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgRecommendFunctionalVidPn>() };
    // Accept dxgkrnl's recommended functional VidPn when our model has paths for the
    // requested targets; the modes themselves were validated in EnumVidPnCofuncModality.
    let ok = ctx.vidpn.path_count > 0;
    klog::record(
        b"RecVidPn",
        u64::from(arg.number_of_vid_pn_targets),
        ctx.vidpn.path_count as u64,
        u64::from(ok),
        0,
    );
    if !ok {
        return NtStatus::NO_SUCH_DEVICE.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_is_supported_vid_pn(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgIsSupportedVidPn,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    // Real validation lives in `VidPnModel::is_supported` (EDID modes + pclk cap,
    // unit-tested). The handle's mode sets are enumerated by dxgkrnl via the VidPn
    // interface (layout unpinned — see wire-ddi.md risks); here we require a non-empty
    // recommended topology so an unplugged board reports "not supported".
    let supported = u8::from(ctx.vidpn.path_count > 0 && !args.is_null());
    unsafe { (*args).is_vid_pn_supported = supported };
    klog::record(
        b"IsSupVPn",
        u64::from(supported),
        ctx.vidpn.path_count as u64,
        0,
        0,
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_recommend_monitor_modes(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::DxgkArgRecommendMonitorModes;
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgRecommendMonitorModes>() };
    // Modes for the target come from its real EDID (VidPnModel::modes_for_target /
    // vidpn::fill_monitor_source_mode); accept when the target is known and connected.
    let modes = ctx.vidpn.modes_for_target(arg.video_present_target_id);
    let ok = !modes.is_empty();
    klog::record(
        b"RecMonMd",
        u64::from(arg.video_present_target_id),
        modes.len() as u64,
        u64::from(ok),
        0,
    );
    if !ok {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_enum_vid_pn_cofunc_modality(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::{
        DxgkArgEnumVidPnCofuncModality, DXGK_ENUM_PIVOT_TYPE_SOURCE, DXGK_ENUM_PIVOT_TYPE_TARGET,
    };
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgEnumVidPnCofuncModality>() };
    // Validate the enum pivot against the real topology model: a source pivot must
    // have a path; a target pivot must be a connected target with EDID modes.
    let ok = match arg.enum_pivot_type {
        DXGK_ENUM_PIVOT_TYPE_SOURCE => ctx
            .vidpn
            .path_for_source(arg.enum_pivot.vid_pn_source_id)
            .is_some(),
        DXGK_ENUM_PIVOT_TYPE_TARGET => !ctx
            .vidpn
            .modes_for_target(arg.enum_pivot.vid_pn_target_id)
            .is_empty(),
        _ => ctx.vidpn.path_count > 0,
    };
    klog::record(
        b"EnumCfnc",
        u64::from(arg.enum_pivot_type),
        u64::from(arg.enum_pivot.vid_pn_source_id),
        u64::from(ok),
        0,
    );
    if !ok {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    NtStatus::SUCCESS.raw()
}

/// Real modeset for `source_id` (head) at `mode`: encodes a core-channel modeset
/// (`encode_core_modeset`, SOR/protocol/display-id from the DCB output, timing from
/// the head's real EDID) into the pre-allocated core pushbuffer and kicks PUT.
/// PASSIVE_LEVEL; the channel spinlock is the only lock (no GSP, no allocation).
unsafe fn disp_modeset(
    ctx: &mut WddmAdapterContext,
    source_id: u32,
    mode: &nv_win_core::gpu::display::vidpn::VidPnMode,
) -> NtStatus {
    use crate::disp_channel::DISP_CH_CORE;
    use nv_win_core::gpu::chip_arch::ArchFamily;
    use nv_win_core::gpu::display::nvdisp_pushbuf::encode_core_modeset;
    use nv_win_core::gpu::display::vidpn::core_modeset_for;

    let Some(cm) = core_modeset_for(&ctx.display, source_id, mode) else {
        return NtStatus::INVALID_PARAMETER;
    };
    let family = ctx
        .adapter
        .identity
        .map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    let mgr = ctx.disp_channel;
    if mgr.is_null() {
        // No display channel (alloc failed): software-only fallback.
        return NtStatus::from_nv_status(ctx.display.commit_mode(
            source_id,
            DisplayMode {
                width: mode.width,
                height: mode.height,
                refresh_hz: mode.refresh_hz,
                bits_per_pixel: 32,
            },
        ));
    }
    let r = unsafe { &mut *mgr }.stage_and_kick(DISP_CH_CORE, &mut ctx.bar0_map, |pb| {
        encode_core_modeset(pb, family, &cm)
    });
    match r {
        Ok(_) => {
            let _ = ctx.display.commit_mode(
                source_id,
                DisplayMode {
                    width: mode.width,
                    height: mode.height,
                    refresh_hz: mode.refresh_hz,
                    bits_per_pixel: 32,
                },
            );
            NtStatus::SUCCESS
        }
        Err(e) => NtStatus::from_nv_status(e),
    }
}

/// Real scanout flip on the window channel. **DIRQL-capable** (`_KTEXT`
/// `DxgkDdiSetVidPnSourceAddress` path): only pre-allocated pushbuffer method
/// writes + one PUT kick — no GSP-RM call, no blocking lock, no allocation.
unsafe fn disp_flip(
    ctx: &mut WddmAdapterContext,
    source_id: u32,
    segment: u32,
    address: u64,
    fourcc: u32,
    pitch: u32,
    width: u32,
    height: u32,
    planes: u32,
) -> NtStatus {
    use crate::disp_channel::DISP_CH_WINDOW;
    use nv_win_core::gpu::chip_arch::ArchFamily;
    use nv_win_core::gpu::display::nvdisp_pushbuf::{
        encode_window_flip, C9_ADDR_LO_APERTURE_SYSMEM_NONCOH, C9_ADDR_LO_APERTURE_VIDMEM,
    };
    use nv_win_core::gpu::display::vidpn::window_flip_for;

    // [A] WDDM primary segment 1 = local VRAM -> VIDMEM aperture, else sysmem.
    let aperture = if segment == 1 {
        C9_ADDR_LO_APERTURE_VIDMEM
    } else {
        C9_ADDR_LO_APERTURE_SYSMEM_NONCOH
    };
    let Some(flip) = window_flip_for(source_id, address, aperture, fourcc, pitch, width, height)
    else {
        return NtStatus::INVALID_PARAMETER;
    };
    let family = ctx
        .adapter
        .identity
        .map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    let mgr = ctx.disp_channel;
    if mgr.is_null() {
        // Software-only fallback (channel alloc failed).
        return NtStatus::from_nv_status(ctx.display.flip_primary(
            source_id,
            segment,
            address,
            planes,
            None::<&mut MappedBar0>,
        ));
    }
    let r = unsafe { &mut *mgr }.stage_and_kick(DISP_CH_WINDOW, &mut ctx.bar0_map, |pb| {
        encode_window_flip(pb, family, &flip)
    });
    match r {
        Ok(_) => {
            // Mirror into the software head state (no MMIO here).
            let _ = ctx.display.flip_primary(
                source_id,
                segment,
                address,
                planes,
                None::<&mut MappedBar0>,
            );
            NtStatus::SUCCESS
        }
        Err(e) => NtStatus::from_nv_status(e),
    }
}

unsafe extern "system" fn dxgk_ddi_set_vid_pn_source_address(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetVidPnSourceAddress,
) -> NtStatusRaw {
    use nv_win_core::gpu::display::nvdisp_pushbuf::DRM_FORMAT_XRGB8888;
    use nv_win_core::gpu::display::vidpn::d3ddi_format_to_fourcc;
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // DIRQL-capable path: no state_lock, no gsp_lock — see disp_flip.
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let src = arg.vid_pn_source_id;
    // Format/pitch/dimensions from the allocation wrapper (NonPagedPool); without a
    // handle fall back to the head's current mode as XRGB8888.
    let (fourcc, pitch, w, h) = if !arg.h_allocation.is_null() {
        let a = unsafe { &*arg.h_allocation.cast::<WddmAllocationWrapper>() };
        (d3ddi_format_to_fourcc(a.format), a.pitch, a.width, a.height)
    } else {
        let m = ctx
            .display
            .heads
            .get(src as usize)
            .map(|hh| hh.mode)
            .unwrap_or(DisplayMode::UHD_4K_60);
        (DRM_FORMAT_XRGB8888, m.width * 4, m.width, m.height)
    };
    unsafe {
        disp_flip(
            ctx,
            src,
            arg.primary_segment,
            arg.primary_address,
            fourcc,
            pitch,
            w,
            h,
            1,
        )
    }
    .raw()
}

unsafe extern "system" fn dxgk_ddi_set_vid_pn_source_address_mpo3(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgSetVidPnSourceAddressMpo3,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    // MPO3: primary plane only (multi-plane composition is a later milestone); the
    // flip uses the head's stored primary address/segment from the last primary set.
    let src = arg.vid_pn_source_id;
    let (seg, addr, w, h) = match ctx.display.heads.get(src as usize) {
        Some(hh) => (
            hh.primary_segment,
            hh.primary_address,
            hh.mode.width,
            hh.mode.height,
        ),
        None => return NtStatus::INVALID_PARAMETER.raw(),
    };
    use nv_win_core::gpu::display::nvdisp_pushbuf::DRM_FORMAT_XRGB8888;
    unsafe {
        disp_flip(
            ctx,
            src,
            seg,
            addr,
            DRM_FORMAT_XRGB8888,
            w * 4,
            w,
            h,
            arg.plane_count,
        )
    }
    .raw()
}

unsafe extern "system" fn dxgk_ddi_set_vid_pn_source_visibility(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetVidPnSourceVisibility,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    let arg = unsafe { &*args };
    let src = arg.vid_pn_source_id;
    let visible = arg.visible != 0;
    // Hold `state_lock` (raised to DPC) for the whole visibility switch. Work
    // through the raw `ctx_ptr` afterwards: the guard borrows `ctx.state_lock`, so
    // passing `&mut *ctx` while it is alive would be a borrow conflict. Lock order
    // is state_lock -> disp-channel spinlock, same as everywhere else.
    let _guard = unsafe { (*ctx_ptr).state_lock.lock_raise_to_dpc() };
    let st = unsafe { (*ctx_ptr).display.set_visibility(src, visible) };
    if st != nv_win_abi::NvStatus::OK {
        return NtStatus::from_nv_status(st).raw();
    }
    // Real visibility switch on the window channel: off -> WIN_SET_CONTROL = 0 +
    // WIN_UPDATE (present disabled); on -> re-flip the stored primary surface.
    use crate::disp_channel::DISP_CH_WINDOW;
    use nv_win_core::gpu::display::nvdisp_pushbuf::{WindowEncoder, WIN_UPDATE};
    let mgr = unsafe { (*ctx_ptr).disp_channel };
    if !mgr.is_null() {
        if visible {
            use nv_win_core::gpu::display::nvdisp_pushbuf::DRM_FORMAT_XRGB8888;
            // Copy the stored primary out of `heads` first so the immutable borrow
            // ends before `disp_flip` takes the context again.
            let stored = unsafe {
                (*ctx_ptr).display.heads.get(src as usize).map(|hh| {
                    (
                        hh.primary_segment,
                        hh.primary_address,
                        hh.mode.width,
                        hh.mode.height,
                    )
                })
            };
            if let Some((seg, addr, w, h)) = stored {
                let _ = unsafe {
                    disp_flip(
                        &mut *ctx_ptr,
                        src,
                        seg,
                        addr,
                        DRM_FORMAT_XRGB8888,
                        w * 4,
                        w,
                        h,
                        1,
                    )
                };
            }
        } else {
            let r = unsafe { &mut *mgr }.stage_and_kick(
                DISP_CH_WINDOW,
                &mut unsafe { &mut (*ctx_ptr) }.bar0_map,
                |pb| {
                    WindowEncoder::set_control(pb, 0)?;
                    WindowEncoder::update(pb, WIN_UPDATE)
                },
            );
            let _ = r;
        }
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_commit_vid_pn(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::DxgkArgCommitVidPn;
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgCommitVidPn>() };
    let src = arg.affected_vid_pn_source_id;
    // Pick the target timing from the recommended model: preferred EDID mode of
    // the path's target. Then run the real core-channel modeset (pushbuffer + PUT).
    let Some(path) = ctx.vidpn.path_for_source(src) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    let Some(mode) = ctx.vidpn.modes_for_target(path.target_id).first().copied() else {
        return NtStatus::NO_SUCH_DEVICE.raw();
    };
    let st = unsafe { disp_modeset(ctx, src, &mode) };
    klog::record(
        b"CommitVP",
        u64::from(src),
        u64::from(mode.width),
        u64::from(mode.height),
        u64::from(st.raw() as u32),
    );
    st.raw()
}

/// `DxgkDdiUpdateActiveVidPnPresentPath` (phase F): mode-less flip update via
/// the same window-flip primitive. Only the identity transformation is
/// supported — scaler/rotation programming is not implemented, and neither are
/// gamma-ramp / copy-protection / content-type updates (all documented
/// follow-ups). An identity path re-flips the head's stored primary (like the
/// MPO3 primary-plane path) and enqueues a flip-completion record so vblank
/// completions stay 1:1 with programmed flips. Non-identity transformations
/// return `STATUS_NOT_SUPPORTED` with a rate-limited klog instead of silently
/// succeeding without applying the requested transformation.
unsafe extern "system" fn dxgk_ddi_update_active_vid_pn_present_path(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_core::gpu::display::nvdisp_pushbuf::DRM_FORMAT_XRGB8888;
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<nv_win_abi::wddm::DxgkArgUpdateActiveVidPnPresentPath>() };
    let path = &arg.vid_pn_present_path_info;
    let src = path.vid_pn_source_id;
    if src as usize >= nv_win_core::gpu::display::MAX_DISPLAY_HEADS {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // D3DKMDT_VIDPN_PRESENT_PATH_SCALING/ROTATION: Uninitialized = 0,
    // Identity = 1 (abi enums); anything else needs scaler/rotation hardware
    // programming that is not implemented yet.
    let identity = |v: u32| v == 0 || v == 1;
    if !identity(path.content_transformation.scaling)
        || !identity(path.content_transformation.rotation)
    {
        static TRANSFORM_LOG: AtomicU32 = AtomicU32::new(0);
        if TRANSFORM_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            klog::record(
                b"UpdPathT",
                u64::from(src),
                u64::from(path.content_transformation.scaling),
                u64::from(path.content_transformation.rotation),
                0,
            );
        }
        return NtStatus::NOT_SUPPORTED.raw();
    }
    let (seg, addr, w, h) = match ctx.display.heads.get(src as usize) {
        Some(hh) => (
            hh.primary_segment,
            hh.primary_address,
            hh.mode.width,
            hh.mode.height,
        ),
        None => return NtStatus::INVALID_PARAMETER.raw(),
    };
    if addr == 0 {
        // No primary has been flipped on this head yet.
        static NOPRIMARY_LOG: AtomicU32 = AtomicU32::new(0);
        if NOPRIMARY_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            klog::record(b"UpdPathNP", u64::from(src), 0, 0, 0);
        }
        return NtStatus::NOT_SUPPORTED.raw();
    }
    // Enqueue + re-flip under state_lock (same pattern as present_common).
    let ctx_ptr = core::ptr::from_mut(ctx);
    unsafe {
        let _guard = (*ctx_ptr).state_lock.lock_raise_to_dpc();
        let Some(seq) = (*ctx_ptr).present_flips.push(src, addr, seg) else {
            static QFULL_LOG: AtomicU32 = AtomicU32::new(0);
            if QFULL_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                klog::record(b"UpdPathQF", u64::from(src), addr, u64::from(seg), 0);
            }
            return NtStatus::NOT_SUPPORTED.raw();
        };
        let st = disp_flip(
            &mut *ctx_ptr,
            src,
            seg,
            addr,
            DRM_FORMAT_XRGB8888,
            w.saturating_mul(4),
            w,
            h,
            1,
        );
        if st != NtStatus::SUCCESS {
            (*ctx_ptr).present_flips.rollback(seq);
            return st.raw();
        }
        static FLIP_LOG: AtomicU32 = AtomicU32::new(0);
        if FLIP_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            klog::record(b"UpdPathFl", seq, addr, u64::from(seg), u64::from(src));
        }
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_scan_line(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgGetScanLine,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &mut *args };
    // REAL raster position: `NV_PDISP_RG_RASTER_ACTIVE(head)` (0x616340 + head*0x800),
    // hi 16 bits = active Y (`_nv040140rm`); in-vblank when past the mode's active height.
    // Single volatile MMIO read, no lock — safe at <= DISPATCH_LEVEL.
    use nv_win_core::gpu::display::channels::regs::{
        NV_PDISP_RG_RASTER_ACTIVE_BASE, NV_PDISP_RG_RASTER_ACTIVE_STRIDE,
    };
    use nv_win_core::gpu::display::channels::unpack_raster_active;
    use nv_win_core::gpu::display::vidpn::head_for_target;
    let head = head_for_target(&ctx.display, arg.vid_pn_target_id).unwrap_or(0);
    let raw = ctx
        .bar0_map
        .read32(NV_PDISP_RG_RASTER_ACTIVE_BASE + head * NV_PDISP_RG_RASTER_ACTIVE_STRIDE);
    let (_x, y) = unpack_raster_active(raw);
    let mode_h = ctx
        .display
        .heads
        .get(head as usize)
        .map(|h| h.mode.height)
        .unwrap_or(0)
        .max(1);
    arg.scan_line = y;
    arg.in_vertical_blank = u8::from(y >= mode_h);
    klog::record(
        b"ScanLn",
        u64::from(arg.vid_pn_target_id),
        u64::from(y),
        u64::from(arg.in_vertical_blank),
        0,
    );
    NtStatus::SUCCESS.raw()
}

// 621.01 14187bfcf, 14187c41f, 14187c8cf. V1 uses a BOOLEAN.
// V2/V3 encode DXGK_INTERRUPT_ENABLE as zero. Only V3 names a source.
/// `DXGK_INTERRUPT_TYPE` value for CRTC_VSYNC as observed in the 621.01 control
/// path (`DxgkDdiControlInterrupt3` arrives with `InterruptType == 3`) [O]. The
/// `DxgkCbNotifyInterrupt` arm reuses the same value [A: km header not on host].
const DXGK_INTERRUPT_CRTC_VSYNC: u32 = 3;

unsafe fn control_crtc_interrupt(
    adapter: Pvoid,
    interrupt_type: u32,
    source: u32,
    enable: bool,
) -> NtStatusRaw {
    if adapter.is_null() || interrupt_type != DXGK_INTERRUPT_CRTC_VSYNC {
        return NtStatus::NOT_IMPLEMENTED.raw();
    }
    let ctx = adapter.cast::<WddmAdapterContext>();
    let _guard = unsafe { (*ctx).state_lock.lock_raise_to_dpc() };
    let display = unsafe { &mut (*ctx).display };
    if display.control_vsync(source, enable) != nv_win_abi::NvStatus::OK {
        return NtStatus::NOT_IMPLEMENTED.raw();
    }
    // Real hardware arm/disarm: per affected head set/clear the NvDisplay
    // head-timing VBLANK enable in RM_INTR space (Blackwell2: RM_INTR_EN1
    // 0x611ef0 + 4*head, bit 0x2; stale pending bits are W1C-cleared in EVT
    // space first) via the arch policy in `kms::set_head_vblank_irq_rm_intr`.
    // Best-effort: the software state above is already updated; MMIO failures
    // (GPU lost) are logged, not propagated.
    let family = unsafe {
        (*ctx)
            .adapter
            .identity
            .map_or(ArchFamily::Blackwell2, |id| id.arch_family)
    };
    let profile = nv_win_core::gpu::display::arch::DisplayProfile::for_family(family);
    let targets = display.vsync_target_mask(source).unwrap_or(0);
    let mut head = 0u32;
    while head < nv_win_core::gpu::display::MAX_DISPLAY_HEADS as u32 {
        if targets & (1u32 << head) != 0
            && nv_win_core::gpu::display::kms::set_head_vblank_irq_rm_intr(
                unsafe { &mut (*ctx).bar0_map },
                &profile,
                head as u8,
                enable,
            )
            .is_err()
        {
            klog::record(b"CTRC", u64::from(head), u64::from(enable as u32), 0, 0);
        }
        head += 1;
    }
    let state = unsafe { &mut (*ctx).wddm_state };
    NtStatus::from_nv_status(
        state.control_interrupt(DXGK_INTERRUPT_CRTC_VSYNC, display.any_vsync_enabled()),
    )
    .raw()
}

unsafe extern "system" fn dxgk_ddi_control_interrupt2(
    miniport_device_context: Pvoid,
    arg: DxgkArgControlInterrupt2,
) -> NtStatusRaw {
    unsafe {
        control_crtc_interrupt(
            miniport_device_context,
            arg.interrupt_type,
            DisplayEngine::ALL_SOURCES,
            arg.interrupt_state == 0,
        )
    }
}

unsafe extern "system" fn dxgk_ddi_control_interrupt3(
    miniport_device_context: Pvoid,
    args: *const DxgkArgControlInterrupt3,
) -> NtStatusRaw {
    let Some(arg) = (unsafe { args.as_ref() }) else {
        return NtStatus::NOT_IMPLEMENTED.raw();
    };
    unsafe {
        control_crtc_interrupt(
            miniport_device_context,
            arg.interrupt_type,
            arg.vid_pn_source_id,
            arg.interrupt_state == 0,
        )
    }
}

unsafe extern "system" fn dxgk_ddi_set_power_state(
    miniport_device_context: Pvoid,
    _hardware_uid: u32,
    device_power_state: u32,
    _action_type: u32,
) -> NtStatusRaw {
    klog::record(
        b"SetPwr",
        u64::from(_hardware_uid),
        u64::from(device_power_state),
        u64::from(_action_type),
        0,
    );
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    NtStatus::from_nv_status(ctx.wddm_state.set_power_state(device_power_state)).raw()
}

unsafe extern "system" fn dxgk_ddi_reset_device(_miniport_device_context: Pvoid) {}
unsafe extern "system" fn dxgk_ddi_query_dependent_engine_group(
    miniport_device_context: Pvoid,
    p_args: Pvoid,
) -> NtStatusRaw {
    if !miniport_device_context.is_null() && !p_args.is_null() {
        let args = unsafe { &mut *p_args.cast::<QueryDependentEngineGroup>() };
        args.dependent_node_ordinal_mask =
            nv_win_core::rmapi::dependent_nodes(args.node_ordinal).unwrap_or(0);
    }
    NtStatus::SUCCESS.raw()
}
unsafe extern "system" fn dxgk_ddi_query_engine_status(
    miniport_device_context: Pvoid,
    p_args: Pvoid,
) -> NtStatusRaw {
    if !miniport_device_context.is_null() && !p_args.is_null() {
        // DXGKARG_QUERYENGINESTATUS: +0x00 NodeOrdinal, +0x04 EngineOrdinal, +0x08 EngineStatus (bit 0 = Responsive)
        let w = p_args.cast::<u32>();
        let (node, engine) = unsafe { (*w, *w.add(1)) };
        let Some(i) = gp_lane(node, engine) else {
            return NtStatus::SUCCESS.raw();
        };
        let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
        let mut hz = 0;
        // 1419a9cce. Neither video-only override applies to the
        // current inventory. Snapshot the first pending record and
        // its completion reference in the same scheduling epoch.
        let (p, now) = {
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            let now = unsafe { crate::nt::KeQueryPerformanceCounter(&mut hz) };
            (ctx.tracking[i].progress(), now)
        };
        unsafe { *w.add(2) = p.status(*w.add(2), now, hz) };
    }
    NtStatus::SUCCESS.raw()
}
// The current port binds one physical adapter and exposes the same
// ordinals in both reset DDIs. Validate before touching the returned
// fence or modifying a channel. Sample IRQL outside the state lock.
fn check_engine_reset(ctx: &WddmAdapterContext, node: u32, engine: u32) -> Result<(), NtStatus> {
    ctx.rm_server.recovery.begin_engine_reset(
        engine == 0 && ctx.access.engine_reset(),
        node,
        engine,
        SpinLock::current_irql(),
    )
}

struct ResetSync<'a> {
    records: &'a mut scheduler::Tracking,
    lane: &'a SchedulerLane,
    worker: scheduler::reset::Worker,
    policy: scheduler::reset::Policy,
    result: scheduler::reset::Outcome,
    intervention: bool,
}

/// DIRQL. The calling thread pins the channel inventory, owns the
/// dispatch mutex and holds state_lock across this synchronous call.
/// No waits, allocation, hardware writes or DMA notifications here.
unsafe extern "system" fn sync_reset_engine(data: Pvoid) -> u8 {
    let Some(p) = (unsafe { data.cast::<ResetSync<'_>>().as_mut() }) else {
        return 0;
    };
    let ok = p.records.reset(p.worker, p.policy, &mut p.result, |event| {
        if matches!(event, scheduler::reset::Event::Cancel { .. }) {
            p.intervention = true;
        }
    });
    if ok {
        p.lane.preemption.reset_engine();
    }
    u8::from(ok)
}

/// Caller holds the GSP lifetime guard. An unmatched device release
/// cannot be repaired by writing a fence into its DMA allocation.
/// Check siblings independently, even when the primary has caught up.
fn pending_channel_dma(hw: Option<&HwExecManager>, pair: Option<(u32, u32)>) -> bool {
    let Some(hw) = hw else {
        return false;
    };
    hw.channels.iter().any(|ch| {
        if !ch.in_use
            || pair.is_some_and(|(node, engine)| {
                ch.node_ordinal != node || ch.engine_ordinal.load(Ordering::Acquire) != engine
            })
        {
            return false;
        }
        if ch.submitted_fence.load(Ordering::Acquire) != ch.notified_fence.load(Ordering::Acquire) {
            return true;
        }
        ch.siblings.iter().any(|s| {
            let target = s.submitted_fence.load(Ordering::Acquire);
            if target == 0 {
                return false;
            }
            let va = s.sem_cpu_va.load(Ordering::Acquire);
            // SAFETY: hardware publishes the CPU mapping before
            // submitted_fence. Teardown requires the same lifetime guard.
            va == 0
                || ((unsafe { core::ptr::read_volatile(va as *const u64) } as u32)
                    .wrapping_sub(target) as i32)
                    < 0
        })
    })
}

/// PASSIVE_LEVEL. 140e55ed0. DXGKARG_RESETENGINE words 0 and 1
/// select the lane. Word 2 is an output only after a true callback.
unsafe extern "system" fn dxgk_ddi_reset_engine(
    miniport_device_context: Pvoid,
    p_args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || p_args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let w = p_args.cast::<u32>();
    let (node, engine) = unsafe { (*w, *w.add(1)) };
    if let Err(status) = check_engine_reset(ctx, node, engine) {
        return status.raw();
    }
    let Some(i) = gp_lane(node, engine) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    let iface = &ctx.dxgk_interface;
    let Some(sync) = iface.dxgk_cb_synchronize_execution else {
        return NtStatus::UNSUCCESSFUL.raw();
    };
    let Some(_dispatch) = (unsafe { ctx.dispatch_mutex.acquire() }) else {
        return NtStatus::UNSUCCESSFUL.raw();
    };
    // Never wait for a GSP owner while excluding the passive poller.
    let Some(_owner) = GspLockGuard::try_acquire(&ctx.gsp_lock) else {
        return NtStatus::UNSUCCESSFUL.raw();
    };
    let device_busy = pending_channel_dma(unsafe { ctx.hw_exec.as_ref() }, Some((node, engine)));
    let Some((_, descriptor_flags)) =
        nv_win_core::rmapi::context_descriptor(node, ctx.preemption_caps)
    else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let records = &mut ctx.tracking[i];
    let mut payload = ResetSync {
        intervention: device_busy || records.unresolved_dma(),
        lane: &ctx.lanes[i],
        records,
        worker: ctx.preemption_caps.worker(),
        policy: scheduler::reset::Policy {
            adapter_flags: 0, // One physical adapter, no linked group.
            enable_kernel_reset: u8::from(ctx.preemption_settings.kernel_reset()),
            descriptor_flags,
        },
        result: scheduler::reset::Outcome {
            status: scheduler::reset::FAILED,
            ..Default::default()
        },
    };
    let mut returned = 0u8;
    let status = unsafe {
        sync(
            iface.device_handle,
            sync_reset_engine,
            core::ptr::from_mut(&mut payload).cast(),
            0,
            &mut returned,
        )
    };
    let out = &payload.result;
    if status >= 0 && returned != 0 {
        unsafe { *w.add(2) = out.aborted };
    }
    let result = out.dispatch_status(status, returned != 0) as i32;
    if result != 0 {
        return result;
    }
    // 140e5644d..56533. Do not advertise physical recovery until
    // group cancellation, RM control and release have all succeeded.
    if payload.intervention || out.channel != 0 {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_unload() {
    klog::record(b"Unload", 0, 0, 0, 0);
    unsafe { klog::flush_to_file() };
    unsafe { destroy_admin_device() };
    unsafe { boot_registry::unpublish() };
}

/// Caller provides the header and, for the second pass, NbSegment
/// writable elements at the requested stride. The two legacy layouts
/// have no stride member. 621.01 1419523b0, 1419524a8, 141955a00.
unsafe fn query_segments(ctx: &WddmAdapterContext, q: &mut DxgkArgQueryAdapterInfo) -> NtStatusRaw {
    use nv_win_core::rmapi::{coherent_aperture_bytes, fill_legacy_segment, fill_segment_header};
    let modern = q.r#type == 11;
    let header_size = if modern { 0x28 } else { 0x20 };
    if q.output_data.is_null()
        || (q.output_data_size as usize) < header_size
        || (q.r#type == 2 && q.input_data.is_null())
    {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let out = unsafe { core::slice::from_raw_parts_mut(q.output_data.cast::<u8>(), header_size) };
    let ptr = unsafe { out.as_ptr().add(8).cast::<*mut u8>().read_unaligned() };
    let (stride, len) = match q.r#type {
        2 => (0x38, 0x38),
        5 => (0x48, 0x48),
        _ => (
            usize::from_le_bytes(out[0x20..0x28].try_into().unwrap()),
            0x58,
        ),
    };
    if !ptr.is_null() {
        let count = u32::from_le_bytes(out[..4].try_into().unwrap());
        // Keep the FFI bounded even when a caller supplies a bad extent.
        if count < segments::COUNT
            || stride < len
            || stride > isize::MAX as usize / segments::COUNT as usize
        {
            return NtStatus::INVALID_PARAMETER.raw();
        }
        let aperture =
            coherent_aperture_bytes(ctx.adapter.identity, ctx.rm_server.system_memory_bytes);
        let bar = ctx.adapter.bar1;
        for i in 0..segments::COUNT {
            let d = unsafe { core::slice::from_raw_parts_mut(ptr.add(i as usize * stride), len) };
            let result = if modern {
                fill_segment_descriptor4(
                    i,
                    bar.physical_address,
                    bar.size,
                    aperture,
                    ctx.adapter.identity,
                    d,
                )
            } else {
                fill_legacy_segment(
                    i,
                    bar.physical_address,
                    bar.size,
                    aperture,
                    ctx.adapter.identity,
                    q.r#type == 5,
                    d,
                )
            };
            if let Err(status) = result {
                return NtStatus::from_nv_status(status).raw();
            }
        }
    }
    let result = if modern {
        fill_query_segment4_header(out)
    } else {
        fill_segment_header(out)
    };
    match result {
        Ok(()) => NtStatus::SUCCESS.raw(),
        Err(e) => NtStatus::from_nv_status(e).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_query_adapter_info(
    miniport_device_context: Pvoid,
    query: *mut DxgkArgQueryAdapterInfo,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || query.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let q = unsafe { &mut *query };
    let status = match QueryAdapterInfoType::from_raw(q.r#type) {
        Some(QueryAdapterInfoType::UmDriverPrivate) => {
            let valid_size = matches!(
                q.output_data_size as usize,
                UMDRIVERPRIVATE_SIZE_621 | UMDRIVERPRIVATE_SIZE_582 | UMDRIVERPRIVATE_COMPACT_SIZE
            );
            if q.output_data.is_null() || !valid_size {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                // Private data is delivered in the output buffer. The full
                // writer at 0x1419560f1 expects zero separate input bytes.
                match ctx.rm_server.write_private(ctx.adapter.identity, 1, out) {
                    Ok(()) => {
                        if out.len() == UMDRIVERPRIVATE_SIZE_621
                            && ctx.adapter.lifecycle == nv_win_core::gpu::AdapterLifecycle::Started
                        {
                            // WDK ntddk.h, 621.01 0x141975c4e. Read once for
                            // the calling thread, never cache on the adapter.
                            // SAFETY: this DDI runs at PASSIVE_LEVEL. The
                            // returned HANDLE is an ID and is never dereferenced.
                            let pid = unsafe { crate::nt::PsGetCurrentProcessId() } as usize as u32;
                            nv_win_core::rmapi::fill_private_empty_process_table(
                                ctx.adapter.identity,
                                pid,
                                out,
                            );
                        }
                        if out.len() >= 0xccb4 && ctx.adapter_luid != 0 {
                            out[0xccac..0xccb4].copy_from_slice(&ctx.adapter_luid.to_le_bytes());
                        }
                        NtStatus::SUCCESS.raw()
                    }
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::DriverCaps) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                // No verified mid-buffer role-1 descriptor in this topology.
                // Stage-1 0x10E follow-up (review finding A4): the paging
                // advertisement (MemoryManagementCaps, paging node ordinal)
                // is filled per probed identity from the shared table
                // `rmapi::paging_caps_for` — the same table the StartDevice
                // PgGate consumes via `ctx.preemption_caps`.
                match fill_driver_caps_for_model(
                    out,
                    ctx.preemption_caps,
                    None,
                    ctx.model.adapter(),
                    ctx.adapter.identity,
                ) {
                    Ok(()) => NtStatus::SUCCESS.raw(),
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::NumPowerComponents) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                unsafe { *q.output_data.cast::<u32>() = 0 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(
            QueryAdapterInfoType::QuerySegment
            | QueryAdapterInfoType::QuerySegment3
            | QueryAdapterInfoType::QuerySegment4,
        ) => unsafe { query_segments(ctx, q) },
        Some(QueryAdapterInfoType::GpuMmuCaps) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                match fill_gpu_mmu_caps(ctx.adapter.identity, out) {
                    Ok(()) => NtStatus::SUCCESS.raw(),
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::PageTableLevelDesc) => {
            if q.output_data.is_null() || q.output_data_size < 0x14 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let level_index = if !q.input_data.is_null() && q.input_data_size >= 2 {
                    unsafe { *q.input_data.cast::<u16>() }
                } else {
                    0
                };
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                match fill_page_table_level_desc(ctx.adapter.identity, level_index, out) {
                    Ok(()) => NtStatus::SUCCESS.raw(),
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::PhysicalAdapterCaps) => {
            use nv_win_core::wddm_state::{PhysicalAdapterCaps, PAGING_NODE, SCHEDULER_NODES};
            if q.output_data.is_null() || q.input_data.is_null() || q.input_data_size < 4 {
                return NtStatus::INVALID_PARAMETER.raw();
            }
            // 1419525b6..623 indexes a physical member. This adapter is
            // unlinked and has exactly one device handle from StartDevice.
            let member = unsafe { q.input_data.cast::<u32>().read_unaligned() };
            if member != 0 {
                return NtStatus::INVALID_PARAMETER.raw();
            }
            // Stage-1 0x10E follow-up (review finding A4): the paging node
            // ordinal is advertised only for identity classes whose table
            // entry serves GPU-MMU paging (`rmapi::paging_caps_for`), the
            // same table the DriverCaps/GpuMmuCaps paths and the StartDevice
            // PgGate consume. [A] Unserved classes write 0 rather than an
            // invented ordinal; unreachable live (PgGate fails them first).
            let paging_advertised =
                nv_win_core::rmapi::paging_caps_for(ctx.adapter.identity).paging_node_advertised;
            let paging_node = if paging_advertised { PAGING_NODE } else { 0 };
            let caps = PhysicalAdapterCaps {
                nodes: SCHEDULER_NODES,
                paging: paging_node,
                handle: ctx.dxgk_interface.device_handle as u64,
                version: ctx.model.adapter(),
                vpr_setting: ctx.vpr_setting,
                vpr_node: paging_node,
            };
            let len = (q.output_data_size as usize).min(0x18);
            let out = unsafe { core::slice::from_raw_parts_mut(q.output_data.cast::<u8>(), len) };
            if caps.write(out).is_some() {
                NtStatus::SUCCESS.raw()
            } else {
                NtStatus::INVALID_PARAMETER.raw()
            }
        }
        Some(QueryAdapterInfoType::DisplayDriverCapsExt) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // Exact stock 621.01 DRIVERCAPS_EXT = 0x3 (SecureDisplaySupport | VirtualModeSupport)
                unsafe { *q.output_data.cast::<u32>() = 0x3 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::QueryColorimetryOverrides) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                // Zeroed DXGK_COLORIMETRY signals "no EDID colorimetry overrides".
                out.fill(0);
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::NodePerfData) => {
            if q.output_data.is_null() || q.output_data_size < 0x20 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // Read-only live query (default ON): current GPCCLK served from the
                // live-telemetry TTL cache (GSP-RM CLK_GET_INFO_V2, polled at most
                // once per 100 ms so this DDI never blocks on the ring); documented
                // static fallback when no live value exists. The static fallback and
                // the Max/OC caps come from the per-identity statics table
                // (`rmapi::identity_statics_for`, keyed by the probed chip id) so a
                // non-GB202 chip is never served the GB202 boost clock:
                // GB202 2.407 GHz [O], GB203 2.45 GHz [E-pub], unpinned 0 [A].
                let statics = nv_win_core::rmapi::identity_statics_for(ctx.adapter.identity);
                let mut hz: u64 = statics.max_gpc_hz;
                unsafe { crate::live_telemetry::refresh_if_due(miniport_device_context.cast()) };
                if let Some(t) = crate::live_telemetry::read_for(miniport_device_context as u64)
                    && let Some(mhz) = t.gpc_mhz
                    && mhz > 0
                {
                    hz = u64::from(mhz) * 1_000_000;
                }
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_NODE_PERFDATA: Frequency / MaxFrequency / MaxFrequencyOC (Hz)
                out[0x00..0x08].copy_from_slice(&hz.to_le_bytes());
                out[0x08..0x10].copy_from_slice(&statics.max_gpc_hz.to_le_bytes());
                out[0x10..0x18].copy_from_slice(&statics.max_gpc_hz.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::AdapterPerfData) => {
            // Packed `#pragma pack(push, 1)` in `d3dkmdt.h:1493..2501` -> `sizeof(DXGK_ADAPTER_PERFDATA) == 0x35`.
            if q.output_data.is_null() || q.output_data_size < 0x35 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // Live values (default ON) served from the live-telemetry TTL cache
                // (MCLK via CLK_GET_INFO_V2, temperature via THERM_POLICY_GET_STATUS,
                // polled at most once per 100 ms); documented static fallbacks per
                // field when no live value exists. The memory fallback and the
                // Max/OC caps come from the per-identity statics table
                // (`rmapi::identity_statics_for`): GB202 14 GHz [O], GB203 carries
                // the same value forward [A-provisional, no independent pin],
                // unpinned 0 [A].
                let statics = nv_win_core::rmapi::identity_statics_for(ctx.adapter.identity);
                let mut temp_deci_c: u32 = 0;
                let mut mem_hz: u64 = statics.max_mem_hz;
                unsafe { crate::live_telemetry::refresh_if_due(miniport_device_context.cast()) };
                if let Some(t) = crate::live_telemetry::read_for(miniport_device_context as u64) {
                    if let Some(m) = t.mem_mhz
                        && m > 0
                    {
                        mem_hz = u64::from(m) * 1_000_000;
                    }
                    if let Some(d) = t.temp_deci_c {
                        temp_deci_c = d;
                    }
                }
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_ADAPTER_PERFDATA (d3dkmdt.h, 0x38 B):
                // +0x00 MemoryFrequency, +0x08 MaxMemoryFrequency, +0x10 MaxMemoryFrequencyOC,
                // +0x28 FanRPM, +0x2c Power (0.1%), +0x30 Temperature (0.1 C)
                out[0x00..0x08].copy_from_slice(&mem_hz.to_le_bytes());
                out[0x08..0x10].copy_from_slice(&statics.max_mem_hz.to_le_bytes());
                out[0x10..0x18].copy_from_slice(&statics.max_mem_hz.to_le_bytes());
                out[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
                out[0x2c..0x30].copy_from_slice(&73u32.to_le_bytes());
                out[0x30..0x34].copy_from_slice(&temp_deci_c.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::AdapterPerfDataCaps) => {
            if q.output_data.is_null() || q.output_data_size < 0x1c {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_ADAPTER_PERFDATACAPS (d3dkmdt.h, 0x1c B). Register #10
                // (target/agent-notes/perf-statics.md §2b): field names
                // confirmed against public WDK documentation.
                // +0x00 MaxMemoryBandwidth (B/s) is pinnable per board
                // [E-pub] (published bandwidth = transfer rate x bus width
                // / 8, cross-validated on all three pinned boards) and now
                // serves from the identity statics table: GB202/None
                // byte-identical 1792 GB/s [E-pub], 5070 Ti 896 GB/s, 5080
                // 960 GB/s [E-pub], unpinned 0 [A].
                let statics = nv_win_core::rmapi::identity_statics_for(ctx.adapter.identity);
                out[0x00..0x08].copy_from_slice(&statics.max_mem_bandwidth_bps.to_le_bytes());
                // +0x08 MaxPCIEBandwidth: status quo 64 GB/s [A] round-number
                // synthetic (PCIe 5.0 x16 theoretical ~63.02 GB/s); all
                // pinned boards are PCIe 5.0 x16 [E-pub] so no per-board
                // delta exists; the exact figure is unpinned — left per the
                // audit rule, closing evidence: stock QAI type-26 capture.
                out[0x08..0x10].copy_from_slice(&64_000_000_000u64.to_le_bytes());
                // +0x10 MaxFanRPM: status quo 3200 [A]; no pin exists in any
                // allowed source (cooler/AIB-specific) — left, closing
                // evidence: stock QAI type-26 capture per board.
                out[0x10..0x14].copy_from_slice(&3200u32.to_le_bytes());
                // +0x14 TemperatureMax: status quo 90.0 C = GB202 TjMax
                // [A per-chip; register #15 open — GB203 TjMax unpinned] —
                // left, closing evidence: stock capture or NVIDIA public
                // thermal spec for GB203.
                out[0x14..0x18].copy_from_slice(&900u32.to_le_bytes());
                // +0x18 TemperatureWarning: status quo 88.0 C [A]; no pin —
                // left, closing evidence: stock QAI type-26 capture.
                out[0x18..0x1c].copy_from_slice(&880u32.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::GpuVersion) => {
            if q.output_data.is_null() || q.output_data_size < 0x80 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_GPUVERSION: BiosVersion[32] (UTF-16LE @ +0x00), GpuArchitecture[32] (@ +0x40).
                // Preflight selfcheck finding F-1: keyed on the probed
                // identity through the SHARED identity-statics table
                // (`rmapi::identity_statics_for`, same (chip_id, device_id)
                // keying as the perf arms above) — GB202/`None` keep the
                // verified stock strings byte-identical [O]; pinned
                // non-GB202 classes serve a family-only arch name and a
                // serve-less VBIOS string [A]; unpinned identities serve
                // less (empty) [A]. No non-GB202 VBIOS/arch string is
                // invented (perf-statics: composing one would be invention).
                let statics = nv_win_core::rmapi::identity_statics_for(ctx.adapter.identity);
                for (i, &b) in statics.bios_version.iter().take(32).enumerate() {
                    out[i * 2] = b;
                }
                for (i, &b) in statics.gpu_architecture.iter().take(32).enumerate() {
                    out[0x40 + i * 2] = b;
                }
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::PowerComponentInfo) => NtStatus::INVALID_PARAMETER.raw(),
        Some(QueryAdapterInfoType::HistoryBufferPrecision) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let count = (q.output_data_size as usize) / 4;
                let out =
                    unsafe { core::slice::from_raw_parts_mut(q.output_data.cast::<u32>(), count) };
                if nv_win_core::wddm_state::history_precision(out).is_none() {
                    return NtStatus::INVALID_PARAMETER.raw();
                }
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::SegmentMemoryState) => {
            if q.output_data.is_null() || q.output_data_size < 0x10 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // Stock 0x141955e90: zero unusable memory ranges.
                NtStatus::SUCCESS.raw()
            }
        }
        Some(
            QueryAdapterInfoType::IntegratedDisplayDescriptor
            | QueryAdapterInfoType::DisplayIdDescriptor
            | QueryAdapterInfoType::IntegratedDisplayDescriptor2
            | QueryAdapterInfoType::QueryTargetGammaCaps,
        ) => NtStatus::NOT_SUPPORTED.raw(),
        Some(QueryAdapterInfoType::UefiFramebufferRanges) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::FramebufferSaveSize) => {
            if q.output_data.is_null() || q.output_data_size < 8 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                unsafe { *q.output_data.cast::<u64>() = 0 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(
            QueryAdapterInfoType::HardwareReservedRanges
            | QueryAdapterInfoType::HardwareReservedRanges2,
        ) => {
            if q.output_data.is_null() || q.output_data_size < 0x10 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::DeviceTypeCaps) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                unsafe { *q.output_data.cast::<u32>() = 0 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::WddmDeviceCaps) => {
            // 141952016. A missing input and an explicit zero have
            // different defaults. Do not dereference short buffers.
            if q.output_data.is_null()
                || q.output_data_size < 4
                || (!q.input_data.is_null() && q.input_data_size < 4)
            {
                return NtStatus::INVALID_PARAMETER.raw();
            }
            let requested = if q.input_data.is_null() {
                0x1052
            } else {
                unsafe { q.input_data.cast::<u32>().read_unaligned() }
            };
            let cached = ctx.model.adapter();
            let selected = if cached != 0 {
                cached
            } else {
                let Some(_guard) = (unsafe { ctx.dispatch_mutex.acquire() }) else {
                    return NtStatus::UNSUCCESSFUL.raw();
                };
                // Before StartDevice the legacy device path has not
                // been populated. The modern path uses the AddDevice PDO.
                unsafe {
                    ctx.model.select(
                        ctx.platform.os,
                        ctx.physical_device_object,
                        &UnicodeString::empty(),
                        requested.min(REGISTERED_INTERFACE),
                        false,
                    )
                }
            };
            unsafe { q.output_data.cast::<u32>().write_unaligned(selected) };
            NtStatus::SUCCESS.raw()
        }
        Some(QueryAdapterInfoType::GpupCaps) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // Exact stock 0x141952b11: *out = 0x3
                unsafe { *q.output_data.cast::<u32>() = 0x3 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(
            QueryAdapterInfoType::ScanoutCaps
            | QueryAdapterInfoType::IommuCaps
            | QueryAdapterInfoType::UserModeSubmissionCaps
            | QueryAdapterInfoType::DirtyBitTrackingCaps,
        ) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::PhysicalMemoryCaps) => {
            if q.output_data.is_null() || q.output_data_size < 8 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // Exact stock 0x141952be9: 49-bit physical address mask (0x1ffffffffffff)
                unsafe { *q.output_data.cast::<u64>() = (1u64 << 49) - 1 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::NativeFenceCaps) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // Stock 0x141952cfc: MonitoredValueStride = 8 bytes.
                out[0..4].copy_from_slice(&8u32.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::DirtyBitTrackingSegmentCaps) => {
            // Stock 0x141952cd3: STATUS_NOT_IMPLEMENTED when dirty bit tracking is disabled.
            NtStatus::NOT_IMPLEMENTED.raw()
        }
        // The shipping 2.6 profile does not enable PBMM. The three
        // gated queries leave all caller storage untouched on rejection
        // (621.01 141952d38, 141952d7c, 141952f22). Type 4 goes to
        // the default invalid-parameter branch at 141952f4e.
        Some(
            QueryAdapterInfoType::QuerySegment2
            | QueryAdapterInfoType::QueryPagingBufferInfo
            | QueryAdapterInfoType::QuerySegmentCount
            | QueryAdapterInfoType::QueryMmuCount,
        ) => NtStatus::INVALID_PARAMETER.raw(),
        Some(QueryAdapterInfoType::QuerySegment5) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::QueryMmus) => NtStatus::SUCCESS.raw(),
        // `DXGKQAITYPE_64BITONLYCAPS` (47): this adapter is not 64-bit-only, so the
        // caps query is refused with STATUS_NOT_SUPPORTED — identical to the generic
        // arm's behavior, but named and documented so the refusal is explicit rather
        // than a silent fallthrough [D crash-10e.md: "QaiErr type 47 (64BITONLYCAPS)"
        // — a legitimate caps-query refusal, not a crash trigger] [WDK d3dkmddi.h].
        Some(QueryAdapterInfoType::Wddm64BitOnlyCaps) => NtStatus::NOT_SUPPORTED.raw(),
        _ => NtStatus::NOT_SUPPORTED.raw(),
    };
    if status != 0 && q.r#type != 37 {
        klog::record(
            b"QaiErr",
            u64::from(q.r#type),
            u64::from(q.output_data_size),
            u64::from(status as u32),
            0,
        );
    }
    if q.r#type != 24 && q.r#type != 25 {
        let _ = (
            b"QAI",
            u64::from(q.r#type),
            u64::from(q.input_data_size),
            u64::from(q.output_data_size),
            u64::from(status as u32),
        );
    }
    #[cfg(not(test))]
    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] QueryAdapterInfo(type=%u, out=%u) -> 0x%08x\n"
                .as_ptr()
                .cast(),
            q.r#type,
            q.output_data_size,
            status as u32,
        );
    }
    status
}

unsafe extern "system" fn dxgk_ddi_create_device(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgCreateDevice,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::NO_MEMORY.raw();
    }
    let adapter = miniport_device_context.cast::<WddmAdapterContext>();
    let ctx = unsafe { &mut *adapter };
    let arg = unsafe { &mut *args };
    // 14187d8da clears only the device on rejection. Once past admission
    // 141921091-099 clears both handles on factory failure.
    if !ctx.access.device() {
        arg.h_device = core::ptr::null_mut();
        return NtStatus::NO_MEMORY.raw();
    }
    let owner = arg.h_kmd_process;
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmDeviceWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if !raw.is_null() {
        let handle = {
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            let process = if owner.is_null() {
                Some(0)
            } else {
                ctx.wddm_state.process_owner(owner as usize)
            };
            process.and_then(|process| {
                ctx.wddm_state
                    .create_device_for_process(arg.flags, process)
                    .ok()
            })
        };
        if let Some(handle) = handle {
            unsafe {
                raw.cast::<WddmDeviceWrapper>().write(WddmDeviceWrapper {
                    adapter,
                    handle,
                    opens: allocation::Device::new(arg.flags),
                });
                allocation::add_device(raw.cast())
            };
            arg.h_device = raw;
            arg.h_kmd_process = owner;
            klog::record(b"CreateDev", u64::from(handle), u64::from(arg.flags), 0, 0);
            return NtStatus::SUCCESS.raw();
        }
        unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
    }
    arg.h_device = core::ptr::null_mut();
    arg.h_kmd_process = core::ptr::null_mut();
    NtStatus::NO_MEMORY.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_device(h_device: Pvoid) -> NtStatusRaw {
    if h_device.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let d = h_device.cast::<WddmDeviceWrapper>();
    unsafe {
        let adapter = (*d).adapter;
        if adapter.is_null() || !allocation::remove_device(d) {
            return NtStatus::SUCCESS.raw();
        }
        let _guard = (*adapter).state_lock.lock_raise_to_dpc();
        let _ = (*adapter).wddm_state.destroy_device((*d).handle);
    }
    unsafe { ExFreePoolWithTag(h_device, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

// 14187d038-0d6 and 141882c78. The allocation DDIs have a smaller
// set of permitted failure statuses than the escape dispatcher.
fn allocation_status(status: NtStatus) -> NtStatus {
    if status.is_success()
        || matches!(
            status,
            NtStatus::NO_MEMORY | NtStatus::INVALID_PARAMETER | NtStatus::GRAPHICS_DRIVER_MISMATCH
        )
    {
        status
    } else {
        NtStatus::INVALID_PARAMETER
    }
}

unsafe extern "system" fn dxgk_ddi_create_allocation(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let adapter_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    let ctx = unsafe { &mut *adapter_ptr };
    let arg = unsafe { &mut *args.cast::<DxgkArgCreateAllocation>() };
    if !ctx.access.running() {
        arg.h_resource = core::ptr::null_mut();
        return NtStatus::NO_MEMORY.raw();
    }
    if arg.num_allocations == 0 || arg.p_allocation_info.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let count = arg.num_allocations as usize;
    let infos = unsafe { core::slice::from_raw_parts_mut(arg.p_allocation_info, count) };
    let first = nv_win_core::wddm_state::create_allocation_batch(
        ctx,
        infos,
        |ctx, info| unsafe { create_allocation_record(ctx, info) },
        |ctx, info| {
            // Clear the output before dropping its backing state. No other
            // hAllocation in the caller's array belongs to this attempt.
            let raw = core::mem::replace(&mut info.h_allocation, core::ptr::null_mut());
            // Leave published scalar fields intact but never expose
            // the address of a usage hint after freeing the allocation.
            info.p_allocation_usage_hint = core::ptr::null_mut();
            unsafe { release_allocation_record(ctx, raw) };
        },
    );
    match first {
        // 14187d170 writes the resource only on admission failure.
        Ok(_) => {}
        Err(status) => return allocation_status(status).raw(),
    }
    NtStatus::SUCCESS.raw()
}

/// The private buffer in info must be valid for the lifetime of this DDI.
unsafe fn create_allocation_record(
    ctx: &mut WddmAdapterContext,
    info: &mut DxgkAllocationInfo,
) -> Result<u32, NtStatus> {
    let adapter_ptr = core::ptr::from_mut(ctx);
    use nv_win_core::wddm_state::AllocationInput;
    if info.p_private_driver_data.is_null()
        || info.private_driver_data_size as usize != AllocationInput::PRIVATE_BYTES
    {
        return Err(NtStatus::INVALID_PARAMETER);
    }
    // SAFETY: VidMm supplies this writable private buffer for the full
    // callback. The fixed size was validated before making a reference.
    let pdata = unsafe {
        &mut *info
            .p_private_driver_data
            .cast::<[u8; AllocationInput::PRIVATE_BYTES]>()
    };
    let input = AllocationInput::decode_for(
        pdata,
        nv_win_core::wddm_state::allocation::access::Versions {
            major: ctx.platform.os.major,
            build: ctx.platform.os.build,
            provider: ctx.model.provider(),
        },
    )?;
    let policy = &input.policy;
    let placement = policy.placement;
    let aperture = nv_win_core::rmapi::coherent_aperture_bytes(
        ctx.adapter.identity,
        ctx.rm_server.system_memory_bytes,
    );
    if !placement.fits(
        input.size,
        segments::local_bytes_for(ctx.adapter.identity, ctx.adapter.bar1.size),
        segments::aperture_bytes(aperture),
    ) {
        return Err(NtStatus::NO_MEMORY);
    }
    // Acquire wrapper storage before registering state. Pool operations
    // must stay outside the adapter state lock.
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<allocation::Backing>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        return Err(NtStatus::NO_MEMORY);
    }
    let entry = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state.create_allocation(&WddmAllocationDesc {
            device_handle: 0,
            size: input.size,
            alignment: policy.alignment,
            prefer_vram: placement.preferred & 31 == segments::LOCAL,
            width: input.width,
            height: input.height,
            pitch: input.pitch,
            format: input.format,
        })
    };
    let entry = match entry {
        Ok(value) => value,
        Err(e) => {
            unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
            klog::record(
                b"CrAlErr",
                input.size,
                u64::from(placement.preferred),
                u64::from(e.0),
                0,
            );
            return Err(NtStatus::from_nv_status(e));
        }
    };
    // 1418d5291 starts publication with a clean 0x58-byte entry.
    // Do not clear the pointer or any outputs on an earlier failure.
    *info = unsafe { core::mem::zeroed() };
    info.alignment = policy.alignment;
    info.size = input.size as usize;
    info.preferred_segment = placement.preferred;
    info.supported_read_segment_set = placement.read;
    info.supported_write_segment_set = placement.write;
    info.eviction_segment_set = placement.eviction;
    info.flags = policy.flags;
    info.h_allocation = raw;
    // SAFETY: the nonpaged wrapper remains live until DestroyAllocation.
    info.p_allocation_usage_hint =
        unsafe { core::ptr::addr_of_mut!((*raw.cast::<allocation::Backing>()).usage_hint).cast() };
    info.allocation_priority = input.priority;
    unsafe {
        allocation::register(adapter_ptr, raw.cast(), entry, input, pdata);
    }
    Ok(entry.handle)
}

unsafe fn release_allocation_record(ctx: *mut WddmAdapterContext, h_alloc: Pvoid) {
    unsafe { allocation::retire(ctx, h_alloc) }
}

unsafe extern "system" fn dxgk_ddi_destroy_allocation(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgDestroyAllocation>() };
    if arg.num_allocations > 0 && !arg.p_allocation_list.is_null() {
        let list = unsafe {
            core::slice::from_raw_parts(arg.p_allocation_list, arg.num_allocations as usize)
        };
        for &h_alloc in list {
            if !h_alloc.is_null() {
                unsafe { release_allocation_record(ctx, h_alloc) };
            }
        }
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_describe_allocation(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if !miniport_device_context.is_null() && !args.is_null() {
        unsafe { allocation::describe(miniport_device_context.cast(), &mut *args.cast()) };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_open_allocation(h_device: Pvoid, args: Pvoid) -> NtStatusRaw {
    if h_device.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    match unsafe { allocation::open(h_device.cast(), args.cast()) } {
        Ok(()) => NtStatus::SUCCESS.raw(),
        Err(e) => allocation_status(e).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_render(h_context: Pvoid, args: Pvoid) -> NtStatusRaw {
    if h_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    NtStatus::SUCCESS.raw()
}

/// Why a `DXGKARG_PRESENT` is not taken as a direct flip. Each reason maps to a
/// stable code for the rate-limited `PrsRej` klog and the phase-F tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentReject {
    NotFlip,
    Blt,
    ColorFill,
    ColorKey,
    Transform,
    Stereo,
    MultiPlaneOverlay,
    Redirected,
    DmaBufferPresent,
    NoAllocationList,
    NoSource,
    HasDestination,
    SubRects,
    PartialRect,
    NoPrePatchInfo,
}

impl PresentReject {
    const fn code(self) -> u64 {
        match self {
            Self::NotFlip => 1,
            Self::Blt => 2,
            Self::ColorFill => 3,
            Self::ColorKey => 4,
            Self::Transform => 5,
            Self::Stereo => 6,
            Self::MultiPlaneOverlay => 7,
            Self::Redirected => 8,
            Self::DmaBufferPresent => 9,
            Self::NoAllocationList => 10,
            Self::NoSource => 11,
            Self::HasDestination => 12,
            Self::SubRects => 13,
            Self::PartialRect => 14,
            Self::NoPrePatchInfo => 15,
        }
    }
}

/// Parsed direct-flip plan: the source element's segment + scanout address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PresentFlipPlan {
    segment: u32,
    address: u64,
}

/// Parses `DXGKARG_PRESENT` for the direct-flip fast path (phase F). Pure
/// function — the caller supplies the allocation-list elements and the head's
/// current mode. Accepts only a **full-source flip**:
/// - `Flags.Flip` set and no Blt/ColorFill/color-key/transform/stereo/MPO/
///   redirected bits,
/// - `pDmaBuffer == NULL` — the MMIO/independent-flip contract (advertised via
///   `FlipCaps` `FlipOnVSyncMmIo`/`DdiPresentForIFlip`): the WDK
///   `DxgkDdiPresent` remarks state that in this case the miniport programs the
///   flip hardware directly. Classic DMA-buffer presents would require
///   generating hardware commands plus a patch-location list into `pDmaBuffer`,
///   which is not implemented — those are rejected honestly instead of silently
///   succeeding without presenting,
/// - source element present, destination element NULL (flip semantics per the
///   WDK doc), no sub-rects, rects empty or covering the whole head mode,
/// - pre-patch info present (`SegmentId != 0` and a nonzero address — WDK
///   `DxgkDdiPresent` remarks).
fn parse_present_flip(
    arg: &DxgkArgPresent,
    entries: &[DxgkAllocationList],
    mode: DisplayMode,
) -> Result<PresentFlipPlan, PresentReject> {
    let flags = arg.flags.value;
    if flags & DXGK_PRESENT_FLAG_FLIP == 0 {
        return Err(PresentReject::NotFlip);
    }
    if flags & DXGK_PRESENT_FLAG_BLT != 0 {
        return Err(PresentReject::Blt);
    }
    if flags & DXGK_PRESENT_FLAG_COLOR_FILL != 0 {
        return Err(PresentReject::ColorFill);
    }
    if flags & (DXGK_PRESENT_FLAG_SRC_COLOR_KEY | DXGK_PRESENT_FLAG_DST_COLOR_KEY) != 0 {
        return Err(PresentReject::ColorKey);
    }
    if flags & (DXGK_PRESENT_FLAG_LINEAR_TO_SRGB | DXGK_PRESENT_FLAG_ROTATE) != 0 {
        return Err(PresentReject::Transform);
    }
    if flags
        & (DXGK_PRESENT_FLAG_FLIP_STEREO
            | DXGK_PRESENT_FLAG_FLIP_STEREO_TEMPORARY_MONO
            | DXGK_PRESENT_FLAG_FLIP_STEREO_PREFER_RIGHT
            | DXGK_PRESENT_FLAG_BLT_STEREO_USE_RIGHT)
        != 0
    {
        return Err(PresentReject::Stereo);
    }
    if flags & DXGK_PRESENT_FLAG_FLIP_WITH_MULTIPLANE_OVERLAY != 0 {
        return Err(PresentReject::MultiPlaneOverlay);
    }
    if flags & DXGK_PRESENT_FLAG_REDIRECTED_FLIP != 0 {
        return Err(PresentReject::Redirected);
    }
    if arg.p_dma_buffer != 0 {
        return Err(PresentReject::DmaBufferPresent);
    }
    if entries.len() <= DXGK_PRESENT_DESTINATION_INDEX {
        return Err(PresentReject::NoAllocationList);
    }
    let src = entries[DXGK_PRESENT_SOURCE_INDEX];
    if src.h_device_specific_allocation == 0 {
        return Err(PresentReject::NoSource);
    }
    if entries[DXGK_PRESENT_DESTINATION_INDEX].h_device_specific_allocation != 0 {
        return Err(PresentReject::HasDestination);
    }
    if arg.sub_rect_cnt != 0 {
        return Err(PresentReject::SubRects);
    }
    // Full-source flip: rects are either all-zero or cover the whole head mode.
    let rect_is_full = |r: &nv_win_abi::wddm::Rect| {
        (r.left == 0 && r.top == 0 && r.right == 0 && r.bottom == 0)
            || (r.left == 0
                && r.top == 0
                && r.right == mode.width as i32
                && r.bottom == mode.height as i32)
    };
    if !rect_is_full(&arg.src_rect) || !rect_is_full(&arg.dst_rect) {
        return Err(PresentReject::PartialRect);
    }
    if src.segment_id() == 0 || src.address == 0 {
        return Err(PresentReject::NoPrePatchInfo);
    }
    Ok(PresentFlipPlan {
        segment: src.segment_id(),
        address: src.address,
    })
}

/// Shared `DxgkDdiPresent` / `DxgkDdiPresentToHwQueue` body (phase F).
///
/// Takes the direct-flip fast path through the existing DIRQL-safe window-flip
/// primitive (`disp_flip`) and enqueues a flip-completion record that the
/// vblank DPC retires. Every other present shape is rejected with
/// `STATUS_NOT_SUPPORTED` plus a rate-limited `PrsRej` klog — never a silent
/// success without presenting. `origin` is 0 for `Present`, 1 for
/// `PresentToHwQueue` (klog tag selection only).
///
/// # Safety
/// `adapter` must be a live `WddmAdapterContext` and `args` a valid
/// `DXGKARG_PRESENT` for the duration of the call (dxgkrnl contract).
unsafe fn present_common(
    adapter: *mut WddmAdapterContext,
    args: Pvoid,
    origin: u32,
) -> NtStatusRaw {
    use nv_win_core::gpu::display::nvdisp_pushbuf::DRM_FORMAT_XRGB8888;
    let tag: &[u8] = if origin == 0 { b"Pres" } else { b"PrsHwQ" };
    let ctx = unsafe { &mut *adapter };
    let arg = unsafe { &*args.cast::<DxgkArgPresent>() };
    static PRES_LOG: AtomicU32 = AtomicU32::new(0);
    if PRES_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
        klog::record(
            tag,
            arg.p_dma_buffer,
            u64::from(arg.flags.value),
            arg.p_allocation_list,
            u64::from(arg.dma_size),
        );
    }
    // `DXGKARG_PRESENT` carries no VidPnSourceId; route to the first modeled
    // path's source (single-active-path assumption [D] — multi-source routing
    // needs the dxgkrnl-owned VidPn interface, whose layout is unpinned).
    let head = if ctx.vidpn.path_count > 0 {
        ctx.vidpn.paths[0].source_id
    } else {
        0
    };
    let mode = ctx
        .display
        .heads
        .get(head as usize)
        .map(|h| h.mode)
        .unwrap_or(DisplayMode::UHD_4K_60);
    let entries: &[DxgkAllocationList] = if arg.p_allocation_list == 0 {
        &[]
    } else {
        // SAFETY: dxgkrnl owns the list for the duration of the call; present
        // allocation lists carry elements 0..=2 (NULL, source, destination)
        // [A: WDK DXGKARG_PRESENT doc].
        unsafe {
            core::slice::from_raw_parts(
                arg.p_allocation_list as *const DxgkAllocationList,
                DXGK_PRESENT_ALLOCATION_LIST_ELEMENTS,
            )
        }
    };
    let plan = match parse_present_flip(arg, entries, mode) {
        Ok(plan) => plan,
        Err(reason) => {
            static REJECT_LOG: AtomicU32 = AtomicU32::new(0);
            if REJECT_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                let src_handle = entries
                    .get(DXGK_PRESENT_SOURCE_INDEX)
                    .map_or(0, |e| e.h_device_specific_allocation);
                klog::record(
                    b"PrsRej",
                    reason.code(),
                    u64::from(arg.flags.value),
                    src_handle,
                    u64::from(origin),
                );
            }
            return NtStatus::NOT_SUPPORTED.raw();
        }
    };
    // Surface geometry comes from the head's current mode (XRGB8888 primary).
    // [D] Reading per-allocation geometry needs a handle->surface resolver in
    // `dxgk/allocation.rs` (production handles are `allocation::Backing*` /
    // `allocation::Opening*`, not the legacy `WddmAllocationWrapper`); that
    // resolver is a documented follow-up. The full-source acceptance check
    // above keeps head-mode geometry consistent for the accepted case.
    let (fourcc, pitch, w, h) = (
        DRM_FORMAT_XRGB8888,
        mode.width.saturating_mul(4),
        mode.width,
        mode.height,
    );
    // Enqueue + program the flip while holding `state_lock`, so the vblank DPC
    // cannot retire the record before the flip is programmed. Lock order
    // state_lock -> disp-channel lock (same order as SetVidPnSourceVisibility).
    let ctx_ptr = core::ptr::from_mut(ctx);
    unsafe {
        let _guard = (*ctx_ptr).state_lock.lock_raise_to_dpc();
        let Some(seq) = (*ctx_ptr)
            .present_flips
            .push(head, plan.address, plan.segment)
        else {
            static QFULL_LOG: AtomicU32 = AtomicU32::new(0);
            if QFULL_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                klog::record(
                    b"PrsQFul",
                    u64::from(head),
                    plan.address,
                    u64::from(plan.segment),
                    0,
                );
            }
            return NtStatus::NOT_SUPPORTED.raw();
        };
        let st = disp_flip(
            &mut *ctx_ptr,
            head,
            plan.segment,
            plan.address,
            fourcc,
            pitch,
            w,
            h,
            1,
        );
        if st != NtStatus::SUCCESS {
            (*ctx_ptr).present_flips.rollback(seq);
            return st.raw();
        }
        static FLIP_LOG: AtomicU32 = AtomicU32::new(0);
        if FLIP_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            klog::record(
                b"PrsFlip",
                seq,
                plan.address,
                u64::from(plan.segment),
                u64::from(head),
            );
        }
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_present(h_context: Pvoid, args: Pvoid) -> NtStatusRaw {
    // Stock nvlddmkm.sys 0x14188357c: h_context may be NULL when SupportContextlessPresent == 1.
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    if h_context.is_null() {
        // Contextless present. SupportContextlessPresent is NOT advertised
        // (MiscCaps bit 0x1 clear in rmapi/mod.rs
        // `fill_driver_caps_for_model` — the 0x10E lesson: never advertise
        // what you cannot serve), so dxgkrnl always passes a valid context
        // [A]. This check is defense-in-depth for any NULL-context call
        // anyway: DXGKARG_PRESENT carries no adapter handle or VidPnSourceId
        // and no global adapter route from a NULL context exists in this
        // driver [A] — fail honestly instead of silently succeeding without
        // presenting [D]. Pinned by
        // phase_f_present_tests::phase_f_contextless_present_cap_honesty.
        static CTX0_LOG: AtomicU32 = AtomicU32::new(0);
        if CTX0_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            klog::record(b"PresCtx0", 0, 0, 0, 0);
        }
        return NtStatus::NOT_SUPPORTED.raw();
    }
    // h_context is the WddmContextWrapper published by DxgkDdiCreateContext.
    let adapter = unsafe { (*h_context.cast::<WddmContextWrapper>()).adapter };
    if adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { present_common(adapter, args, 0) }
}

unsafe extern "system" fn dxgk_ddi_present_to_hw_queue(
    h_hw_queue: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if h_hw_queue.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // PresentToHwQueue takes the same `DXGKARG_PRESENT` (abi alias) and aliases
    // the same direct-flip logic [D]. Honesty note (0x10E lesson, cf.
    // SupportContextlessPresent): the queue handle is used ONLY to resolve and
    // validate the adapter — this is NOT per-queue present routing. Honored:
    // the present is really performed (direct flip to the first active VidPn
    // path's head, vblank-retired completion) and never silently succeeds
    // without presenting. NOT honored [A]: ordering of the flip against work
    // submitted to this specific hardware queue (no queue-fence wait) and
    // queue-specific target selection — DXGKARG_PRESENT carries no
    // VidPnSourceId and the head is the first modeled path [D]. Per-queue
    // routing stays a later milestone; do not claim it in caps or docs until
    // it exists. Pinned by
    // phase_f_present_tests::phase_f_present_to_hw_queue_aliases_direct_flip.
    let adapter = unsafe { (*h_hw_queue.cast::<WddmHwQueueWrapper>()).adapter };
    if adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { present_common(adapter, args, 1) }
}

unsafe extern "system" fn dxgk_ddi_create_process(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgCreateProcess,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let adapter = miniport_device_context.cast::<WddmAdapterContext>();
    let version = unsafe { (*adapter).model.adapter() };
    let arg = unsafe { &mut *args };
    arg.h_kmd_process = core::ptr::null_mut();
    let os = arg.h_dxgk_process as u64;
    let flags = arg.flags;
    let (cached, family, reserve, device, extra) = {
        let ctx = unsafe { &mut *adapter };
        if let Err(status) = ctx.access.process(version, flags, !arg.vm_worker.is_null()) {
            return status.raw();
        }
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let cached = match ctx.wddm_state.cached_process(flags) {
            Ok(cached) => cached,
            Err(status) => return status.raw(),
        };
        (
            cached,
            ctx.adapter
                .identity
                .map_or(ArchFamily::Blackwell2, |id| id.arch_family),
            ctx.reserve_range,
            ctx.dxgk_interface.device_handle,
            ctx.reservation_extra,
        )
    };
    let mut pending = if let Some(pending) = cached {
        pending
    } else {
        let raw = unsafe {
            ExAllocatePool2(
                POOL_FLAG_NON_PAGED,
                size_of::<WddmProcessWrapper>(),
                NVWIN_POOL_TAG,
            )
        };
        if raw.is_null() {
            return NtStatus::NO_MEMORY.raw();
        }
        let result = {
            let ctx = unsafe { &mut *adapter };
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            ctx.wddm_state
                .prepare_process(family, raw as usize, os, flags)
        };
        match result {
            Ok(pending) => {
                unsafe {
                    raw.cast::<WddmProcessWrapper>().write(WddmProcessWrapper {
                        adapter,
                        handle: pending.handle(),
                    })
                };
                pending
            }
            Err(status) => {
                unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
                return status.raw();
            }
        }
    };

    // WDK restricts this callback to process creation at PASSIVE_LEVEL.
    // Keep the pinned process, no adapter borrow or lock across the call.
    let result = pending.reserve(version, flags, extra, |request| match reserve {
        Some(callback) => NtStatus(unsafe { callback(device, request) }),
        None => NtStatus::NOT_SUPPORTED,
    });
    let handle = pending.handle();
    let publication = {
        let ctx = unsafe { &mut *adapter };
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state
            .finish_process(pending, os, result == NtStatus::SUCCESS)
    };
    match publication {
        Publication::Published(token) => {
            unsafe { (*args).h_kmd_process = token as Pvoid };
            klog::record(b"CreateProc", u64::from(handle), 0, 0, 0);
            NtStatus::SUCCESS.raw()
        }
        Publication::Release(token) => {
            unsafe { ExFreePoolWithTag(token as Pvoid, NVWIN_POOL_TAG) };
            NtStatus::NO_MEMORY.raw()
        }
        Publication::Retained => NtStatus::NO_MEMORY.raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_destroy_process(
    miniport_device_context: Pvoid,
    h_kmd_process: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null()
        || h_kmd_process.is_null()
        || h_kmd_process as u32 == 0xdead_cafe
    {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let result = {
        let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state.release_process(h_kmd_process as usize)
    };
    match result {
        Ok(Publication::Release(token)) => unsafe {
            ExFreePoolWithTag(token as Pvoid, NVWIN_POOL_TAG)
        },
        Ok(_) => {}
        Err(status) => return status.raw(),
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_root_page_table_size(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgGetRootPageTableSize,
) -> usize {
    if miniport_device_context.is_null() || args.is_null() {
        // The wrapper initializes its size output to zero. Do not read a
        // missing argument for diagnostics.
        return 0;
    }
    // WDK DXGKARG_GETROOTPAGETABLESIZE is in/out at PASSIVE_LEVEL.
    let arg = unsafe { &mut *args };
    let requested = arg.number_of_pte;
    let bytes = nv_win_core::mmu::root_table_bytes(&mut arg.number_of_pte);
    klog::record(
        b"RootPtSz",
        bytes as u64,
        u64::from(requested),
        u64::from(arg.number_of_pte),
        u64::from(arg.physical_adapter_index),
    );
    bytes
}

// All-zero storage is valid in the adapter's nonpaged allocation.
struct SchedulerLane {
    tracked: AtomicBool,
    submitted: AtomicU32,
    completed: AtomicU32,
    queued: AtomicU32,
    preemption: Preemption,
}

impl SchedulerLane {
    const fn new() -> Self {
        Self {
            tracked: AtomicBool::new(false),
            submitted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            queued: AtomicU32::new(0),
            preemption: Preemption::new(0),
        }
    }

    fn drained(&self, completed: u32) -> bool {
        preempt_ready(
            self.submitted.load(Ordering::Acquire),
            completed,
            self.queued.load(Ordering::Acquire) != 0 || self.tracked.load(Ordering::Acquire),
        )
    }
}

struct SyncNotifyCtx<'a> {
    dpc: &'a scheduler::dpc::Delivery,
    dxgk_interface: &'a DxgkInterface,
    lane: &'a SchedulerLane,
    data: DxgkArgCbNotifyInterruptData,
}

unsafe extern "system" fn sync_notify_preemption(context: Pvoid) -> u8 {
    if context.is_null() {
        return 0;
    }
    // The synchronous caller owns the stack packet and the adapter stays
    // resident until the callback returns. No spinlock at DIRQL.
    let s = unsafe { &mut *context.cast::<SyncNotifyCtx<'_>>() };
    let iface = s.dxgk_interface;
    let (Some(notify), Some(queue)) = (iface.dxgk_cb_notify_interrupt, iface.dxgk_cb_queue_dpc)
    else {
        return 0;
    };
    let lane = s.lane;
    let fence = s.data.submission_fence_id;
    let completed = lane.completed.load(Ordering::Acquire);
    if s.data.interrupt_type != 2 {
        return 0;
    }
    // 140e2e932..985 rechecks the lane after synchronization.
    let Some(ack) = lane.preemption.confirm(
        Observation::Synchronized,
        fence,
        lane.drained(completed),
        completed,
        None,
    ) else {
        return 0;
    };
    s.data.node_ordinal = ack.completed;
    // 140e260e0 then 140e25130. QueueDpc can find an existing DPC.
    unsafe {
        notify(iface.device_handle, &mut s.data);
        s.dpc.published();
        queue(iface.device_handle);
    }
    1
}

#[inline(never)]
unsafe fn synchronize_preemption(
    ctx: &WddmAdapterContext,
    lane: &SchedulerLane,
    data: DxgkArgCbNotifyInterruptData,
) -> bool {
    let Some(sync) = ctx.dxgk_interface.dxgk_cb_synchronize_execution else {
        return false;
    };
    let mut payload = SyncNotifyCtx {
        dpc: &ctx.dpc,
        dxgk_interface: &ctx.dxgk_interface,
        lane,
        data,
    };
    let mut ret = 0u8;
    let status = unsafe {
        sync(
            ctx.dxgk_interface.device_handle,
            sync_notify_preemption,
            core::ptr::from_mut(&mut payload).cast(),
            0,
            &mut ret,
        )
    };
    status >= 0 && ret != 0
}

/// P1a: wake the completion poller after new work became visible to it
/// (submit/preempt enqueue into the shared FIFO, or a direct hardware
/// issue). `KeSetEvent` with `Wait = FALSE` is legal at or below
/// `DISPATCH_LEVEL` (WDK `KeSetEvent` IRQL contract), so this is safe at
/// every call site, including inside `state_lock` (raised to
/// `DISPATCH_LEVEL`) and on the direct-issue path. Auto-reset semantics
/// mean repeated signals while the poller is awake collapse into a single
/// pending wakeup — the poller re-scans everything on each wake, so no
/// enqueue is ever missed.
#[inline(always)]
fn signal_poller_wakeup(ctx: &WddmAdapterContext) {
    unsafe { KeSetEvent(core::ptr::addr_of!(ctx.poller_event).cast_mut(), 0, 0) };
}

/// P0.1: stamp the enqueue time into a FIFO slot when the perf sample gate
/// fires (0 = not sampled). Called before the tail publish so the consumer
/// never observes an unstamped slot; consumed at dispatch by
/// `record_dispatch_perf`.
#[inline(always)]
fn stamp_enqueue_perf(slot: &PendingD3dSub) {
    let ts = if klog::perf::sample_gate() {
        klog::perf::now_ticks()
    } else {
        0
    };
    slot.enqueued_at.store(ts, Ordering::Relaxed);
}

/// P0.1: consume a stamped enqueue timestamp at dispatch (poller pickup of
/// the slot) and record `enqueue_to_dispatch_us`. No-op for unstamped slots.
#[inline(always)]
fn record_dispatch_perf(item: &PendingD3dSub) {
    let t0 = item.enqueued_at.swap(0, Ordering::Relaxed);
    if t0 != 0 {
        let dt = klog::perf::now_ticks().saturating_sub(t0);
        klog::perf::add_latency(klog::perf::ENQUEUE_TO_DISPATCH_US, dt / 10);
    }
}

/// P0.1 (poller completion-observation site): consume a pending doorbell
/// stamp into `doorbell_to_complete_us` and publish the observation time for
/// the `notify_latency_us` handoff. Costs one relaxed load when no doorbell
/// stamp is pending (the common case at the default 1/1000 sampling).
#[inline(always)]
fn observe_completion_perf(ch: &crate::hw_exec::HwChannel) {
    let t_db = ch.last_doorbell_at.load(Ordering::Relaxed);
    if t_db == 0 {
        return;
    }
    let t_obs = klog::perf::now_ticks();
    ch.last_doorbell_at.store(0, Ordering::Relaxed);
    klog::perf::add_latency(
        klog::perf::DOORBELL_TO_COMPLETE_US,
        t_obs.saturating_sub(t_db) / 10,
    );
    ch.last_observed_at.store(t_obs, Ordering::Relaxed);
}

/// P0.1 (`retire_submissions`): consume a channel's pending observation
/// timestamp into `newest` for the notify-latency handoff to the DIRQL
/// completion window.
#[inline(always)]
fn consume_observation_perf(ch: &crate::hw_exec::HwChannel, newest: &mut u64) {
    let t = ch.last_observed_at.swap(0, Ordering::Relaxed);
    if t > *newest {
        *newest = t;
    }
}

/// P1a: idle wait for the poller. Sleeps on `poller_event` with the same
/// bounded 1 ms relative timeout the previous `KeDelayExecutionThread`
/// idle sleep used, so the poller still polls periodically even if a
/// wakeup signal were ever missed (timeout fallback). A non-zero timeout
/// requires IRQL <= APC_LEVEL (WDK `KeWaitForSingleObject`); the poller is
/// a dedicated PASSIVE_LEVEL system thread, so this holds. Returns the raw
/// wait status (`STATUS_SUCCESS` when a signal woke it, `STATUS_TIMEOUT`
/// when the bounded fallback expired).
#[inline(never)]
unsafe fn poller_idle_wait(ctx: &WddmAdapterContext) -> NtStatusRaw {
    // Relative negative value in 100 ns units: -10_000 = 1 ms.
    let interval: i64 = -10_000;
    unsafe {
        KeWaitForSingleObject(
            core::ptr::addr_of!(ctx.poller_event).cast_mut().cast(),
            0, // WaitReason: Executive
            0, // WaitMode: KernelMode
            0, // Alertable: FALSE
            &interval,
        )
    }
}

/// Dedicated PASSIVE_LEVEL kernel thread that polls asynchronous GPU channel semaphores
/// and notifies `dxgkrnl` via `DxgkCbNotifyInterrupt(DXGK_INTERRUPT_DMA_COMPLETED)` as soon
/// as hardware completes each submission. Keeps `DxgkDdiSubmitCommandVirtual` non-blocking
/// so `GR0` and `COPY0` can pipeline concurrently without deadlocking `dxgmms2`.
unsafe extern "system" fn hw_completion_poller(start_ctx: Pvoid) {
    if start_ctx.is_null() {
        unsafe { PsTerminateSystemThread(0) };
        return;
    }
    let ctx = unsafe { &mut *(start_ctx.cast::<WddmAdapterContext>()) };
    while ctx.poller_stop.load(Ordering::Acquire) == 0 {
        let mut any_pending = false;
        if !ctx.hw_exec.is_null() {
            let hw = unsafe { &*ctx.hw_exec };
            hw.poller_epoch.fetch_add(1, Ordering::AcqRel);
            let now_us = unsafe { KeQueryUnbiasedInterruptTime() / 10 };
            for ch in hw.channels.iter() {
                let sem_va = ch.sem_cpu_va.load(Ordering::Acquire);
                if sem_va == 0 {
                    continue;
                }
                let sub = ch.submitted_fence.load(Ordering::Acquire);
                let not = ch.notified_fence.load(Ordering::Acquire);
                if sub != not && sub.wrapping_sub(not) < 0x8000_0000 {
                    any_pending = true;
                    let cur = unsafe { core::ptr::read_volatile(sem_va as *const u64) } as u32;
                    let mut done = if cur.wrapping_sub(sub) < 0x8000_0000 {
                        sub
                    } else {
                        cur
                    };
                    // Compute the true TSG-wide completed fence: if any sibling is still behind its
                    // own latest `target_s`, cap `done` at `min(done, cs)` instead of blocking ALL
                    // completion notifications until the entire pipeline drains (which otherwise
                    // starves VidSch under continuous D3D12 pipelining and causes false TDRs!).
                    let mut s = 0usize;
                    while s < ch.siblings.len() {
                        let target_s = ch.siblings[s].submitted_fence.load(Ordering::Acquire);
                        if target_s != 0 {
                            let sv = ch.siblings[s].sem_cpu_va.load(Ordering::Acquire);
                            if sv == 0 {
                                // No observation is available for this live
                                // sibling. Keep the last confirmed value.
                                done = not;
                                break;
                            } else {
                                let cs =
                                    unsafe { core::ptr::read_volatile(sv as *const u64) } as u32;
                                if cs.wrapping_sub(target_s) >= 0x8000_0000 {
                                    // Sibling is still behind target_s: cap done at cs if cs < done.
                                    if done.wrapping_sub(cs) < 0x8000_0000 {
                                        done = cs;
                                    }
                                }
                            }
                        }
                        s += 1;
                    }
                    if done != not && done.wrapping_sub(not) < 0x8000_0000 {
                        if ch
                            .notified_fence
                            .compare_exchange(not, done, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            // P0.1: completion observed — consume a pending
                            // doorbell stamp and publish the observation time.
                            observe_completion_perf(ch);
                            ch.pending_since_us.store(now_us, Ordering::Release);
                            ch.hung_logged.store(0, Ordering::Release);
                            if done == sub {
                                ch.stall_fence.store(0, Ordering::Release);
                            }
                        }
                    } else {
                        let since = ch.pending_since_us.load(Ordering::Acquire);
                        if now_us.saturating_sub(since) > 500_000
                            && ch.hung_logged.swap(1, Ordering::AcqRel) == 0
                        {
                            klog::record(
                                b"HwHung",
                                u64::from(ch.node_ordinal),
                                u64::from(sub),
                                u64::from(cur),
                                u64::from(ch.stall_fence.load(Ordering::Acquire)),
                            );
                            klog::record_u64x2(
                                b"HwSgp",
                                ch.stall_gp0.load(Ordering::Acquire),
                                ch.stall_gp1.load(Ordering::Acquire),
                            );
                            klog::record_u64x2(
                                b"HwHgp0",
                                ch.last_gp0.load(Ordering::Acquire),
                                ch.last_gp1.load(Ordering::Acquire),
                            );
                            klog::record_u64x2(
                                b"HwHgp1",
                                ch.last_gp2.load(Ordering::Acquire),
                                ch.pb0_ring_base
                                    | (u64::from(ch.stall_gp_count.load(Ordering::Acquire)) << 48),
                            );
                            let s0_sub = ch.siblings[0].submitted_fence.load(Ordering::Acquire);
                            let s0_va = ch.siblings[0].sem_cpu_va.load(Ordering::Acquire);
                            let s0_cur = if s0_va != 0 {
                                (unsafe { core::ptr::read_volatile(s0_va as *const u64) }) as u32
                            } else {
                                0
                            };
                            let s1_sub = ch.siblings[1].submitted_fence.load(Ordering::Acquire);
                            let s1_va = ch.siblings[1].sem_cpu_va.load(Ordering::Acquire);
                            let s1_cur = if s1_va != 0 {
                                (unsafe { core::ptr::read_volatile(s1_va as *const u64) }) as u32
                            } else {
                                0
                            };
                            klog::record(
                                b"HwHsib",
                                u64::from(s0_sub),
                                u64::from(s0_cur),
                                u64::from(s1_sub),
                                u64::from(s1_cur),
                            );
                            if let Some(ref ud) = ch.userd_dma {
                                let up = ud.as_ptr().cast::<u32>();
                                let gget = unsafe { core::ptr::read_volatile(up.add(0x88 / 4)) };
                                let gput = unsafe { core::ptr::read_volatile(up.add(0x8c / 4)) };
                                let pget = unsafe { core::ptr::read_volatile(up.add(0x44 / 4)) };
                                let pput = unsafe { core::ptr::read_volatile(up.add(0x40 / 4)) };
                                klog::record(
                                    b"HwUd",
                                    u64::from(gget),
                                    u64::from(gput),
                                    u64::from(pget),
                                    u64::from(pput),
                                );
                            }
                            klog::record(
                                b"HwGr",
                                u64::from(ctx.bar0_map.read32(0x0040_0700)),
                                u64::from(ctx.bar0_map.read32(0x0040_0108)),
                                u64::from(ctx.bar0_map.read32(0x0040_0704)),
                                u64::from(ctx.bar0_map.read32(0x0040_0708)),
                            );
                            for (oci, och) in hw.channels.iter().enumerate() {
                                if och.in_use {
                                    let osub = och.submitted_fence.load(Ordering::Acquire);
                                    let onot = och.notified_fence.load(Ordering::Acquire);
                                    if osub != onot {
                                        klog::record(
                                            b"HwCh",
                                            (oci as u64) | (u64::from(och.node_ordinal) << 16),
                                            u64::from(osub),
                                            u64::from(onot),
                                            u64::from(och.context_handle),
                                        );
                                    }
                                }
                            }
                            klog::record(
                                b"HwMmu",
                                u64::from(ctx.bar0_map.read32(0x0010_0e04)),
                                u64::from(ctx.bar0_map.read32(0x0010_0e24)),
                                u64::from(ctx.bar0_map.read32(0x0010_0e28)),
                                u64::from(ctx.bar0_map.read32(0x0010_0e2c)),
                            );
                            if !ctx.gsp_session.is_null() {
                                if let Some(_gsp_guard) = GspLockGuard::try_acquire(&ctx.gsp_lock) {
                                    unsafe {
                                        (*ctx.gsp_session).drain_async_events(&mut ctx.bar0_map)
                                    };
                                }
                            }
                        }
                    }
                }
            }
        }
        any_pending |= unsafe { service_deferred_submissions(ctx) };
        // Low-latency bounded spin (up to 50 us) when work is in flight or recently active
        // (250 ms burst window) so D3D12 multi-pass frames never hit 15.6 ms timer-tick stalls;
        // when genuinely idle, wait on the P1a enqueue event (bounded 1 ms timeout fallback)
        // instead of a pure delay-sleep.
        static LAST_ACTIVE_US: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0);
        let cur_us = unsafe { KeQueryUnbiasedInterruptTime() / 10 };
        if any_pending {
            LAST_ACTIVE_US.store(cur_us, Ordering::Relaxed);
        }
        let recently_active =
            any_pending || cur_us.saturating_sub(LAST_ACTIVE_US.load(Ordering::Relaxed)) < 250_000;
        if recently_active {
            let spin_dl = unsafe { KeQueryUnbiasedInterruptTime() }.saturating_add(100);
            while unsafe { KeQueryUnbiasedInterruptTime() } < spin_dl
                && ctx.poller_stop.load(Ordering::Acquire) == 0
                && ctx.d3d_q_head.load(Ordering::Acquire) == ctx.d3d_q_tail.load(Ordering::Acquire)
            {
                core::hint::spin_loop();
            }
        } else {
            // P1a: idle wait on the enqueue event instead of a pure
            // delay-sleep, so an enqueue wakes the poller immediately
            // instead of hitting up to 15.6 ms of Windows timer-tick
            // jitter [A]. The bounded 1 ms timeout preserves the exact
            // previous idle poll cadence as a fallback.
            unsafe { poller_idle_wait(ctx) };
        }
    }
    unsafe { PsTerminateSystemThread(0) };
}

unsafe fn start_hw_completion_poller(ctx: &mut WddmAdapterContext) {
    if !ctx.poller_thread.is_null() {
        return;
    }
    ctx.poller_stop.store(0, Ordering::Release);
    let mut th: Handle = core::ptr::null_mut();
    let st = unsafe {
        PsCreateSystemThread(
            &mut th,
            0x001F_03FF, // THREAD_ALL_ACCESS
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            hw_completion_poller,
            (ctx as *mut WddmAdapterContext).cast(),
        )
    };
    if st >= 0 && !th.is_null() {
        let mut obj: Pvoid = core::ptr::null_mut();
        let rst = unsafe {
            ObReferenceObjectByHandle(
                th,
                0x0010_0000, // SYNCHRONIZE
                core::ptr::null_mut(),
                0, // KernelMode
                &mut obj,
                core::ptr::null_mut(),
            )
        };
        let _ = unsafe { ZwClose(th) };
        if rst >= 0 && !obj.is_null() {
            ctx.poller_thread = obj;
        }
    }
}

unsafe fn stop_hw_completion_poller(ctx: &mut WddmAdapterContext) {
    if ctx.poller_thread.is_null() {
        return;
    }
    ctx.poller_stop.store(1, Ordering::Release);
    // P1a: wake the poller immediately if it is blocked in the idle
    // event wait, so stop latency does not depend on the 1 ms fallback.
    signal_poller_wakeup(ctx);
    let _ = unsafe { KeWaitForSingleObject(ctx.poller_thread, 0, 0, 0, core::ptr::null()) };
    unsafe { ObfDereferenceObject(ctx.poller_thread) };
    ctx.poller_thread = core::ptr::null_mut();
}

/// Publish and install under the same short lock used by CPU paging.
#[inline(never)]
unsafe fn install_private_root(
    state_lock: &SpinLock,
    state: &mut WddmState,
    handle: u32,
    pa: u64,
    pde: u64,
) -> Option<()> {
    let root = unsafe { crate::nt::MmMapIoSpaceEx(pa, 0x1000, crate::nt::PAGE_READWRITE) };
    if root.is_null() {
        return None;
    }
    let result = {
        let _guard = unsafe { state_lock.lock_raise_to_dpc() };
        let result = state.publish_context_root(handle, pa, pde);
        if result.is_ok() {
            unsafe {
                core::ptr::write_volatile(
                    root.cast::<u64>().add(crate::hw_exec::KMD_PD2_INDEX),
                    pde,
                )
            };
            core::sync::atomic::fence(Ordering::SeqCst);
        }
        result
    };
    unsafe { crate::nt::MmUnmapIoSpace(root, 0x1000) };
    result.ok()
}

/// Sample under state_lock while holding gsp_lock. The channel owning
/// a retiring directory must already have withdrawn its publication.
#[inline(never)]
fn retained_directories(batches: &paging::Batches<256>, tracking: &[scheduler::Tracking]) -> u64 {
    tracking.iter().fold(batches.directories(), |mask, lane| {
        mask | lane.directories()
    })
}

unsafe extern "system" fn dxgk_ddi_set_root_page_table(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetRootPageTable,
) {
    if miniport_device_context.is_null() || args.is_null() {
        return;
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let (ctx_h, node_ord) = if arg.h_context.is_null() {
        (0u32, 0u32)
    } else {
        let cw = unsafe { &*arg.h_context.cast::<WddmContextWrapper>() };
        (cw.handle, cw.node_ordinal)
    };
    let ap = segments::gmmu_aperture(arg.segment_id);
    let members = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state.gp_members(ctx_h)
    };
    klog::record(
        b"SetRootPT",
        u64::from(ctx_h),
        u64::from(arg.segment_id),
        arg.segment_offset,
        u64::from(arg.num_entries),
    );
    if ctx.hw_exec.is_null()
        || ctx.gsp_session.is_null()
        || arg.segment_offset == 0
        || ctx_h == 0
        || node_ord >= nv_win_core::wddm_state::SCHEDULER_NODES
    {
        return;
    }
    let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
    let hw = unsafe { &mut *ctx.hw_exec };
    let gsp = unsafe { &mut *ctx.gsp_session };
    // PageTableSegmentId is zero at all four levels on this adapter.
    let binding = if arg.segment_id == 0 && arg.num_entries as usize > crate::hw_exec::KMD_PD2_INDEX
    {
        let retained = {
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            retained_directories(&ctx.paging_batches, &ctx.tracking)
        };
        unsafe { hw.bind_vaspace_live(gsp, &mut ctx.bar0_map, arg.segment_offset, retained, ap) }
    } else {
        None
    };
    let ready = binding.and_then(|idx| {
        let pde = hw.private_pde(idx)?;
        unsafe {
            install_private_root(
                &ctx.state_lock,
                &mut ctx.wddm_state,
                ctx_h,
                arg.segment_offset,
                pde,
            )?
        };
        let ch = unsafe {
            hw.ensure_channel_live(gsp, &mut ctx.bar0_map, ctx_h, node_ord, idx, members)
        }?;
        let installed = hw.installed_directory(ch)?;
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state
            .publish_installed(ctx_h, installed)
            .then_some(ch)
    });
    if ready.is_none() {
        // 621.01 0x14188903d..65 marks the context on failed dispatch.
        // The void DDI must not leave an older channel eligible for work.
        if let Some(i) = hw.find_channel(ctx_h) {
            hw.channels[i].ready = false;
        }
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state.withdraw_context_root(ctx_h);
        klog::record(
            b"RootFail",
            u64::from(ctx_h),
            u64::from(node_ord),
            u64::from(members),
            u64::from(binding.is_some()),
        );
    }
}

unsafe extern "system" fn dxgk_ddi_map_cpu_host_aperture(
    miniport_device_context: Pvoid,
    args: *const DxgkArgMapCpuHostAperture,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let first_page = if arg.number_of_pages == 0 || arg.p_cpu_host_aperture_pages.is_null() {
        0
    } else {
        unsafe { *arg.p_cpu_host_aperture_pages }
    };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    NtStatus::from_nv_status(ctx.wddm_state.map_cpu_host_aperture(
        arg.h_allocation as u64,
        u64::from(first_page),
        arg.number_of_pages,
    ))
    .raw()
}

unsafe extern "system" fn dxgk_ddi_unmap_cpu_host_aperture(
    miniport_device_context: Pvoid,
    args: *const DxgkArgUnmapCpuHostAperture,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let first_page = if arg.number_of_pages == 0 || arg.p_cpu_host_aperture_pages.is_null() {
        0
    } else {
        unsafe { *arg.p_cpu_host_aperture_pages }
    };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx
        .wddm_state
        .unmap_cpu_host_aperture(u64::from(first_page));
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_create_hw_queue(
    h_context: Pvoid,
    args: *mut DxgkArgCreateHwQueue,
) -> NtStatusRaw {
    if h_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let cw = unsafe { &*h_context.cast::<WddmContextWrapper>() };
    if cw.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *cw.adapter };
    let arg = unsafe { &mut *args };
    // The runtime handle is an input, never a valid output on failure.
    // 621.01 1419093DF-3F9 writes the constructor result even when null.
    arg.h_hw_queue = core::ptr::null_mut();
    let handle = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        match ctx
            .wddm_state
            .create_hw_queue(cw.handle, arg.hw_queue_progress_fence_gpu_va)
        {
            Ok(h) => h,
            Err(e) => return NtStatus::from_nv_status(e).raw(),
        }
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmHwQueueWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_hw_queue(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    unsafe {
        let w = raw.cast::<WddmHwQueueWrapper>();
        (*w).adapter = cw.adapter;
        (*w).handle = handle;
        arg.h_hw_queue = raw;
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_hw_queue(h_hw_queue: Pvoid) -> NtStatusRaw {
    if h_hw_queue.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = unsafe { &*h_hw_queue.cast::<WddmHwQueueWrapper>() };
    if !w.adapter.is_null() {
        let ctx = unsafe { &mut *w.adapter };
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_hw_queue(w.handle);
    }
    unsafe { ExFreePoolWithTag(h_hw_queue, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_submit_command_to_hw_queue(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSubmitCommandToHwQueue,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    // 621.01 140E3B6EB-71F. Reject before changing queue state,
    // ringing a doorbell or publishing progress.
    if arg.dma_buffer_private_data.is_null()
        || arg.h_hw_queue.is_null()
        || arg.dma_buffer_virtual_address == 0
        || arg.dma_buffer_size == 0
    {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let hwq = unsafe { &*arg.h_hw_queue.cast::<WddmHwQueueWrapper>() };
    if hwq.adapter.cast() != miniport_device_context {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let hwq_h = hwq.handle;
    let family = ctx
        .adapter
        .identity
        .map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let res = ctx.wddm_state.submit_gpfifo_work(
        family,
        hwq_h,
        0,
        arg.dma_buffer_virtual_address,
        arg.dma_buffer_size,
        arg.hw_queue_progress_fence_id as u32,
        arg.hw_queue_progress_fence_id,
        true,
        Some(&mut ctx.bar0_map),
    );
    match res {
        Ok(_) => NtStatus::SUCCESS.raw(),
        Err(e) => NtStatus::from_nv_status(e).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_signal_monitored_fence(
    h_context: Pvoid,
    args: *mut DxgkArgSignalMonitoredFence,
) -> NtStatusRaw {
    if h_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // 621.01 14188FAC5-FB19 checks the queue before any buffer or
    // fence state. A context alone does not authorize a signal.
    if unsafe { (*args).h_hw_queue.is_null() } {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let cw = unsafe { &*h_context.cast::<WddmContextWrapper>() };
    if cw.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *cw.adapter };
    let arg = unsafe { &mut *args };
    static SIG_MF_LOG: AtomicU32 = AtomicU32::new(0);
    if SIG_MF_LOG.fetch_add(1, Ordering::Relaxed) < 16 {
        klog::record(
            b"SigMF",
            (u64::from(arg.kernel_submission_type) << 32) | u64::from(arg.dma_size),
            arg.monitored_fence_gpu_va,
            arg.monitored_fence_value,
            arg.p_dma_buffer as u64,
        );
    }
    if !arg.p_dma_buffer.is_null() && arg.monitored_fence_gpu_va != 0 {
        if arg.dma_size < 32 {
            // STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER
            return 0xC01E_0001u32 as i32;
        }
        let ptr = arg.p_dma_buffer.cast::<u32>();
        unsafe {
            core::ptr::write_volatile(ptr.add(0), 0x2005_0017);
            core::ptr::write_volatile(ptr.add(1), arg.monitored_fence_gpu_va as u32);
            core::ptr::write_volatile(ptr.add(2), (arg.monitored_fence_gpu_va >> 32) as u32);
            core::ptr::write_volatile(ptr.add(3), arg.monitored_fence_value as u32);
            core::ptr::write_volatile(ptr.add(4), (arg.monitored_fence_value >> 32) as u32);
            core::ptr::write_volatile(ptr.add(5), 0x0110_0001);
            core::ptr::write_volatile(ptr.add(6), 0x2001_0008);
            core::ptr::write_volatile(ptr.add(7), 0);
            arg.p_dma_buffer = ptr.add(8).cast();
        }
    } else if !arg.monitored_fence_cpu_va.is_null() {
        unsafe {
            core::ptr::write_volatile(
                arg.monitored_fence_cpu_va.cast::<u64>(),
                arg.monitored_fence_value,
            );
        }
    }
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx
            .wddm_state
            .signal_monitored_fence(arg.monitored_fence_value);
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_standard_allocation_driver_data(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    #[repr(C)]
    struct GetStdAllocArgs {
        std_type: u32,
        _pad0: u32,
        p_type_data: Pvoid,
        p_alloc_priv: *mut u8,
        alloc_priv_size: u32,
        _pad1: u32,
        p_res_priv: *mut u8,
        res_priv_size: u32,
        phys_adapter_idx: u32,
    }
    const _: () = {
        assert!(size_of::<GetStdAllocArgs>() == 0x30);
        assert!(offset_of!(GetStdAllocArgs, phys_adapter_idx) == 0x2c);
    };
    let a = unsafe { &mut *args.cast::<GetStdAllocArgs>() };
    // Type 6 is the WDDM 3.2 fence storage query. This WDDM 2.6
    // miniport has no such union member.
    if a.std_type == 6 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    use nv_win_core::{surface, wddm_state::AllocationInput};
    const BYTES: usize = AllocationInput::PRIVATE_BYTES;
    // A null output only asks for the allocation-private size (1418c9d5f).
    if a.p_alloc_priv.is_null() {
        a.alloc_priv_size = BYTES as u32;
        return NtStatus::SUCCESS.raw();
    }
    if (a.alloc_priv_size as usize) < BYTES {
        a.alloc_priv_size = BYTES as u32;
        return NtStatus::BUFFER_TOO_SMALL.raw();
    }
    // SAFETY: VidMm owns the validated output for this call. Each input
    // below is a separate, naturally aligned WDK type-specific structure.
    let out = unsafe { &mut *a.p_alloc_priv.cast::<[u8; BYTES]>() };
    surface::initialize(out);
    if a.phys_adapter_idx != 0 || a.p_type_data.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let Some(words) = surface::input_words(a.std_type) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    // SAFETY: Access only the required prefix of the selected member.
    let data = unsafe { core::slice::from_raw_parts_mut(a.p_type_data.cast::<u32>(), words) };
    surface::generate(out, a.std_type, data).raw()
}

unsafe extern "system" fn dxgk_ddi_create_context(
    h_device: Pvoid,
    args: *mut DxgkArgCreateContext,
) -> NtStatusRaw {
    if h_device.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let dev = unsafe { &*h_device.cast::<WddmDeviceWrapper>() };
    if dev.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *dev.adapter };
    let arg = unsafe { &mut *args };
    use nv_win_core::wddm_state::{
        context::{self, Creation, Factory, Ordinary},
        ordinary_members,
    };
    let rejected = NtStatus::NO_MEMORY.raw();
    // 140e0ec03..ee3c checks dispatch before touching hContext. There
    // is one physical member. Out-of-range bits are diagnostic if bit
    // zero is also present. Hardware queues are not advertised.
    let Some((role, descriptor)) =
        nv_win_core::rmapi::context_descriptor(arg.node_ordinal, ctx.preemption_caps)
    else {
        return rejected;
    };
    if arg.engine_affinity & 1 == 0
        || Factory::select(arg.flags, false, descriptor) != Some(Factory::Ordinary)
    {
        return rejected;
    }
    arg.h_context = core::ptr::null_mut();
    let private = if arg.private_driver_data.is_null() {
        None
    } else {
        let len = arg.private_driver_data_size as usize;
        if len != Factory::Ordinary.input_size() {
            return rejected;
        }
        // SAFETY: dxgkrnl supplies a writable CreateContext buffer for
        // this call. Decode at PASSIVE_LEVEL, outside state_lock.
        Some(unsafe { core::slice::from_raw_parts_mut(arg.private_driver_data.cast::<u8>(), len) })
    };
    let Some(request) = Ordinary::decode(arg.flags, descriptor, private.as_deref()) else {
        return rejected;
    };
    if !request.matches_role(role) {
        return rejected;
    }
    let Some(limit_ms) = request.timing(ctx.preemption_caps.context_timeout()) else {
        return rejected;
    };
    let policy = context::Policy {
        class: request.class,
        primary_flags: request.primary_flags(),
        limit_ms,
    };
    let gp = match private.as_deref() {
        Some(p) if request.class != 0 => {
            let Some(gp) = GpContext::decode(p) else {
                return rejected;
            };
            Some((gp, ordinary_members(p)))
        }
        _ => None,
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmContextWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        return rejected;
    }
    let mut caps = arg.context_info.caps;
    let admission = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let state = &mut ctx.wddm_state;
        state
            .create_context(dev.handle, arg.node_ordinal, arg.engine_affinity)
            .ok()
            .and_then(|handle| {
                let accepted = request
                    .preference
                    .is_none_or(|b| state.select_context_cap(dev.handle, b));
                caps = context::context_caps(caps, Factory::Ordinary, request.preference, accepted);
                if accepted
                    && request
                        .peer
                        .is_none_or(|name| state.has_context_peer(handle, name))
                {
                    let bound = gp.is_none_or(|(info, members)| {
                        if !state.bind_gp(handle, info) {
                            return false;
                        }
                        state.publish_standalone_members(handle, members);
                        true
                    });
                    if bound {
                        // The current topology uses a fresh primary. No
                        // per-adapter shared-channel fallback is published.
                        let channel = Some(policy.primary_flags as u8);
                        if let Some(limits) = request.requested.resolve(
                            request.mode,
                            channel,
                            true,
                            state.context_count(),
                        ) && (request.class != 0 || state.publish_system_context(handle))
                        {
                            state.set_context_policy(handle, policy);
                            return Some((handle, limits));
                        }
                    }
                }
                let _ = state.destroy_context(handle);
                None
            })
    };
    arg.context_info.caps = caps;
    let Some((handle, limits)) = admission else {
        unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
        return rejected;
    };
    let sizes = Creation::Ordinary {
        limits,
        class: request.class,
        physical: 0,
    }
    .finish(descriptor, arg.flags & 4 != 0);
    let out = &mut arg.context_info;
    out.dma_buffer_size = sizes.dma;
    out.allocation_list_size = sizes.allocations;
    out.patch_location_list_size = sizes.patches;
    out.dma_buffer_segment_set = segments::APERTURE_MASK;
    out.dma_buffer_private_data_size = context::private_capacity(ctx.platform.os.build);
    if let Some(p) = private {
        // Channel IDs and provider values are not available at this
        // point. Do not expose a software context handle in their place.
        context::write_private_channel(p, None);
    }
    // SAFETY: one fresh allocation, published only after all fallible steps.
    unsafe {
        raw.cast::<WddmContextWrapper>().write(WddmContextWrapper {
            device: h_device as usize,
            factory: Factory::Ordinary,
            adapter: dev.adapter,
            handle,
            node_ordinal: arg.node_ordinal,
            physical_adapter: 0,
            policy,
        })
    };
    arg.h_context = raw;
    klog::record(
        b"CreateCtx",
        u64::from(handle),
        u64::from(arg.node_ordinal),
        u64::from(arg.flags),
        u64::from(arg.private_driver_data_size),
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_context(h_context: Pvoid) -> NtStatusRaw {
    if h_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = unsafe { &*h_context.cast::<WddmContextWrapper>() };
    paging_summary();
    if !w.adapter.is_null() {
        let ctx = unsafe { &mut *w.adapter };
        if let Some(lane) = gp_lane(w.node_ordinal, w.physical_adapter) {
            klog::record(
                b"DestrCtx",
                u64::from(w.handle),
                u64::from(w.node_ordinal),
                u64::from(ctx.lanes[lane].submitted.load(Ordering::Acquire)),
                u64::from(ctx.lanes[lane].completed.load(Ordering::Acquire)),
            );
        }
        if !ctx.hw_exec.is_null() {
            let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
            let gsp_opt = if ctx.gsp_session.is_null() {
                None
            } else {
                Some(unsafe { &mut *ctx.gsp_session })
            };
            let retained = {
                let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                ctx.wddm_state.withdraw_context_root(w.handle);
                let hw = unsafe { &*ctx.hw_exec };
                for (i, records) in ctx.tracking.iter_mut().enumerate() {
                    if records.outstanding() != 0 {
                        retire_submissions(
                            CompletionTarget {
                                interface: &ctx.dxgk_interface,
                                dpc: &ctx.dpc,
                                lane: &ctx.lanes[i],
                                index: i,
                                emulator: ctx.emulator,
                            },
                            records,
                            Some(hw),
                            &mut ctx.paging_batches.progress,
                            &ctx.paging_events,
                        );
                        records.withdraw(w.handle);
                    }
                }
                retained_directories(&ctx.paging_batches, &ctx.tracking)
            };
            unsafe {
                (*ctx.hw_exec).destroy_channel(gsp_opt, &mut ctx.bar0_map, retained, w.handle)
            };
        }
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.paging_batches.discard_context(h_context as usize);
        let _ = ctx.wddm_state.destroy_context(w.handle);
    }
    unsafe { ExFreePoolWithTag(h_context, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

// Temporary VM measurement. Retain only counts and first failing shapes.
// Counters 0..17 are raw WDK op frequencies, 18..23 DMA emission
// for transfer/fill/signal and submission with a nonempty range.
// 24..27 classify fills, 28..31 count lost DMA ranges and rejected ops.
static PG_OBS: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
static PG_FIRST: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

fn pg_hit(i: usize) -> u32 {
    PG_OBS[i].fetch_add(1, Ordering::Relaxed)
}

/// P6 factor 3: per-submit diagnostic klog records are sampled through
/// the P0.1 perf rate-limit infrastructure (`klog::perf`): one relaxed
/// load when the perf gate is disabled (admin IOCTL), one sampled
/// sequence step when enabled — instead of an unconditional klog
/// spinlock acquire + performance-counter read + ring formatting on
/// every submit (roadmap §P6.5 "selteneres Sampling").
#[inline]
fn submit_log_sampled() -> bool {
    klog::perf::sample_gate()
}

/// P6 factor 3: the paging-summary interval counter only advances while
/// the perf gate is enabled; when disabled (admin IOCTL) the submit hot
/// path keeps a single relaxed load — no fetch_add, no summary.
#[inline]
fn paging_summary_due(interval: &AtomicU32) -> bool {
    klog::perf::enabled()
        && interval
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(1024)
}

#[inline(never)]
fn paging_summary() {
    static LAST: AtomicU32 = AtomicU32::new(0);
    let n = PG_OBS[9]
        .load(Ordering::Relaxed)
        .wrapping_add(PG_OBS[8].load(Ordering::Relaxed))
        .wrapping_add(PG_OBS[16].load(Ordering::Relaxed))
        .wrapping_add(PG_OBS[31].load(Ordering::Relaxed))
        .wrapping_add(PG_OBS[21].load(Ordering::Relaxed));
    if LAST.swap(n, Ordering::Relaxed) == n {
        return;
    }
    let get = |n: usize| u64::from(PG_OBS[n].load(Ordering::Relaxed));
    for (i, label) in [
        b"Page0", b"Page1", b"Page2", b"Page3", b"Page4", b"Page5", b"Page6", b"Page7",
    ]
    .iter()
    .enumerate()
    {
        klog::record(
            *label,
            get(4 * i),
            get(4 * i + 1),
            get(4 * i + 2),
            get(4 * i + 3),
        );
    }
    for (i, f) in PG_FIRST.iter().enumerate() {
        let v = f.swap(0, Ordering::Relaxed);
        if v != 0 {
            klog::record(b"PageDif", i as u64, u64::from(v), 0, 0);
        }
    }
}

#[inline(never)]
fn paging_result(arg: &DxgkArgBuildPagingBuffer, before: Pvoid, i: usize, valid: bool) {
    if arg.p_dma_buffer != before {
        pg_hit(18 + i);
    } else if valid && pg_hit(28 + i) == 0 {
        let shape = u32::from(before.is_null())
            | (u32::from(arg.dma_buffer_gpu_va == 0) << 1)
            | (u32::from(arg.dma_buffer_gpu_va < 0x10000) << 2)
            | (u32::from(arg.p_dma_buffer_private_data.is_null()) << 3)
            | (u32::from(arg.h_system_context.is_null()) << 4)
            | (u32::from(arg.dma_buffer_gpu_va >> 32 != 0) << 5)
            | (u32::from(arg.dma_buffer_write_offset != 0) << 6)
            | (arg.dma_size.min(0x7fffff) << 8);
        PG_FIRST[i].store(shape | 0x8000_0000, Ordering::Relaxed);
    }
}

/// WDK supplies disjoint writable DMA and private ranges for the callback.
/// With the declared aperture VidMm supplies the DMA mapping at build time.
#[inline(never)]
unsafe fn build_page_dma(
    ctx: &mut WddmAdapterContext,
    arg: &mut DxgkArgBuildPagingBuffer,
    cmd: Option<paging::Command>,
    accounting: Option<(
        &mut paging::accounting::Charge,
        paging::accounting::Mode,
        u32,
    )>,
) -> Result<(), NtStatusRaw> {
    unsafe {
        build_dma_with(ctx, arg, |ctx, id, packet, dma, private| {
            let _guard = ctx.state_lock.lock_raise_to_dpc();
            let n = ctx
                .paging_batches
                .issue_with(id, packet, cmd, dma, private, || {
                    if let Some((charge, mode, size)) = accounting {
                        charge.update(mode, size, &mut ctx.allocations.bytes, None);
                    }
                })?;
            Ok((n, ()))
        })
    }
}

/// The build operation owns its lock scope. In particular, do not hold
/// state_lock while reading page-table input arrays at PASSIVE_LEVEL.
/// The callback returns the consumed extent separately from its progress.
#[inline(never)]
unsafe fn build_dma_with<R>(
    ctx: &mut WddmAdapterContext,
    arg: &mut DxgkArgBuildPagingBuffer,
    build: impl FnOnce(
        &mut WddmAdapterContext,
        paging::Identity,
        &mut paging::builder::Packet,
        &mut [u32],
        &mut [u8],
    ) -> Result<(usize, R), paging::Error>,
) -> Result<R, NtStatusRaw> {
    if arg.p_dma_buffer.is_null()
        || arg.p_dma_buffer_private_data.is_null()
        || (arg.dma_buffer_private_data_size as usize) < paging::PRIVATE_SIZE
        || arg.p_dma_buffer as usize & 3 != 0
    {
        klog::record(
            b"PgBuild",
            u64::from(arg.operation),
            u64::from(arg.dma_size),
            u64::from(arg.dma_buffer_private_data_size),
            u64::from(arg.p_dma_buffer.is_null()),
        );
        return Err(NtStatus::INVALID_PARAMETER.raw());
    }
    // VidMm retains the system context and private block throughout the
    // call. Context creation records the factory separately from class.
    let Some(system) = (unsafe { arg.h_system_context.cast::<WddmContextWrapper>().as_ref() })
    else {
        return Err(NtStatus::INVALID_PARAMETER.raw());
    };
    if !core::ptr::eq(system.adapter, ctx) || system.physical_adapter != 0 {
        return Err(NtStatus::INVALID_PARAMETER.raw());
    }
    let Some((_, paging_flags)) = nv_win_core::rmapi::context_descriptor(
        nv_win_core::wddm_state::PAGING_NODE,
        ctx.preemption_caps,
    ) else {
        return Err(NtStatus::NOT_SUPPORTED.raw());
    };
    let cap = arg
        .dma_size
        .min(paging::DMA_SIZE.saturating_sub(arg.dma_buffer_write_offset)) as usize;
    let cursor = arg.p_dma_buffer as usize;
    let dma = unsafe { core::slice::from_raw_parts_mut(arg.p_dma_buffer.cast::<u32>(), cap / 4) };
    let private = unsafe {
        core::slice::from_raw_parts_mut(
            arg.p_dma_buffer_private_data.cast::<u8>(),
            paging::PRIVATE_SIZE,
        )
    };
    let id = paging::Identity {
        context: arg.h_system_context as usize,
        private: arg.p_dma_buffer_private_data as usize,
        base: arg.dma_buffer_gpu_va,
    };
    let mut packet = paging::builder::Packet {
        device: system.device,
        cursor,
        offset: arg.dma_buffer_write_offset,
        capacity: arg.dma_size,
        engine: paging::builder::Engine {
            member: system.physical_adapter,
            virtual_context: system.factory == nv_win_core::wddm_state::context::Factory::Virtual,
            paging_flags,
            wide_signal: ctx.preemption_caps.wide_signal,
        },
    };
    let result = build(ctx, id, &mut packet, dma, private);
    let (n, progress) = match result {
        Ok(n) => n,
        Err(paging::Error::Full) => return Err(0xc01e_0001u32 as i32),
        Err(paging::Error::Invalid) => {
            klog::record(
                b"PgBuild",
                u64::from(arg.operation),
                u64::from(arg.dma_size),
                u64::from(arg.dma_buffer_private_data_size),
                u64::from(arg.dma_buffer_gpu_va == 0) << 8,
            );
            return Err(NtStatus::INVALID_PARAMETER.raw());
        }
    };
    // A partial table copy publishes its real cursor before the caller
    // requests a new buffer. The private cursor remains unchanged.
    core::sync::atomic::fence(Ordering::Release);
    arg.dma_size = packet.capacity;
    arg.p_dma_buffer = unsafe { arg.p_dma_buffer.cast::<u8>().add(n).cast() };
    Ok(progress)
}

/// Stage-1 bugcheck 0x10E fix (2026-12-18, RTX 5070 Ti GB203, MEMORY.DMP at
/// C:\temp\stage1-crash; analysis in target/agent-notes/crash-10e.md).
///
/// dxgmms2 accepts only a non-negative status or
/// STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER (0xC01E0001) from
/// DxgkDdiBuildPagingBuffer; any other negative status bugchecks 0x10E with
/// Arg1=0xb ("Driver returned an invalid error code from BuildPagingBuffer")
/// — dump-verified check at dxgmms2+0xb2074 (`test r12d,r12d; js; cmp
/// r12d,0xC01E0001; jne → KeBugCheckEx(0x10E,0xb,…)`), the exact raise that
/// fired with Arg3=0xC00000BB (STATUS_NOT_SUPPORTED).
///
/// Stock 621.01 applies the same suppression at 14187aa74..ab59
/// (`paging::manager::outer`, parity.md C10 [D]): preserve success codes,
/// 0xC01E0001 and 0xC01E0102, map every other negative result to SUCCESS.
/// Every exit of the DDI below must pass through this filter so no raw local
/// error (NOT_SUPPORTED / INVALID_PARAMETER / UNSUCCESSFUL / NO_MEMORY / …)
/// can ever reach dxgmms2.
///
/// Reviewer observation O-1 (independent pre-live review,
/// `target/agent-notes/prelive-review.md` §3, low / defense in depth):
/// `outer` also preserves **0xC01E0102**, which is OUTSIDE the
/// dump-verified dxgmms2 accepted set on this host build (non-negative or
/// 0xC01E0001 only — crash-10e.md §1.2, dxgmms2+0xb2074). No current
/// BuildPagingBuffer path produces 0xC01E0102 (the PRODUCIBLE audit in
/// `mod stage1_10e_tests` below excludes it; repo-wide the value appears
/// only in manager.rs, tests and parity.md), so there is no live risk
/// today. The behavior is pinned by `c01e0102_preserved_but_outside_the_dump_verified_set`
/// (here) and `c01e0102_is_preserved_by_the_filter_but_outside_the_accepted_set`
/// (tests/miniport/stage1_10e.rs) so that either producing the status or
/// dropping it from the preserve-set is a deliberate, reviewed change —
/// never a silent one. Follow-up option per the review: re-disassemble
/// dxgmms2+0xb2074 to confirm whether stock accepts 0xC01E0102 somewhere
/// (stock inner paths do produce it per parity.md:3003), or drop it from
/// the preserve-set.
fn paging_contract_status(raw: NtStatusRaw) -> NtStatusRaw {
    paging::manager::outer(NtStatus(raw)).raw()
}

unsafe extern "system" fn dxgk_ddi_build_paging_buffer(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use crate::sync::DispatchMutex;
    use paging::manager::Route;
    // 14187a710. Before manager dispatch the outer status is zero.
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let ctx = miniport_device_context.cast::<WddmAdapterContext>();
    let arg = unsafe { &mut *args.cast::<DxgkArgBuildPagingBuffer>() };
    if arg.h_system_context.is_null() || !unsafe { (*ctx).access.running() } {
        return NtStatus::SUCCESS.raw();
    }
    // SAFETY: BuildPagingBuffer runs at PASSIVE_LEVEL. The adapter and
    // both embedded mutexes remain resident throughout this callback.
    // 140e38cb0 precedes 14194ad04. Never wait under state_lock.
    let Some(_dispatch) =
        (unsafe { DispatchMutex::acquire_resident(&raw const (*ctx).dispatch_mutex) })
    else {
        return paging_contract_status(NtStatus::UNSUCCESSFUL.raw());
    };
    let Some(_manager) =
        (unsafe { DispatchMutex::acquire_resident(&raw const (*ctx).paging_mutex) })
    else {
        return paging_contract_status(NtStatus::UNSUCCESSFUL.raw());
    };
    let route = unsafe {
        (*ctx)
            .paging_stops
            .route(arg.operation, (*ctx).model.adapter())
    };
    let status = match route {
        Err(stopped) => return paging_contract_status(stopped.raw()),
        Ok(Route::Reject(e)) => {
            if pg_hit(31) == 0 {
                PG_FIRST[3].store(arg.operation | 0x8000_0000, Ordering::Relaxed);
            }
            paging_summary();
            paging_contract_status(e.raw())
        }
        // MAP_APERTURE_SEGMENT2 exists only at WDDM 2.9+ (route gate); this
        // adapter negotiates WDDM 2.6, so the arm is unreachable today. Keep
        // it contract-filtered anyway: a raw NOT_SUPPORTED here is exactly
        // the stage-1 0x10E Arg3 status.
        Ok(Route::MapAperture2) => paging_contract_status(NtStatus::NOT_SUPPORTED.raw()),
        Ok(Route::Operation(operation)) => unsafe { dispatch_paging(&mut *ctx, arg, operation) },
    };
    // 14194af73. No early exit here, even after a failed or empty build.
    unsafe {
        (*ctx).paging_counts.finish(arg.dma_size);
        (*ctx).paging_events.rearm();
    }
    paging_contract_status(status)
}

#[inline(never)]
unsafe fn dispatch_paging(
    ctx: &mut WddmAdapterContext,
    arg: &mut DxgkArgBuildPagingBuffer,
    operation: nv_win_core::wddm_state::PagingOperation,
) -> NtStatusRaw {
    use nv_win_core::wddm_state::PagingOperation;
    pg_hit(arg.operation as usize);
    let before = arg.p_dma_buffer;
    match operation {
        PagingOperation::UpdatePageTable => {
            if let Err(status) = unsafe { page_table::apply(ctx, arg) } {
                return status.raw();
            }
        }
        PagingOperation::FlushTlb => {
            if let Err(status) = unsafe { page_table::flush(ctx, arg) } {
                return status;
            }
        }
        PagingOperation::FillVirtual => {
            // DXGK_OPERATION_VIRTUAL_FILL, 621.01 0x14199eb30, 0x141999530.
            // Emit Blackwell DMA_COPY (0xcab5, subch 4) REMAP_CONST_A fill commands into p_dma_buffer.
            let fv = unsafe {
                core::ptr::read(arg.payload.as_ptr().cast::<DxgkBuildPagingFillVirtual>())
            };
            let dst_base = fv.destination_virtual_address;
            let total = fv.fill_size_in_bytes;
            let pat = fv.fill_pattern;
            if pat != 0 {
                pg_hit(24);
            }
            if fv.h_allocation.is_null() {
                pg_hit(25);
            }
            if total >= 0x400000 {
                pg_hit(26);
            }
            if arg.dma_buffer_gpu_va == 0 {
                pg_hit(27);
            }
            if let Err(e) = unsafe { allocation::fill(ctx, arg, &fv) } {
                return e;
            }
            paging_result(arg, before, 1, dst_base != 0 && total >= 4);
        }
        PagingOperation::TransferVirtual => {
            // DXGK_OPERATION_VIRTUAL_TRANSFER (WDDM 2.0+):
            // Emit Blackwell DMA_COPY (0xcab5, subch 4) linear pitch copy into p_dma_buffer.
            let tv = unsafe {
                core::ptr::read(
                    arg.payload
                        .as_ptr()
                        .cast::<DxgkBuildPagingTransferVirtual>(),
                )
            };
            let src_base = tv.source_virtual_address;
            let dst_base = tv.destination_virtual_address;
            let total = tv.transfer_size_in_bytes;
            if total != 0 {
                let cmd = paging::Command::Transfer {
                    src: src_base,
                    dst: dst_base,
                    bytes: total,
                    direction: tv.transfer_direction,
                };
                if let Err(e) = unsafe { build_page_dma(ctx, arg, Some(cmd), None) } {
                    return e;
                }
            }
            paging_result(arg, before, 0, src_base != 0 && dst_base != 0 && total != 0);
        }
        PagingOperation::Discard => {
            if let Err(e) = unsafe { allocation::discard(ctx, arg) } {
                return e.raw();
            }
        }
        PagingOperation::MapAperture | PagingOperation::UnmapAperture => {
            // Aperture map/unmap. WDDM 2.6 does not expose MAP_APERTURE_SEGMENT2.
            crate::hw_exec::flush_tlb_gb202(&mut ctx.bar0_map);
        }
        PagingOperation::InitContextResource => {
            // DXGK_OPERATION_INIT_CONTEXT_RESOURCE (stock 0x14194aeee)
        }
        PagingOperation::UpdateContextAllocation => {
            // DXGK_OPERATION_UPDATE_CONTEXT_ALLOCATION (stock 0x14194af08)
            crate::hw_exec::flush_tlb_gb202(&mut ctx.bar0_map);
        }
        PagingOperation::NotifyResidency => {
            // 1419977c0 starts the builder even on the CPU-only route.
            if let Err(status) = unsafe { build_page_dma(ctx, arg, None, None) } {
                return status;
            }
            if let Err(status) = unsafe { allocation::notify(ctx, arg) } {
                return status.raw();
            }
        }
        PagingOperation::SignalMonitoredFence => {
            let cmd = paging::Command::Signal {
                dst: arg.payload[0],
                value: arg.payload[1],
            };
            if let Err(e) = unsafe { build_page_dma(ctx, arg, Some(cmd), None) } {
                return e;
            }
            paging_result(arg, before, 2, true);
        }
    }
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx
        .wddm_state
        .build_paging_op(arg.operation, 0, 0, 0, Aperture::Video, None);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_submit_command(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSubmitCommand,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        // 621.01 140DE272E-27BA, no submission and no notification.
        return NtStatus::SUCCESS.raw();
    }
    // P0.1: whole-DDI CPU time (sampled) + submit invocation count.
    let _perf_submit = klog::perf::LatencyGuard::new(klog::perf::SUBMIT_CPU_NS, true);
    klog::perf::count(klog::perf::SUBMITS_TOTAL);
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let fence_id = arg.submission_fence_id;
    let (ch, node_ord, physical, policy) = if arg.h_context.is_null() {
        (
            0u32,
            arg.node_ordinal,
            arg.engine_ordinal,
            Default::default(),
        )
    } else {
        let cw = unsafe { &*arg.h_context.cast::<WddmContextWrapper>() };
        (cw.handle, cw.node_ordinal, cw.physical_adapter, cw.policy)
    };
    let eng_ord = arg.engine_ordinal;
    let start = arg.dma_buffer_submission_start_offset;
    let end = arg.dma_buffer_submission_end_offset;
    let Some(sub_len) = end.checked_sub(start) else {
        return NtStatus::SUCCESS.raw();
    };
    let (Some(lane), Some(i)) = (gp_lane(node_ord, physical), gp_lane(node_ord, eng_ord)) else {
        return NtStatus::SUCCESS.raw();
    };
    let entry = if sub_len != 0 {
        let Some(va) = arg.dma_buffer_virtual_address.checked_add(u64::from(start)) else {
            return NtStatus::SUCCESS.raw();
        };
        if ch == 0 || arg.dma_buffer_virtual_address < 0x10000 || sub_len < 8 || sub_len & 3 != 0 {
            return NtStatus::SUCCESS.raw();
        }
        let Ok(gp) = nv_win_core::channels::GpEntry::encode(
            nv_win_core::channels::HostFormat::Hopper { segment_base: 0 },
            va,
            sub_len,
            false,
        ) else {
            return NtStatus::SUCCESS.raw();
        };
        Some(gp.0)
    } else {
        None
    };
    // 140de23a0 hides negative dispatcher status. This does not
    // constitute an observation of the requested fence.
    if ctx.hw_exec.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let source = RecordSource {
        paging: None,
        policy,
        kind: unsafe {
            private_kind(
                arg.dma_buffer_private_data,
                arg.dma_buffer_private_data_size,
            )
        },
        present: !arg.dma_buffer_private_data.is_null(),
        contextless: arg.flags & 0x40 != 0,
    };
    let owner = GspLockGuard::try_acquire(&ctx.gsp_lock);
    let hw = ctx.hw_exec;
    // Under the lifetime guard, distinguish an absent channel from
    // one still waiting for descriptor and completion ring space.
    let wait_for_ring = owner.is_some()
        && entry.is_some()
        && unsafe {
            let hw = &*hw;
            hw.find_channel(ch)
                .is_some_and(|id| !hw.group_ready(id, fence_id, 0, 1, false, &[]))
        };
    let ticket;
    {
        // P0.1: timed acquisition (state_lock_wait_ns) at the submit path.
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc_perf() };
        let head = ctx.d3d_q_head.load(Ordering::Acquire);
        let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
        let defer = head != tail || owner.is_none() || wait_for_ring;
        if ctx.tracking[i].full() || (defer && !scheduler::slot_available(head, tail)) {
            return NtStatus::SUCCESS.raw();
        }
        let seq = reserve_gp_sequence(&mut ctx.gp_sequences, lane).unwrap();
        ticket = source.queue(
            &ctx.lanes[i],
            &mut ctx.tracking[i],
            seq,
            fence_id,
            ch,
            defer,
        );
        let _ = ctx.wddm_state.submit_command(ch, fence_id, false);
        if defer {
            let slot = &mut ctx.d3d_q[scheduler::dispatch_slot(tail)];
            slot.ticket = ticket;
            slot.kind = scheduler::SUBMIT;
            slot.legacy = true;
            slot.sequence = seq;
            slot.lane = lane as u8;
            slot.indexed = false;
            slot.ch = ch;
            slot.node_ord = node_ord;
            slot.eng_ord = eng_ord;
            slot.fence_id = fence_id;
            slot.gp_va = 0;
            slot.gp_count = 0;
            slot.sub_n = 0;
            slot.pre_n = u16::from(entry.is_some());
            slot.pre_gp[0] = entry.unwrap_or(0);
            ctx.lanes[i].queued.fetch_add(1, Ordering::AcqRel);
            // P0.1: stamp before the tail publish (enqueue→dispatch handoff).
            stamp_enqueue_perf(slot);
            ctx.d3d_q_tail
                .store(tail.wrapping_add(1), Ordering::Release);
            // P1a: wake the poller for the newly enqueued slot. Legal at
            // DISPATCH_LEVEL (state_lock held here) because Wait = FALSE.
            signal_poller_wakeup(ctx);
            return NtStatus::SUCCESS.raw();
        }
    }
    let hw = unsafe { &mut *hw };
    let done = if let Some(gp) = entry {
        if let Some(ch_idx) = hw.find_channel(ch) {
            if !issue_record(
                &ctx.state_lock,
                &mut ctx.tracking[i],
                ticket,
                hw.channels[ch_idx].chan_handle,
            ) {
                return NtStatus::SUCCESS.raw();
            }
            crate::hw_exec::flush_tlb_gb202(&mut ctx.bar0_map);
            Some(unsafe {
                hw.submit_async(&mut ctx.bar0_map, ch_idx, &[gp], fence_id, eng_ord, 5_000)
            })
        } else {
            None
        }
    } else {
        issue_record(&ctx.state_lock, &mut ctx.tracking[i], ticket, 0).then_some(true)
    };
    // P1a: the direct-issue path put work on the hardware (or retired a
    // no-buffer record); wake the poller so it starts observing
    // completions without waiting for the idle timeout.
    signal_poller_wakeup(ctx);
    {
        // P0.1: timed acquisition (state_lock_wait_ns) at the submit path.
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc_perf() };
        let records = &mut ctx.tracking[i];
        if let Some(finished) = done {
            records.end_issue(ticket, finished);
        } else if let Some(r) = records.record(ticket) {
            r.check_channel(false, true);
        }
        retire_submissions(
            CompletionTarget {
                interface: &ctx.dxgk_interface,
                dpc: &ctx.dpc,
                lane: &ctx.lanes[i],
                index: i,
                emulator: ctx.emulator,
            },
            records,
            Some(hw),
            &mut ctx.paging_batches.progress,
            &ctx.paging_events,
        );
    }
    drop(owner);
    // P6 factor 3: sampled through the perf rate-limit gate instead of
    // an unconditional klog record on every legacy submit.
    if submit_log_sampled() {
        klog::record(
            b"Submit",
            u64::from(fence_id),
            u64::from(node_ord),
            u64::from(sub_len),
            arg.dma_buffer_virtual_address,
        );
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_submit_command_virtual(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSubmitCommandVirtual,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        // This wrapper has a different contract from legacy submit.
        return NtStatus::NOT_SUPPORTED.raw();
    }
    // P0.1: whole-DDI CPU time (sampled) + submit invocation count.
    let _perf_submit = klog::perf::LatencyGuard::new(klog::perf::SUBMIT_CPU_NS, true);
    klog::perf::count(klog::perf::SUBMITS_TOTAL);
    let arg = unsafe { &*args };
    // 621.01 1418A39CF -> 140E3BD96-BE2C. Check presence before
    // interpreting the reusable private block or reserving a GP sequence.
    if arg.dma_buffer_private_data.is_null() {
        return NtStatus::NOT_SUPPORTED.raw();
    }
    if arg.h_context.is_null() && arg.flags & 0x40 == 0 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let (mut ch, node_ord, physical, mut policy) = if arg.h_context.is_null() {
        (0, arg.node_ordinal, arg.engine_ordinal, Default::default())
    } else {
        let w = unsafe { &*arg.h_context.cast::<WddmContextWrapper>() };
        (w.handle, w.node_ordinal, w.physical_adapter, w.policy)
    };
    let Some(lane) = gp_lane(node_ord, physical) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    let fence_id = arg.submission_fence_id;
    let mut indexed = false;
    let eng_ord = arg.engine_ordinal;
    if arg.flags & 1 != 0 {
        pg_hit(21);
        if arg.dma_buffer_size != 0 && arg.dma_buffer_virtual_address != 0 {
            pg_hit(22);
        }
    }
    static PG_INTERVAL: AtomicU32 = AtomicU32::new(0);
    // P6 factor 3: interval counter + summary only while the perf gate is
    // enabled; disabled keeps a single relaxed load on the hot path.
    if paging_summary_due(&PG_INTERVAL) {
        paging_summary();
    }

    // Decode pre-encoded 64-bit Blackwell GPFIFO entries from nvcuda64.dll's NVDA private data.
    // CRITICAL: use `dma_buffer_umd_private_data_size` (actual UMD payload copied by dxgkrnl),
    // NOT `dma_buffer_private_data_size` (full reusable 0x400 kernel buffer with stale tail bytes!).
    let mut gp_entries = [0u64; nv_win_core::wddm_state::INLINE_GP_CAPACITY];
    let mut gp_count = 0usize;
    let mut d3d_gp_va = 0u64;
    let mut d3d_gp_count = 0u32;
    let mut d3d_sub_n = 0u8;
    let mut d3d_pre_n = 0u8;
    let mut d3d_sub_counts = [0u32; GP_CHANNELS];
    let mut d3d_sub_offsets = [0u32; GP_CHANNELS];
    let mut d3d_has_extra = false;
    let umd_priv_sz = if arg.dma_buffer_umd_private_data_size != 0 {
        arg.dma_buffer_umd_private_data_size
            .min(arg.dma_buffer_private_data_size)
    } else {
        arg.dma_buffer_private_data_size
    };
    let mut kind = unsafe { private_kind(arg.dma_buffer_private_data, umd_priv_sz) };
    // The KMD paging path owns its own fixed-size data. UMD payloads
    // and the contiguous fallback are distinct from the private ranges.
    let paging_dma = arg.flags & 1 != 0 && arg.dma_buffer_size != 0;
    if arg.flags & 1 == 0 && !arg.dma_buffer_private_data.is_null() && umd_priv_sz >= 0x10 {
        let pdata = unsafe {
            core::slice::from_raw_parts(
                arg.dma_buffer_private_data.cast::<u8>(),
                umd_priv_sz as usize,
            )
        };
        let magic = u32::from_le_bytes(pdata[0..4].try_into().unwrap());
        if magic == nv_win_abi::wddm::NVL_ESC_SIGNATURE {
            // The effective converted record at 140e3c478 is type 1.
            kind = 1;
            let off = u32::from_le_bytes(pdata[0x0c..0x10].try_into().unwrap()) as usize;
            let h18_hdr = if pdata.len() >= 0x1c {
                u32::from_le_bytes(pdata[0x18..0x1c].try_into().unwrap())
            } else {
                0
            };
            let h20_hdr = if pdata.len() >= 0x28 {
                u64::from_le_bytes(pdata[0x20..0x28].try_into().unwrap())
            } else {
                0
            };
            // Exact stock nvlddmkm.sys 0x140e3c72a + 0x140e3cf3b..0x140e3cfc1:
            // inline GPFIFO entries at off == 0x354 are ONLY used when gp_va (pdata[0x20]) == 0,
            // and bounded by h18 (pdata[0x18]) so stale tail bytes are never read.
            if (off == 0x30 || (off == 0x354 && h20_hdr == 0)) && off + 8 <= pdata.len() {
                let count = if off == 0x354 { Some(h18_hdr) } else { None };
                gp_count = nv_win_core::wddm_state::decode_inline_gp(
                    &pdata[off..],
                    count,
                    &mut gp_entries,
                );
            }
            if gp_count == 0 && off >= 0x28 {
                // NVDA private data fields (nvlddmkm.sys 0x140e3c6a0 + 0x140e59173..0x140e595a0):
                // - pdata[0x18]: primary gp_count
                // - pdata[0x20]: GPU-resident GPFIFO array base VA
                // - pdata[0x28] bit 5 (0x20): context redirect -> pdata[0x164]
                // - pdata[0x170..0x270] + pdata[0x270]: prefix GP words and inclusive last index
                // - pdata[0x274]: TSG sub-channel count (0..=16)
                // - pdata[0x27c + s*8] / pdata[0x280 + s*8]: (u32 count, u32 byte_offset) for sub-channel s
                let redirect = if pdata.len() >= 0x168 && pdata[0x28] & 0x20 != 0 {
                    Some(u32::from_le_bytes(pdata[0x164..0x168].try_into().unwrap()))
                } else {
                    None
                };
                let effective = {
                    // P0.1: timed acquisition (state_lock_wait_ns).
                    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc_perf() };
                    let resolved = ctx.wddm_state.effective_gp(ch, redirect);
                    if let Some((id, _)) = resolved
                        && id != ch
                    {
                        let Some(target) = ctx.wddm_state.context_policy(id) else {
                            return NtStatus::INVALID_PARAMETER.raw();
                        };
                        policy = target;
                    }
                    resolved
                };
                if redirect.is_some() && effective.is_none() {
                    return NtStatus::INVALID_PARAMETER.raw();
                }
                let route = if let Some((target, role)) = effective {
                    ch = target;
                    role
                } else {
                    GpContext::default()
                };
                let h18 = if pdata.len() >= 0x1c {
                    u32::from_le_bytes(pdata[0x18..0x1c].try_into().unwrap())
                } else {
                    0
                };
                let h20 = if pdata.len() >= 0x28 {
                    u64::from_le_bytes(pdata[0x20..0x28].try_into().unwrap())
                } else {
                    0
                };
                if h20 >= 0x10000 && (h20 & 7) == 0 {
                    d3d_gp_va = h20;
                    if h18 > 0 && h18 <= 65000 {
                        d3d_gp_count = h18;
                    } else if h18 > 65000 {
                        klog::record(
                            b"D3dBig",
                            u64::from(node_ord),
                            u64::from(fence_id),
                            u64::from(h18),
                            0,
                        );
                    }
                    // Translate once, before either the scratch or streaming producer.
                    // Slot zero of an indexed prefix is independent of the scalar flag.
                    // 0x140e3c80b, 0x140e39e09: explicit alternate channel
                    // has priority over the indexed producer.
                    let group = route.indexed()
                        && off == 0x354
                        && pdata.len() >= 0x2a
                        && (pdata[0x29] & 0x20) == 0;
                    // The resident path is entered only with gp_count == 0
                    // (0x140e3c72a..731). Reuse the inline staging space.
                    let prefix = gp_entries
                        .first_chunk_mut::<{ nv_win_core::wddm_state::GP_PREFIX_CAPACITY }>()
                        .unwrap();
                    match nv_win_core::wddm_state::decode_gp_prefix(pdata, group, prefix) {
                        Some(n) => {
                            indexed = group && n != 0;
                            d3d_pre_n = n as u8;
                            d3d_has_extra = n != 0;
                        }
                        None => return NtStatus::INVALID_PARAMETER.raw(),
                    }
                    // Multi-subchannel TSG table at pdata[0x274..] for ALL nodes (0x140e5920b..0x140e59597).
                    if group && pdata.len() >= 0x284 {
                        let sub_n = u32::from_le_bytes(pdata[0x274..0x278].try_into().unwrap());
                        if sub_n != 0 && route.mode == 1 && !indexed {
                            return NtStatus::INVALID_PARAMETER.raw();
                        }
                        if sub_n > 0 && sub_n as usize <= GP_CHANNELS {
                            let lim = sub_n as usize;
                            let mut s = 0usize;
                            while s < lim && 0x284 + s * 8 <= pdata.len() {
                                let sc = u32::from_le_bytes(
                                    pdata[0x27c + s * 8..0x280 + s * 8].try_into().unwrap(),
                                );
                                let so = u32::from_le_bytes(
                                    pdata[0x280 + s * 8..0x284 + s * 8].try_into().unwrap(),
                                ) & !7u32;
                                d3d_sub_counts[s] = sc;
                                d3d_sub_offsets[s] = so;
                                if sc > 0 && (s > 0 || d3d_gp_count == 0) {
                                    d3d_has_extra = true;
                                }
                                s += 1;
                            }
                            d3d_sub_n = s as u8;
                        }
                    }
                } else if pdata.len() >= 0x278 {
                    let first_pre = u64::from_le_bytes(pdata[0x170..0x178].try_into().unwrap());
                    let last_pre = u32::from_le_bytes(pdata[0x270..0x274].try_into().unwrap());
                    let sub_n = u32::from_le_bytes(pdata[0x274..0x278].try_into().unwrap());
                    if first_pre != 0 || last_pre != 0 || sub_n != 0 || h18 != 0 {
                        // P6 factor 3: sampled diagnostic (unusual layout).
                        if submit_log_sampled() {
                            klog::record(
                                b"D3dNo20",
                                u64::from(node_ord),
                                u64::from(fence_id),
                                u64::from(h18),
                                (u64::from(sub_n) << 16) | u64::from(last_pre),
                            );
                        }
                    }
                }
            } else if gp_count == 0 {
                // Unknown/D3D11/DWM NVDA layout: log and complete cleanly without slamming
                // non-GPFIFO metadata into the GB202 host engine.
                // P6 factor 3: sampled diagnostic (can fire per-submit for
                // D3D11/DWM layouts [A]).
                if submit_log_sampled() {
                    klog::record(
                        b"SubOth",
                        u64::from(ch),
                        (u64::from(node_ord) << 32) | u64::from(fence_id),
                        off as u64,
                        u64::from(umd_priv_sz),
                    );
                }
            }
        }
    }
    if !paging_dma
        && gp_count == 0
        && d3d_gp_count == 0
        && !d3d_has_extra
        && arg.dma_buffer_virtual_address >= 0x10000
        && arg.dma_buffer_size >= 8
        && (arg.dma_buffer_size & 3) == 0
    {
        if let Ok(gp) = nv_win_core::channels::GpEntry::encode(
            nv_win_core::channels::HostFormat::Hopper { segment_base: 0 },
            arg.dma_buffer_virtual_address,
            arg.dma_buffer_size,
            false,
        ) {
            gp_entries[0] = gp.0;
            gp_count = 1;
        }
    }
    let Some(queue_index) = gp_lane(node_ord, eng_ord) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    if ctx.hw_exec.is_null() {
        return NtStatus::NOT_SUPPORTED.raw();
    }
    let mut source = RecordSource {
        paging: None,
        policy,
        kind,
        present: true,
        contextless: arg.flags & 0x40 != 0,
    };
    let has_work = paging_dma || d3d_gp_count > 0 || d3d_has_extra || gp_count > 0;
    if !has_work && arg.dma_buffer_size != 0 {
        // A nonempty unrepresentable input is not an ordering marker.
        return NtStatus::INVALID_PARAMETER.raw();
    }
    {
        // P0.1: timed acquisition (state_lock_wait_ns) at the submit path.
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc_perf() };
        let head = ctx.d3d_q_head.load(Ordering::Acquire);
        let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
        let records = &mut ctx.tracking[queue_index];
        if records.full() {
            return NtStatus::NO_MEMORY.raw();
        }
        if has_work || head != tail || records.outstanding() != 0 {
            if tail.wrapping_add(1) == head || !scheduler::slot_available(head, tail) {
                return NtStatus::NO_MEMORY.raw();
            }
            let slot = &mut ctx.d3d_q[scheduler::dispatch_slot(tail)];
            // The submitted base includes the prior flush offset. Select
            // only the newly flushed spans and snapshot them in the
            // reserved queue slot before publishing the sequence or tail.
            if paging_dma {
                // Bug 2472 (H4): a KMD-built paging buffer always carries
                // its full private block (DxgkDdiBuildPagingBuffer requires
                // dma_buffer_private_data_size >= PRIVATE_SIZE; stock
                // publishes 1190h on the VA path). Any other reported
                // private size — including 0, the 2472 WDLOG shape — is
                // rejected here, before the record can enter the shared
                // queue. (Merge: gate added on top of game/main's
                // take_snapshot submit path.)
                if arg.dma_buffer_private_data_size as usize != paging::PRIVATE_SIZE {
                    return NtStatus::INVALID_PARAMETER.raw();
                }
                let id = paging::Identity {
                    context: arg.h_context as usize,
                    private: arg.dma_buffer_private_data as usize,
                    base: arg.dma_buffer_virtual_address,
                };
                match ctx.paging_batches.take_snapshot(
                    id,
                    arg.dma_buffer_size,
                    arg.dma_buffer_private_data_size,
                    &mut slot.pre_gp,
                ) {
                    Ok((n, snapshot)) => {
                        source.paging = Some(snapshot);
                        // Batches::take_snapshot verified our KMD-owned type-zero
                        // descriptor even when WDDM reports zero UMD bytes.
                        source.kind = 0;
                        slot.pre_n = n as u16;
                        PG_OBS[23].fetch_add(n as u32, Ordering::Relaxed);
                    }
                    Err(_) => {
                        klog::record(
                            b"PgSub",
                            2 | (u64::from(id.base == 0) << 8) | (u64::from(id.private == 0) << 9),
                            u64::from(arg.dma_buffer_size),
                            u64::from(arg.dma_buffer_private_data_size),
                            u64::from(arg.dma_buffer_umd_private_data_size),
                        );
                        return NtStatus::INVALID_PARAMETER.raw();
                    }
                }
            } else {
                let n = if d3d_gp_count == 0 && !d3d_has_extra {
                    gp_count
                } else {
                    d3d_pre_n as usize
                };
                slot.pre_n = n as u16;
                slot.pre_gp[..n].copy_from_slice(&gp_entries[..n]);
            }
            let sequence = reserve_gp_sequence(&mut ctx.gp_sequences, lane).unwrap();
            slot.kind = scheduler::SUBMIT;
            slot.legacy = false;
            slot.ticket = source.queue(
                &ctx.lanes[queue_index],
                records,
                sequence,
                fence_id,
                ch,
                true,
            );
            slot.sequence = sequence;
            slot.lane = lane as u8;
            slot.indexed = indexed;
            slot.ch = ch;
            slot.node_ord = node_ord;
            slot.eng_ord = eng_ord;
            slot.fence_id = fence_id;
            slot.gp_va = d3d_gp_va;
            slot.gp_count = d3d_gp_count;
            slot.sub_n = d3d_sub_n;
            slot.sub_counts = d3d_sub_counts;
            slot.sub_offsets = d3d_sub_offsets;
            let _ = ctx.wddm_state.submit_command(ch, fence_id, true);
            ctx.lanes[queue_index].queued.fetch_add(1, Ordering::AcqRel);
            // P0.1: stamp before the tail publish (enqueue→dispatch handoff).
            stamp_enqueue_perf(slot);
            ctx.d3d_q_tail
                .store(tail.wrapping_add(1), Ordering::Release);
            // P1a: wake the poller for the newly enqueued slot (legal at
            // DISPATCH_LEVEL: state_lock held here, Wait = FALSE).
            signal_poller_wakeup(ctx);
            return NtStatus::SUCCESS.raw();
        }
        let seq = reserve_gp_sequence(&mut ctx.gp_sequences, lane).unwrap();
        let ticket = source.queue(&ctx.lanes[queue_index], records, seq, fence_id, ch, false);
        records.begin_issue(ticket, 0, scheduler_ticks());
        records.end_issue(ticket, true);
        let _ = ctx.wddm_state.submit_command(ch, fence_id, true);
        retire_submissions(
            CompletionTarget {
                interface: &ctx.dxgk_interface,
                dpc: &ctx.dpc,
                lane: &ctx.lanes[queue_index],
                index: queue_index,
                emulator: ctx.emulator,
            },
            records,
            None,
            &mut ctx.paging_batches.progress,
            &ctx.paging_events,
        );
    }
    NtStatus::SUCCESS.raw()
}

#[inline]
fn scheduler_ticks() -> u64 {
    unsafe { crate::nt::KeQueryPerformanceCounter(core::ptr::null_mut()) as u64 }
}

/// Caller guarantees that a non-null WDK private pointer covers the
/// advertised range. Length zero does not authorize a pointer read.
unsafe fn private_kind(p: Pvoid, length: u32) -> u32 {
    if p.is_null() || length < 4 {
        6
    } else {
        unsafe { p.cast::<u32>().read_unaligned() }
    }
}

#[derive(Clone, Copy)]
struct RecordSource {
    paging: Option<paging::completion::Snapshot>,
    policy: nv_win_core::wddm_state::context::Policy,
    kind: u32,
    present: bool,
    contextless: bool,
}

impl RecordSource {
    // Keep temporary record construction out of the WDDM frames which
    // already hold inline GP entries and the per-channel slice tables.
    #[inline(never)]
    fn queue(
        &self,
        lane: &SchedulerLane,
        records: &mut scheduler::Tracking,
        sequence: u32,
        fence: u32,
        context: u32,
        deferred: bool,
    ) -> u32 {
        let mut r = scheduler::SubmissionRecord::new(sequence, fence, context, self.present);
        if self.contextless {
            r.flags |= 0x40;
        }
        r.private_kind = self.kind;
        r.paging = self.paging;
        r.context_mode = self.policy.class;
        r.channel_flags = self.policy.primary_flags;
        r.limit_ms = self.policy.limit_ms;
        if deferred {
            r.enqueue_ticks = scheduler_ticks();
        }
        queue_record(lane, records, r)
    }
}

// Call after the final fallible resource check and before any PUT.
// A retry after a partial publication must reuse the original claim.
fn issue_record(
    lock: &SpinLock,
    records: &mut scheduler::Tracking,
    ticket: u32,
    channel: u32,
) -> bool {
    let _guard = unsafe { lock.lock_raise_to_dpc() };
    records.begin_issue(ticket, channel, scheduler_ticks())
}

#[cfg(test)]
fn accept_submission(
    lane: &SchedulerLane,
    records: &mut scheduler::Tracking,
    sequence: u32,
    fence: u32,
    context: u32,
    private: bool,
) -> u32 {
    queue_record(
        lane,
        records,
        scheduler::SubmissionRecord::new(sequence, fence, context, private),
    )
}

/// The caller owns state_lock and has reserved physical storage.
fn queue_record(
    lane: &SchedulerLane,
    records: &mut scheduler::Tracking,
    record: scheduler::SubmissionRecord,
) -> u32 {
    let fence = record.fence;
    let ticket = records.accept(record).unwrap();
    lane.tracked.store(true, Ordering::Release);
    lane.submitted
        .update(Ordering::AcqRel, Ordering::Acquire, |old| {
            if (fence.wrapping_sub(old) as i32) > 0 {
                fence
            } else {
                old
            }
        });
    ticket
}

/// One retained submission lane. The caller owns state_lock at DISPATCH
/// and pins the channel inventory until the samples have been copied.
struct CompletionTarget<'a> {
    interface: &'a DxgkInterface,
    dpc: &'a scheduler::dpc::Delivery,
    lane: &'a SchedulerLane,
    index: usize,
    emulator: bool,
}

struct CompletionWindow<'a> {
    target: CompletionTarget<'a>,
    records: &'a mut scheduler::Tracking,
    progress: &'a mut paging::completion::Progress,
    /// P0.1 notify-latency handoff: newest poller observation timestamp
    /// (100 ns ticks, 0 = none sampled), consumed once at the first report.
    obs_hint: u64,
}

/// DIRQL, synchronous and nonpageable. The initiating thread already
/// excludes submission/reset. No lock acquisition, channel access, waits,
/// allocation, deferred event signaling or private pointers in this pass.
unsafe extern "system" fn sync_completion_window(data: Pvoid) -> u8 {
    let Some(window) = (unsafe { data.cast::<CompletionWindow<'_>>().as_mut() }) else {
        return 0;
    };
    let target = &window.target;
    let iface = target.interface;
    let (Some(notify), Some(queue)) = (iface.dxgk_cb_notify_interrupt, iface.dxgk_cb_queue_dpc)
    else {
        return 0;
    };
    let engine = (target.index % 8) as u32;
    let node = (target.index / 8) as u32;
    let lane = target.lane;
    let last = window.records.process_ready(
        scheduler::DEFAULT_IN_FLIGHT,
        || (!target.emulator).then(scheduler_ticks),
        |event, record, _| {
            // 140e4086e..140e40938. The fence belongs to this record,
            // even when the same sample completes several records.
            if event != scheduler::Retirement::Report {
                return;
            }
            // P0.1: observation→notify latency, consumed once per window.
            // Atomics + interrupt-time read only — no locks, no channel
            // access, no allocation (DIRQL-safe per this callback's contract).
            if window.obs_hint != 0 {
                let dt = klog::perf::now_ticks().saturating_sub(window.obs_hint);
                window.obs_hint = 0;
                klog::perf::add_latency(klog::perf::NOTIFY_LATENCY_US, dt / 10);
            }
            window.progress.publish_ticket(engine, record);
            lane.completed.store(record.fence, Ordering::Release);
            let mut packet = DxgkArgCbNotifyInterruptData {
                interrupt_type: 1,
                _pad0: 0,
                submission_fence_id: record.fence,
                node_ordinal: node,
                engine_ordinal: engine,
                _pad1: 0,
                payload_tail: [0; 6],
                flags: 0,
                _pad2: 0,
            };
            unsafe { notify(iface.device_handle, &mut packet) };
            target.dpc.published();
        },
    );
    // 140e2e4c0 tests the processing cursor, independently of cleanup.
    // A deferred or replaced request still has to pass confirm().
    let state = window.records.cursors();
    if last.is_some()
        && state.processed == state.submitted
        && window.records.pending_cleanup() == window.records.outstanding()
        && lane.queued.load(Ordering::Acquire) == 0
        && lane.submitted.load(Ordering::Acquire) == state.fence
        && let Some(id) = lane.preemption.ready(Observation::Synchronized)
        && let Some(ack) =
            lane.preemption
                .confirm(Observation::Synchronized, id, true, state.fence, None)
    {
        let mut packet = DxgkArgCbNotifyInterruptData {
            interrupt_type: 2,
            _pad0: 0,
            submission_fence_id: id,
            node_ordinal: ack.completed,
            engine_ordinal: node,
            _pad1: engine,
            payload_tail: [0; 6],
            flags: 0,
            _pad2: 0,
        };
        unsafe { notify(iface.device_handle, &mut packet) };
        target.dpc.published();
        unsafe { queue(iface.device_handle) };
    }
    if last.is_some() {
        // 140e264c7. Aggregate the DPC request, not the DMA messages.
        // QueueDpc can report a previously queued DPC.
        unsafe { queue(iface.device_handle) };
    }
    1
}

#[inline(never)]
fn retire_submissions(
    target: CompletionTarget<'_>,
    records: &mut scheduler::Tracking,
    hw: Option<&HwExecManager>,
    progress: &mut paging::completion::Progress,
    events: &paging_sync::Events,
) {
    let engine = (target.index % 8) as u32;
    let node = (target.index / 8) as u32;
    // 140e25810, 140e40f10. A measured scheduler sequence belongs to
    // one registered lane. The synchronized callback below is the sole
    // publisher of each corresponding Windows fence. A stale or malformed
    // sample cannot be reinterpreted as an observation of a private fence.
    if node == nv_win_core::wddm_state::PAGING_NODE
        && engine == 0
        && let Some(hw) = hw
        && let Some(r) = records.unprocessed_front()
        && r.issued
        && !r.withdrawn
        && r.paging.is_some()
        && let Some(id) = hw.find_channel(r.context)
        && let ch = &hw.channels[id]
        && r.channel == ch.chan_handle
        && let Some(sample) = ch.primary_receipt()
    {
        let _ = records.observe_ticket(Observation::Polled, sample, |rec| {
            rec.context == ch.context_handle
                && rec.channel == ch.chan_handle
                && rec.paging.is_some()
                && rec.private_kind == 0
        });
    }
    let mut newest_obs = 0u64;
    records.observe(|r| {
        let Some(hw) = hw else {
            return false;
        };
        let Some(index) = hw.find_channel(r.context) else {
            return false;
        };
        let ch = &hw.channels[index];
        let ready = !ch.primary_bound()
            && ch.node_ordinal == node
            && ch.chan_handle == r.channel
            && ch.engine_ordinal.load(Ordering::Acquire) == engine
            && ch.sem_cpu_va.load(Ordering::Acquire) != 0
            && (ch
                .notified_fence
                .load(Ordering::Acquire)
                .wrapping_sub(r.fence) as i32)
                >= 0;
        if ready {
            // P0.1: consume the poller's observation timestamp for the
            // notify-latency handoff (sampled completions only).
            consume_observation_perf(ch, &mut newest_obs);
        }
        ready
    });
    let iface = target.interface;
    let lane = target.lane;
    if records.ready()
        && let Some(sync) = iface.dxgk_cb_synchronize_execution
    {
        let mut window = CompletionWindow {
            target,
            records,
            progress,
            obs_hint: newest_obs,
        };
        let mut returned = 0;
        // No entry leaves every record intact. If Windows ran the callback
        // despite a later error, only the processed prefix may be cleaned.
        unsafe {
            sync(
                iface.device_handle,
                sync_completion_window,
                core::ptr::from_mut(&mut window).cast(),
                0,
                &mut returned,
            );
        }
    }
    // 140e255a0 checks the two cursors even after failed synchronization.
    // Exclusive ownership gives a stable target throughout this pass.
    records.cleanup_with(records.pending_cleanup(), |event, record, _| match event {
        scheduler::Cleanup::Callback => progress.signal_cleanup(record, |e| events.signal(e)),
        scheduler::Cleanup::Published => progress.publish_ticket(engine, record),
    });
    lane.tracked
        .store(records.outstanding() != 0, Ordering::Release);
}

// Only the poller consumes the adapter FIFO. Per 140e39310 a dispatch
// failure consumes the head as well: the record is rejected and the head
// advances, so an accepted-but-unserviced slot can never pin the lane
// (bug 2472). Only Dispatch::Wait (teardown: hw_exec gone) leaves the
// slot with the consumer. A failed channel lookup ends this dispatch
// without completing the DMA.
#[inline(never)]
unsafe fn service_deferred_submissions(ctx: &mut WddmAdapterContext) -> bool {
    let mut any_pending = false;
    // P6 factor 2 (feature `p6-doorbell-batching`, default OFF): previous
    // consumed slot's batch metadata for run-boundary flush decisions.
    #[cfg(feature = "p6-doorbell-batching")]
    let mut p6_prev: Option<nv_win_core::scheduler::batch::BatchSlotInfo> = None;
    {
        // 141932e63..e74 shares this guard with ResetEngine. Acquire
        // before reading the consumer, release before reporting DMA.
        let Some(_dispatch) = (unsafe { ctx.dispatch_mutex.acquire() }) else {
            return true;
        };
        // Bug 2472 (R2): a reset attempt bailed before reconciling the
        // shared FIFO because it could not acquire this mutex. Run the
        // deferred reconcile now — under the consumer exclusion, before
        // servicing any slot — so the reconcile cannot be skipped. The
        // walk clears the pending flag.
        if ctx.d3d_q_reconcile_pending.load(Ordering::Acquire) != 0 {
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            reconcile_d3d_fifo(
                &ctx.d3d_q,
                &ctx.d3d_q_head,
                &ctx.d3d_q_tail,
                &mut ctx.tracking,
                &ctx.lanes,
                &ctx.d3d_q_reconcile_pending,
            );
        }
        loop {
            let head = ctx.d3d_q_head.load(Ordering::Acquire);
            if head == ctx.d3d_q_tail.load(Ordering::Acquire) {
                break;
            }
            any_pending = true;
            let item = &ctx.d3d_q[scheduler::dispatch_slot(head)];
            // P6 factor 2 (feature-gated): batch metadata of the head slot.
            #[cfg(feature = "p6-doorbell-batching")]
            let p6_info = nv_win_core::scheduler::batch::BatchSlotInfo {
                kind: item.kind,
                ch: item.ch,
                lane: item.lane,
                legacy: item.legacy,
            };
            #[cfg(feature = "p6-doorbell-batching")]
            {
                // Before any slot that does not continue the previous
                // consumed slot's same-channel batch, ring every suppressed
                // primary doorbell so no publish stays unrung across a
                // channel switch, preemption point, legacy item or corrupt
                // slot. No-op when nothing is pending.
                if p6_prev
                    .is_some_and(|p| !nv_win_core::scheduler::batch::continues_batch(&p, &p6_info))
                    && !ctx.hw_exec.is_null()
                {
                    let hw = unsafe { &mut *ctx.hw_exec };
                    hw.flush_all_doorbells(&mut ctx.bar0_map);
                }
            }
            // P0.1: consume any stamped enqueue timestamp (submit slots).
            record_dispatch_perf(item);
            let Some(i) = gp_lane(item.node_ord, item.eng_ord) else {
                // Bug 2472 / 140e39310: even a corrupt slot is consumed;
                // a pinned head would block the whole adapter FIFO.
                ctx.d3d_q_head
                    .store(head.wrapping_add(1), Ordering::Release);
                #[cfg(feature = "p6-doorbell-batching")]
                {
                    p6_prev = Some(p6_info);
                }
                continue;
            };
            let lane = &ctx.lanes[i];
            match scheduler::dispatch(!ctx.hw_exec.is_null(), true, false, item.kind) {
                scheduler::Dispatch::Wait => break,
                scheduler::Dispatch::Preempt => {
                    lane.preemption.activate(item.preempt_ticket);
                }
                scheduler::Dispatch::Skip => {}
                scheduler::Dispatch::Submit => {
                    // Bug 2472 / REA 140e39310: a dispatch failure CONSUMES
                    // the FIFO head. An accepted-but-unserviced head must
                    // never stay pinned (it blocked the lane forever in the
                    // 2472 dumps); every failure below falls through to the
                    // reject path (None), which marks the record rejected
                    // and lets the head advance. Deferral must be an
                    // explicit slot state, never a stuck head.
                    // (Merge: game/main's primary-bound copy path is
                    // integrated inside this consume-on-failure skeleton.
                    // Its one deliberate exception is the credit stall
                    // after a partial prefix PUT, which retains the queue
                    // item and producer phase for the next pass.)
                    let (withdrawn, primary) = {
                        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                        let record = ctx.tracking[i].record(item.ticket);
                        (
                            record.as_ref().map(|r| r.withdrawn),
                            record.as_ref().map_or(false, |r| {
                                r.paging.is_some()
                                    && r.private_kind == 0
                                    && r.context == item.ch
                                    && r.fence == item.fence_id
                                    && r.sequence == item.sequence
                            }),
                        )
                    };
                    let mut defer = false;
                    let done = 'attempt: {
                        // Teardown waits for the poller epoch. Never wait on
                        // its GSP guard here, and pin the channel through
                        // publication.
                        let Some(_owner) = GspLockGuard::try_acquire(&ctx.gsp_lock) else {
                            break 'attempt None;
                        };
                        let Some(withdrawn) = withdrawn else {
                            break 'attempt None;
                        };
                        let hw = unsafe { &mut *ctx.hw_exec };
                        let counts = &item.sub_counts[..item.sub_n as usize];
                        let inline = &item.pre_gp[..item.pre_n as usize];
                        let need_channel = nv_win_core::wddm_state::needs_channel(
                            item.gp_count,
                            inline.len(),
                            counts,
                        );
                        if !need_channel {
                            break 'attempt issue_record(
                                &ctx.state_lock,
                                &mut ctx.tracking[i],
                                item.ticket,
                                0,
                            )
                            .then_some(true);
                        }
                        let Some(ch_idx) = hw.find_channel(item.ch).filter(|_| !withdrawn) else {
                            klog::record(
                                b"D3dNoCh",
                                u64::from(item.node_ord),
                                u64::from(item.fence_id),
                                u64::from(item.ch),
                                u64::from(item.sequence),
                            );
                            break 'attempt None;
                        };
                        // game/main: a primary-bound channel takes the
                        // registered copy path. A shape mismatch is a hard
                        // failure and consumes the head (bug 2472 H1).
                        if hw.channels[ch_idx].primary_bound() {
                            if !primary
                                || item.legacy
                                || item.indexed
                                || !counts.is_empty()
                                || item.gp_count != 0
                                || item.eng_ord != 0
                                || item.node_ord != nv_win_core::wddm_state::PAGING_NODE
                            {
                                break 'attempt None;
                            }
                            let ch = &mut hw.channels[ch_idx];
                            let channel = ch.chan_handle;
                            let request = scheduler::copy::primary::Request {
                                ticket: item.ticket,
                                sequence: item.sequence,
                                descriptors: inline,
                            };
                            // A credit stall can occur after the prefix PUT.
                            // Retain both the queue item and producer phase:
                            // the head stays with the consumer for retry.
                            if ch
                                .issue_primary(&mut ctx.bar0_map, request, || {
                                    issue_record(
                                        &ctx.state_lock,
                                        &mut ctx.tracking[i],
                                        item.ticket,
                                        channel,
                                    )
                                })
                                .is_err()
                            {
                                defer = true;
                                break 'attempt None;
                            }
                            break 'attempt Some(false);
                        }
                        // group_ready checks every required binding before any
                        // PUT. Capacity and staging failures here precede launch.
                        if !unsafe {
                            hw.group_ready(
                                ch_idx,
                                item.fence_id,
                                item.gp_count,
                                inline.len(),
                                item.indexed,
                                counts,
                            )
                        } {
                            break 'attempt None;
                        }
                        let channel = hw.channels[ch_idx].chan_handle;
                        if item.legacy {
                            if !issue_record(
                                &ctx.state_lock,
                                &mut ctx.tracking[i],
                                item.ticket,
                                channel,
                            ) {
                                break 'attempt None;
                            }
                            crate::hw_exec::flush_tlb_gb202(&mut ctx.bar0_map);
                            break 'attempt Some(unsafe {
                                hw.submit_async(
                                    &mut ctx.bar0_map,
                                    ch_idx,
                                    inline,
                                    item.fence_id,
                                    item.eng_ord,
                                    0,
                                )
                            });
                        }
                        // P6 factor 2 (feature-gated): arm primary-doorbell
                        // suppression when the next queue slot continues this
                        // same-channel batch (one-slot lookahead); disarm
                        // immediately after the call so no other submit path
                        // can ever observe a stale arm. Reached only on the
                        // non-primary, non-legacy virtual path.
                        #[cfg(feature = "p6-doorbell-batching")]
                        {
                            let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
                            let next_head = head.wrapping_add(1);
                            let suppress = next_head != tail && {
                                let next = &ctx.d3d_q[scheduler::dispatch_slot(next_head)];
                                let next_info = nv_win_core::scheduler::batch::BatchSlotInfo {
                                    kind: next.kind,
                                    ch: next.ch,
                                    lane: next.lane,
                                    legacy: next.legacy,
                                };
                                nv_win_core::scheduler::batch::continues_batch(&p6_info, &next_info)
                            };
                            hw.channels[ch_idx].doorbell_suppress = u32::from(suppress);
                        }
                        let p6_result = unsafe {
                            hw.submit_d3d_async(
                                &mut ctx.bar0_map,
                                ch_idx,
                                item.gp_va,
                                item.gp_count,
                                counts.len(),
                                &item.sub_counts,
                                &item.sub_offsets,
                                inline,
                                item.indexed,
                                item.sequence,
                                item.lane as usize,
                                item.fence_id,
                                item.eng_ord,
                                ctx.bar1_pa,
                                ctx.bar1_size,
                                || {
                                    issue_record(
                                        &ctx.state_lock,
                                        &mut ctx.tracking[i],
                                        item.ticket,
                                        channel,
                                    )
                                },
                            )
                        };
                        #[cfg(feature = "p6-doorbell-batching")]
                        {
                            hw.channels[ch_idx].doorbell_suppress = 0;
                        }
                        break 'attempt p6_result;
                    };
                    if defer {
                        // Credit stall after the partial prefix PUT
                        // (game/main primary path): keep the queue item and
                        // the producer phase; the head is retried next pass.
                        break;
                    }
                    {
                        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                        let records = &mut ctx.tracking[i];
                        if let Some(finished) = done {
                            // A record that vanished between issue and
                            // completion was already retired; the slot is
                            // consumed either way (140e39310).
                            let _ = records.end_issue(item.ticket, finished);
                        } else if let (Some(record), Some(w)) =
                            (records.record(item.ticket), withdrawn)
                        {
                            record.check_channel(false, !w);
                        }
                        lane.queued.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
            ctx.d3d_q_head
                .store(head.wrapping_add(1), Ordering::Release);
            #[cfg(feature = "p6-doorbell-batching")]
            {
                p6_prev = Some(p6_info);
            }
        }
        // P6 factor 2 (feature-gated): after-loop flush — every suppressed
        // publish is rung before the worker returns (covers drain end,
        // Wait breaks and defer/credit-stall retention breaks).
        #[cfg(feature = "p6-doorbell-batching")]
        if !ctx.hw_exec.is_null() {
            let hw = unsafe { &mut *ctx.hw_exec };
            hw.flush_all_doorbells(&mut ctx.bar0_map);
        }
    }
    // 140e405c0 uses the completed *record*. Neither an arbitrary
    // predecessor fence nor the latest accepted fence is an observation.
    for (index, lane) in ctx.lanes.iter().enumerate() {
        if lane.submitted.load(Ordering::Acquire) != lane.completed.load(Ordering::Acquire)
            || lane.tracked.load(Ordering::Acquire)
        {
            if let Some(_owner) = GspLockGuard::try_acquire(&ctx.gsp_lock) {
                let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                let hw = unsafe { ctx.hw_exec.as_ref() };
                let records = &mut ctx.tracking[index];
                retire_submissions(
                    CompletionTarget {
                        interface: &ctx.dxgk_interface,
                        dpc: &ctx.dpc,
                        lane: lane,
                        index: index,
                        emulator: ctx.emulator,
                    },
                    records,
                    hw,
                    &mut ctx.paging_batches.progress,
                    &ctx.paging_events,
                );
                let live = records.outstanding() != 0;
                any_pending |= live;
            }
        }
        if lane.preemption.ready(Observation::Synchronized).is_some() {
            any_pending = true;
            unsafe {
                service_preemption(ctx, index);
            }
        }
    }
    any_pending
}

#[inline(never)]
unsafe fn service_preemption(ctx: &WddmAdapterContext, index: usize) -> bool {
    let lane = &ctx.lanes[index];
    let Some(fence) = lane.preemption.ready(Observation::Synchronized) else {
        return false;
    };
    let completed = lane.completed.load(Ordering::Acquire);
    if !lane.drained(completed) {
        return false;
    }
    // This driver's DMA-buffer boundary is the eligibility check.
    // 140e2e4c0 packet offsets +08/+0c/+10/+14 and Flags at +48.
    let data = DxgkArgCbNotifyInterruptData {
        interrupt_type: 2,
        _pad0: 0,
        submission_fence_id: fence,
        node_ordinal: completed,
        engine_ordinal: (index / 8) as u32,
        _pad1: (index % 8) as u32,
        payload_tail: [0; 6],
        flags: 0,
        _pad2: 0,
    };
    unsafe { synchronize_preemption(ctx, lane, data) }
}

unsafe extern "system" fn dxgk_ddi_preempt_command(
    miniport_device_context: Pvoid,
    args: *const DxgkArgPreemptCommand,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        // Suppressed at the outer DDI. No command, reset or callback.
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let fence = arg.preemption_fence_id;
    let node_ord = arg.node_ordinal;
    let eng_ord = arg.engine_ordinal;
    klog::record(
        b"Preempt",
        u64::from(fence),
        u64::from(node_ord),
        u64::from(eng_ord),
        u64::from(arg.flags),
    );
    let Some(index) = gp_lane(node_ord, eng_ord) else {
        // 140de17d5 suppresses internal dispatch failures.
        return NtStatus::SUCCESS.raw();
    };
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let head = ctx.d3d_q_head.load(Ordering::Acquire);
        let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
        // 140e2d410..5ae. No auxiliary dispatch service is registered
        // on this adapter. Check storage before publishing any request.
        let admission = scheduler::preemption_admission(head, tail, None);
        if admission == scheduler::Admission::Full
            || (admission == scheduler::Admission::Deferred
                && !scheduler::slot_available(head, tail))
        {
            return NtStatus::SUCCESS.raw();
        }
        let _ = ctx.wddm_state.preempt_command(fence);
        if admission == scheduler::Admission::Deferred {
            let slot = &mut ctx.d3d_q[scheduler::dispatch_slot(tail)];
            slot.kind = scheduler::PREEMPT;
            slot.preempt_ticket = ctx.lanes[index].preemption.defer(fence);
            slot.fence_id = fence;
            slot.node_ord = node_ord;
            slot.eng_ord = eng_ord;
            slot.preempt_flags = arg.flags;
            ctx.d3d_q_tail
                .store(tail.wrapping_add(1), Ordering::Release);
            // P1a: the poller drains PREEMPT slots from the same FIFO;
            // wake it for the newly enqueued preemption request.
            signal_poller_wakeup(ctx);
            return NtStatus::SUCCESS.raw();
        }
        ctx.lanes[index].preemption.request(fence);
    }
    unsafe {
        service_preemption(ctx, index);
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_control_interrupt(
    miniport_device_context: Pvoid,
    interrupt_type: u32,
    enable: u8,
) -> NtStatusRaw {
    unsafe {
        control_crtc_interrupt(
            miniport_device_context,
            interrupt_type,
            DisplayEngine::ALL_SOURCES,
            enable != 0,
        )
    }
}

unsafe extern "system" fn dxgk_ddi_escape(
    miniport_device_context: Pvoid,
    escape: *const DxgkArgEscape,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || escape.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let esc = unsafe { &*escape };
    if esc.private_driver_data.is_null() || esc.private_driver_data_size == 0 {
        return if esc.flags & 2 != 0 {
            NtStatus::SUCCESS.raw()
        } else {
            NtStatus::INVALID_PARAMETER.raw()
        };
    }

    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let buf = unsafe {
        core::slice::from_raw_parts_mut(
            esc.private_driver_data.cast::<u8>(),
            esc.private_driver_data_size as usize,
        )
    };
    // Keep the private diagnostic protocol separate from stock NVL.
    // 1418803b0 selects caller mode 1. Check all external packets before
    // touching pointer parameters or entering the live GSP fast path.
    if buf.starts_with(&nv_win_abi::wddm::NVWIN_ESCAPE_MAGIC.to_le_bytes()) {
        return match nv_win_core::rmapi::dispatch_native_escape(ctx.adapter.identity, buf) {
            Ok(_) => NtStatus::SUCCESS.raw(),
            Err(st) => NtStatus::from_nv_status(st).for_escape().raw(),
        };
    }
    let handles = nv_win_core::rmapi::EscapeHandles {
        device: !esc.h_device.is_null(),
        context: !esc.h_context.is_null(),
        process: !esc.h_kmd_process_handle.is_null(),
    };
    match nv_win_core::rmapi::check_kmt_escape(buf, esc.flags, handles) {
        Err(st) => return st.for_escape().raw(),
        Ok(false) => return NtStatus::SUCCESS.raw(),
        Ok(true) => {}
    }
    // Handle pointer-bearing `NV2080_CTRL_CMD_GR_GET_INFO` (`0x2080_1201`) at PASSIVE_LEVEL
    // before raising to DISPATCH_LEVEL (for both RM_CONTROL 0x0500_0024 and RM_CONTROL_INLINE 0x0500_002b).
    if buf.len() >= 0x50 {
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        let (gr_cnt, gr_uptr, status_off) = if eid == 0x0500_002b && buf.len() >= 0x54 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x3c..0x40].try_into().unwrap()) as usize;
            if cmd == 0x2080_1201 && psize >= 16 {
                let cnt = u32::from_le_bytes(buf[0x44..0x48].try_into().unwrap()) as usize;
                let uptr = u64::from_le_bytes(buf[0x4c..0x54].try_into().unwrap());
                (cnt, uptr, 0x40usize)
            } else {
                (0, 0, 0)
            }
        } else if eid == 0x0500_0024 && buf.len() >= 0x50 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let params_uptr = u64::from_le_bytes(buf[0x40..0x48].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x48..0x4c].try_into().unwrap()) as usize;
            if cmd == 0x2080_1201
                && psize >= 16
                && params_uptr >= 0x10000
                && params_uptr < 0x0000_7fff_ffff_0000
            {
                let mut hdr16 = [0u8; 16];
                unsafe {
                    core::ptr::copy_nonoverlapping(params_uptr as *const u8, hdr16.as_mut_ptr(), 16)
                };
                let cnt = u32::from_le_bytes(hdr16[0..4].try_into().unwrap()) as usize;
                let uptr = u64::from_le_bytes(hdr16[8..16].try_into().unwrap());
                (cnt, uptr, 0x4cusize)
            } else {
                (0, 0, 0)
            }
        } else {
            (0, 0, 0)
        };
        if gr_cnt > 0 && gr_cnt <= 64 && gr_uptr >= 0x10000 && gr_uptr < 0x0000_7fff_ffff_0000 {
            let bytes = gr_cnt * 8;
            let ep = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, bytes, NVWIN_POOL_TAG) };
            if !ep.is_null() {
                let eslice = unsafe { core::slice::from_raw_parts_mut(ep.cast::<u8>(), bytes) };
                unsafe {
                    core::ptr::copy_nonoverlapping(gr_uptr as *const u8, eslice.as_mut_ptr(), bytes)
                };
                nv_win_core::rmapi::fill_gr_info_entries(ctx.adapter.identity, eslice);
                unsafe {
                    core::ptr::copy_nonoverlapping(eslice.as_ptr(), gr_uptr as *mut u8, bytes)
                };
                unsafe { ExFreePoolWithTag(ep, NVWIN_POOL_TAG) };
                buf[status_off..status_off + 4].copy_from_slice(&0u32.to_le_bytes());
                buf[0x2c..0x30].copy_from_slice(&0u32.to_le_bytes());
                return NtStatus::SUCCESS.raw();
            }
        }
    }
    // Handle pointer-bearing `NV2080_CTRL_CMD_BUS_GET_INFO` (`0x2080_1802`) and
    // `NV2080_CTRL_CMD_CLK_GET_INFO` (`0x2080_1002`) at PASSIVE_LEVEL for D3DKMTEscape callers
    // (such as `nvml.dll` / `nvidia-smi` / `nvcuda64.dll`).
    if buf.len() >= 0x50 {
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        let (esc_cmd, hdr16, status_off) = if eid == 0x0500_002b && buf.len() >= 0x54 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x3c..0x40].try_into().unwrap()) as usize;
            if (cmd == 0x2080_1802 || cmd == 0x2080_1002) && psize >= 16 {
                let mut h = [0u8; 16];
                h.copy_from_slice(&buf[0x44..0x54]);
                (cmd, h, 0x40usize)
            } else {
                (0, [0u8; 16], 0)
            }
        } else if eid == 0x0500_0024 && buf.len() >= 0x50 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let params_uptr = u64::from_le_bytes(buf[0x40..0x48].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x48..0x4c].try_into().unwrap()) as usize;
            if (cmd == 0x2080_1802 || cmd == 0x2080_1002)
                && psize >= 16
                && params_uptr >= 0x10000
                && params_uptr < 0x0000_7fff_ffff_0000
            {
                let mut h = [0u8; 16];
                unsafe {
                    core::ptr::copy_nonoverlapping(params_uptr as *const u8, h.as_mut_ptr(), 16)
                };
                (cmd, h, 0x4cusize)
            } else {
                (0, [0u8; 16], 0)
            }
        } else {
            (0, [0u8; 16], 0)
        };
        if esc_cmd == 0x2080_1802 {
            let cnt = u32::from_le_bytes(hdr16[0..4].try_into().unwrap()) as usize;
            let uptr = u64::from_le_bytes(hdr16[8..16].try_into().unwrap());
            if cnt > 0 && cnt <= 52 && uptr >= 0x10000 && uptr < 0x0000_7fff_ffff_0000 {
                const BUS_V2_SIZE: usize = 4 + 52 * 8;
                let vp =
                    unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, BUS_V2_SIZE, NVWIN_POOL_TAG) };
                if !vp.is_null() {
                    let vslice =
                        unsafe { core::slice::from_raw_parts_mut(vp.cast::<u8>(), BUS_V2_SIZE) };
                    vslice.fill(0);
                    vslice[0..4].copy_from_slice(&(cnt as u32).to_le_bytes());
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            uptr as *const u8,
                            vslice[4..4 + cnt * 8].as_mut_ptr(),
                            cnt * 8,
                        );
                    }
                    let rm_st = {
                        let _state_guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                        let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
                        if !ctx.gsp_session.is_null() {
                            let gsp = unsafe { &mut *ctx.gsp_session };
                            gsp.forward_rm_control_live(&mut ctx.bar0_map, 0x2080_1823, vslice)
                                .unwrap_or_else(|status| status)
                        } else {
                            nv_win_abi::NvStatus::NOT_SUPPORTED
                        }
                    };
                    let rm_st = nv_win_core::rmapi::controls::finish_bus_info(
                        rm_st,
                        ctx.rm_server.gpu_id(),
                        vslice,
                    );
                    if rm_st == nv_win_abi::NvStatus::OK {
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                vslice[4..4 + cnt * 8].as_ptr(),
                                uptr as *mut u8,
                                cnt * 8,
                            );
                        }
                    }
                    unsafe { ExFreePoolWithTag(vp, NVWIN_POOL_TAG) };
                    buf[status_off..status_off + 4].copy_from_slice(&rm_st.0.to_le_bytes());
                    buf[0x2c..0x30].copy_from_slice(&0u32.to_le_bytes());
                    return NtStatus::SUCCESS.raw();
                }
            }
        } else if esc_cmd == 0x2080_1002 {
            let cnt = u32::from_le_bytes(hdr16[4..8].try_into().unwrap()) as usize;
            let uptr = u64::from_le_bytes(hdr16[8..16].try_into().unwrap());
            if cnt > 0 && cnt <= 32 && uptr >= 0x10000 && uptr < 0x0000_7fff_ffff_0000 {
                let mut entry = [0u8; 28];
                for i in 0..cnt {
                    let ea = uptr.wrapping_add((i * 28) as u64);
                    unsafe {
                        core::ptr::copy_nonoverlapping(ea as *const u8, entry.as_mut_ptr(), 28);
                    }
                    let dom = u32::from_le_bytes(entry[4..8].try_into().unwrap());
                    let freq_khz: u32 = match dom {
                        0x0000_0020 | 0x0000_0040 => 14_000_000,
                        0x0000_0001 | 0x0000_0080 | 0x0001_0000 => 2_407_000,
                        _ => 1_500_000,
                    };
                    entry[8..12].copy_from_slice(&freq_khz.to_le_bytes());
                    entry[12..16].copy_from_slice(&freq_khz.to_le_bytes());
                    unsafe {
                        core::ptr::copy_nonoverlapping(entry.as_ptr(), ea as *mut u8, 28);
                    }
                }
                buf[status_off..status_off + 4].copy_from_slice(&0u32.to_le_bytes());
                buf[0x2c..0x30].copy_from_slice(&0u32.to_le_bytes());
                return NtStatus::SUCCESS.raw();
            }
        }
    }
    // Generic PASSIVE_LEVEL user-pointer marshaling for out-of-line `NVL_ESC_RM_CONTROL`
    // (`0x0500_0024`, used by `nvEncodeAPI64.dll`, `nvcuvid.dll`, and legacy RM clients):
    // bounce `params` into an inline `0x0500_002b` buffer so live GSP-RM + local RM controls work.
    if buf.len() >= 0x50 {
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        if eid == 0x0500_0024 {
            let h_client = u32::from_le_bytes(buf[0x30..0x34].try_into().unwrap());
            let h_object = u32::from_le_bytes(buf[0x34..0x38].try_into().unwrap());
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let params_uptr = u64::from_le_bytes(buf[0x40..0x48].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x48..0x4c].try_into().unwrap()) as usize;
            let uptr_ok =
                psize == 0 || (params_uptr >= 0x10000 && params_uptr < 0x0000_7fff_ffff_0000);
            if psize <= 65536 && uptr_ok {
                let total = 0x44 + psize;
                let bp = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, total, NVWIN_POOL_TAG) };
                if !bp.is_null() {
                    let bslice = unsafe { core::slice::from_raw_parts_mut(bp.cast::<u8>(), total) };
                    bslice[0..0x30].copy_from_slice(&buf[0..0x30]);
                    bslice[0x08..0x0c].copy_from_slice(&(total as u32).to_le_bytes());
                    bslice[0x10..0x14].copy_from_slice(&0x0500_002bu32.to_le_bytes());
                    bslice[0x30..0x34].copy_from_slice(&h_client.to_le_bytes());
                    bslice[0x34..0x38].copy_from_slice(&h_object.to_le_bytes());
                    bslice[0x38..0x3c].copy_from_slice(&cmd.to_le_bytes());
                    bslice[0x3c..0x40].copy_from_slice(&(psize as u32).to_le_bytes());
                    bslice[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
                    if psize > 0 {
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                params_uptr as *const u8,
                                bslice[0x44..total].as_mut_ptr(),
                                psize,
                            );
                        }
                    }
                    let res = {
                        // Strict lock order: gsp_lock (PASSIVE) -> state_lock (DISPATCH) to prevent
                        // AB-BA deadlock with dxgk_ddi_dpc_routine (which acquires state_lock at DPC).
                        let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
                        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                        if !ctx.gsp_session.is_null() {
                            let gsp = unsafe { &mut *ctx.gsp_session };
                            unsafe {
                                gsp.dispatch_escape(
                                    &mut ctx.bar0_map,
                                    &mut ctx.rm_server,
                                    ctx.adapter.identity,
                                    bslice,
                                )
                            }
                        } else {
                            dispatch_escape(&mut ctx.rm_server, ctx.adapter.identity, bslice)
                        }
                    };
                    if psize > 0 {
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                bslice[0x44..total].as_ptr(),
                                params_uptr as *mut u8,
                                psize,
                            );
                        }
                    }
                    let rm_st = u32::from_le_bytes(bslice[0x40..0x44].try_into().unwrap());
                    let esc_st = u32::from_le_bytes(bslice[0x2c..0x30].try_into().unwrap());
                    if rm_st != 0 {
                        klog::record(
                            b"Esc2bSt",
                            u64::from(cmd),
                            u64::from(rm_st),
                            u64::from(esc_st),
                            psize as u64,
                        );
                    }
                    buf[0x4c..0x50].copy_from_slice(&rm_st.to_le_bytes());
                    buf[0x2c..0x30].copy_from_slice(&esc_st.to_le_bytes());
                    unsafe { ExFreePoolWithTag(bp, NVWIN_POOL_TAG) };
                    return match res {
                        Ok(_) => NtStatus::SUCCESS.raw(),
                        Err(nv_err) => NtStatus::from_nv_status(nv_err).for_escape().raw(),
                    };
                }
            }
        }
    }
    let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let (esc_id, esc_sub) = if buf.len() >= 0x30 {
        // NvlEscapeHeader: +0x00 sig, +0x04 ver, +0x08 size, +0x0c client_sig, +0x10 escape_id
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        let sub = match eid {
            0x0500_002b | 0x0500_0024 if buf.len() >= 0x3c => {
                u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap())
            }
            0x0500_0003 | 0x0500_0021 | 0x0500_002a if buf.len() >= 0x40 => {
                u32::from_le_bytes(buf[0x3c..0x40].try_into().unwrap())
            }
            _ => u32::from_le_bytes(buf[0x00..0x04].try_into().unwrap()),
        };
        (eid, sub)
    } else {
        (0, 0)
    };
    let res = {
        if !ctx.gsp_session.is_null() {
            let gsp = unsafe { &mut *ctx.gsp_session };
            unsafe {
                gsp.dispatch_escape(
                    &mut ctx.bar0_map,
                    &mut ctx.rm_server,
                    ctx.adapter.identity,
                    buf,
                )
            }
        } else {
            dispatch_escape(&mut ctx.rm_server, ctx.adapter.identity, buf)
        }
    };
    if let Err(nv_err) = res {
        klog::record(
            b"DgkEsErr",
            u64::from(esc_id),
            buf.len() as u64,
            u64::from(esc_sub),
            u64::from(nv_err.0),
        );
    } else if buf.len() >= 0x30 {
        let esc_st = u32::from_le_bytes(buf[0x2c..0x30].try_into().unwrap());
        if esc_st != 1 {
            klog::record(
                b"DgkEsN1",
                u64::from(esc_id),
                buf.len() as u64,
                u64::from(esc_sub),
                u64::from(esc_st),
            );
        }
    }
    match res {
        Ok(_) => NtStatus::SUCCESS.raw(),
        Err(nv_err) => NtStatus::from_nv_status(nv_err).for_escape().raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_interrupt_routine(
    miniport_device_context: Pvoid,
    _message_number: u32,
) -> u8 {
    // All DMA_COMPLETED notifications are serialized at DIRQL through
    // `notify_dma_completed_sync` (`DxgkCbSynchronizeExecution`) with monotonic
    // per-adapter, per-engine tracking. Do not pop `wddm_state`'s synthetic
    // queue here -- doing so at DIRQL races with `state_lock` (DISPATCH_LEVEL)
    // and can report a fence already notified via `notify_dma_completed_sync`,
    // triggering BUGCHECK 0x119 (Arg1=1, Arg2==Arg3).
    if miniport_device_context.is_null() {
        return 0;
    }
    let ctx = miniport_device_context.cast::<WddmAdapterContext>();
    // DIRQL, zero-alloc display service: read the masked head-timing status
    // (RM_INTR_STAT 0x611c00 + 4*head), W1C-clear fired bits in EVT space
    // (0x611800 + 4*head). No locks, no allocations, no GSP calls.
    let fired = match nv_win_core::gpu::display::kms::service_vblank_irqs_rm_intr(unsafe {
        &mut (*ctx).bar0_map
    }) {
        Ok(f) => f,
        Err(_) => return 0, // PRI fault / GPU lost: not claimed here
    };
    if fired == 0 {
        return 0;
    }
    // Blackwell v05_01+ needs the DISP retrigger pulse (0x611f34 = 1) so
    // subsequent vblank edges fire again.
    let family = unsafe {
        (*ctx)
            .adapter
            .identity
            .map_or(ArchFamily::Blackwell2, |id| id.arch_family)
    };
    let profile = nv_win_core::gpu::display::arch::DisplayProfile::for_family(family);
    let _ = nv_win_core::gpu::display::kms::pulse_disp_retrigger(
        unsafe { &mut (*ctx).bar0_map },
        &profile,
    );
    // Zero-alloc handoff to the DPC, then ask dxgkrnl to queue it.
    unsafe {
        (*ctx)
            .display_vblank_pending
            .fetch_or(u32::from(fired), Ordering::AcqRel)
    };
    if let Some(queue) = unsafe { (*ctx).dxgk_interface.dxgk_cb_queue_dpc } {
        unsafe { queue((*ctx).dxgk_interface.device_handle) };
    }
    // Merge note (game/main): the synchronous high pass owns DMA record
    // publication; this ISR never acquires state_lock and never notifies
    // DMA records — it only services display vblank and hands off to the DPC.
    1
}

unsafe extern "system" fn dxgk_ddi_dpc_routine(miniport_device_context: Pvoid) {
    if miniport_device_context.is_null() {
        return;
    }
    // The single physical adapter links to itself (1418c1e73).
    // Keep field borrows disjoint across callbacks and use the state
    // lock only for adapter-owned data at DISPATCH_LEVEL.
    let adapter = miniport_device_context.cast::<WddmAdapterContext>();
    let (dpc, access, lock, iface) = unsafe {
        (
            &(*adapter).dpc,
            &(*adapter).access,
            &(*adapter).state_lock,
            &(*adapter).dxgk_interface,
        )
    };
    dpc.service(
        Some((access, dpc)),
        || {
            let _guard = unsafe { lock.lock_at_dpc() };
            if let Some(gsp) = unsafe { (*adapter).gsp_session.as_ref() } {
                if gsp.ready {
                    let _ = gsp.msgq_used(unsafe { &(*adapter).bar0_map });
                }
            }
        },
        || {
            if let Some(notify) = iface.dxgk_cb_notify_dpc {
                {
                    let _guard = unsafe { lock.lock_at_dpc() };
                    unsafe { (*adapter).wddm_state.record_dpc_completed() };
                }
                unsafe { notify(iface.device_handle) };
            }
        },
    );
    // Vblank handoff from the ISR (zero-alloc atomic mask): retire the oldest
    // pending direct-flip present per fired head (phase F flip queue) and
    // notify dxgkrnl per fired head so the present queue can be scheduled.
    // The WDK documents DXGK_INTERRUPT_CRTC_VSYNC as the flip-completion signal
    // ("the pending flip address was latched into the DAC and scanned out");
    // there is no separate DxgkCbNotifyPresent in DXGKRNL_INTERFACE — this
    // notify is the completion mechanism. The CrtcVsync union arm carries
    // VidPnTargetId at +0x08 and the displaying buffer's address at +0x10
    // (see `DxgkArgCbNotifyInterruptData::crtc_vsync`).
    // (Merge: kept from the display M1 side on top of game/main's dpc.service
    // delivery ordering; runs after the registered DPC delivery completes.)
    let pending = unsafe { (*adapter).display_vblank_pending.swap(0, Ordering::AcqRel) };
    if pending != 0 {
        let mut head = 0u32;
        while head < nv_win_core::gpu::display::MAX_DISPLAY_HEADS as u32 {
            if pending & (1u32 << head) != 0 {
                // Retire the oldest queued flip for this head under state_lock
                // (the DPC runs at DISPATCH_LEVEL -> lock_at_dpc; the same lock
                // this routine already takes above for record_dpc_completed).
                let (completed, completed_count) = unsafe {
                    let _guard = (*adapter).state_lock.lock_at_dpc();
                    let rec = (*adapter).present_flips.complete_oldest(head);
                    // Read the retired-flip counter under the same lock so the
                    // field stays live in non-test builds (and the klog shows
                    // the total completed count for first-live-run triage).
                    (rec, (*adapter).present_flips.completed)
                };
                // P0.1: vblank-driven flip completion count + present→flip
                // latency for sampled enqueues (atomics only, DISPATCH_LEVEL).
                if let Some(r) = completed {
                    klog::perf::count(klog::perf::VBLANK_WAIT_COUNT);
                    if r.enqueued_at != 0 {
                        let dt = klog::perf::now_ticks().saturating_sub(r.enqueued_at);
                        klog::perf::add_latency(klog::perf::PRESENT_TO_FLIP_COMPLETE_US, dt / 10);
                    }
                }
                static DONE_LOG: AtomicU32 = AtomicU32::new(0);
                if DONE_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                    let (seq, addr) = completed.map_or((0u64, 0u64), |r| (r.seq, r.address));
                    klog::record(b"PrsDone", seq, addr, u64::from(head), completed_count);
                }
                if let Some(notify) = iface.dxgk_cb_notify_interrupt {
                    // Target id for the head via the VidPn model (fallback: the
                    // child-uid scheme CHILD_UID_BASE + head [D]).
                    let target = unsafe { &(*adapter).vidpn }
                        .path_for_source(head)
                        .map_or(nv_win_core::gpu::display::CHILD_UID_BASE + head, |p| {
                            p.target_id
                        });
                    // Displaying-buffer address: the retired flip's address, else
                    // the head's stored primary [A: WDK arm expects a physical
                    // address; the port tracks GPU VAs — first-live-run flag].
                    let address = match completed {
                        Some(r) => r.address,
                        None => unsafe { &(*adapter).display }
                            .heads
                            .get(head as usize)
                            .map_or(0, |h| h.primary_address),
                    };
                    let mut data = DxgkArgCbNotifyInterruptData::crtc_vsync(target, address);
                    unsafe { notify(iface.device_handle, &mut data) };
                }
            }
            head += 1;
        }
    }
}

/// Bug 2472 / 140e39310 / 14009fab0: consume every slot in [head, tail)
/// of the shared adapter FIFO — SUBMIT slots reconcile their tracking
/// record (never-issued records are rejected + withdrawn so in-order
/// retirement needs no GPU observation; issued records are left for the
/// DMA completion path) and drop the per-lane queued count, PREEMPT slots
/// activate their request exactly like the deferred worker would — then
/// publish head = tail. Also clears the R2 deferred-reconcile flag.
///
/// Locking contract (like `queue_record`): the caller must hold the
/// dispatch mutex (excludes the queue consumer) and state_lock
/// (serializes against submit-side appends and record mutation). The
/// walk never waits, allocates or touches pageable memory, so it is safe
/// at the raised (DISPATCH) IRQL. The fields are passed as disjoint
/// borrows so the dispatch-mutex guard borrow stays valid across the call.
#[inline(never)]
fn reconcile_d3d_fifo(
    q: &[PendingD3dSub; scheduler::DISPATCH_SLOTS],
    head: &AtomicU32,
    tail: &AtomicU32,
    tracking: &mut [scheduler::Tracking; GP_LANES],
    lanes: &[SchedulerLane; GP_LANES],
    reconcile_pending: &AtomicU32,
) {
    let tail_counter = tail.load(Ordering::Acquire);
    let mut head_counter = head.load(Ordering::Acquire);
    while head_counter != tail_counter {
        let item = &q[scheduler::dispatch_slot(head_counter)];
        if let Some(i) = gp_lane(item.node_ord, item.eng_ord) {
            match item.kind {
                scheduler::SUBMIT => {
                    tracking[i].reconcile(item.ticket);
                    lanes[i].queued.fetch_sub(1, Ordering::AcqRel);
                }
                scheduler::PREEMPT => {
                    lanes[i].preemption.activate(item.preempt_ticket);
                }
                _ => {}
            }
        }
        head_counter = head_counter.wrapping_add(1);
    }
    head.store(tail_counter, Ordering::Release);
    reconcile_pending.store(0, Ordering::Release);
}

/// PASSIVE_LEVEL. 1418878c0, 14196e950. Do not discard references
/// until the queue consumer and channel owners have been excluded.
unsafe extern "system" fn dxgk_ddi_reset_from_timeout(
    miniport_device_context: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    if ctx.adapter.lifecycle == nv_win_core::gpu::AdapterLifecycle::Started {
        ctx.rm_server.recovery.begin_adapter_reset();
    }
    let Some(_dispatch) = (unsafe { ctx.dispatch_mutex.acquire() }) else {
        // Bug 2472 (R2): without the dispatch mutex the queue consumer is
        // not excluded, so the FIFO walk is unsafe here. Defer the
        // reconcile to the next pass that holds the exclusion — the
        // deferred worker or the next reset attempt — via the pending
        // flag; it cannot be skipped.
        ctx.d3d_q_reconcile_pending.store(1, Ordering::Release);
        return NtStatus::UNSUCCESSFUL.raw();
    };
    let Some(_owner) = GspLockGuard::try_acquire(&ctx.gsp_lock) else {
        // Bug 2472 (R2): reconcile the shared FIFO BEFORE this bail-out.
        // The dispatch mutex already excludes the queue consumer; the
        // scoped state_lock acquisition serializes the walk against
        // submit-side appends (lock order dispatch -> state, as in the
        // deferred worker; the GSP lock is not held here, so no
        // state -> GSP inversion is introduced).
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        reconcile_d3d_fifo(
            &ctx.d3d_q,
            &ctx.d3d_q_head,
            &ctx.d3d_q_tail,
            &mut ctx.tracking,
            &ctx.lanes,
            &ctx.d3d_q_reconcile_pending,
        );
        return NtStatus::UNSUCCESSFUL.raw();
    };
    // 140e41a30 intervenes before software retirement. A device that
    // still owns any work requires the physical recovery provider.
    if pending_channel_dma(unsafe { ctx.hw_exec.as_ref() }, None) {
        // Bug 2472 (R2): reconcile the shared FIFO BEFORE this bail-out
        // too. Lock order dispatch -> GSP -> state matches the main path.
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        reconcile_d3d_fifo(
            &ctx.d3d_q,
            &ctx.d3d_q_head,
            &ctx.d3d_q_tail,
            &mut ctx.tracking,
            &ctx.lanes,
            &ctx.d3d_q_reconcile_pending,
        );
        return NtStatus::UNSUCCESSFUL.raw();
    }
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    // Bug 2472 / 140e39310: reconcile the shared FIFO BEFORE any status
    // bail-out below (14009fab0 consumes the entire deferred FIFO; no
    // completion interrupt and no advance to an unissued OS fence). An
    // accepted-but-unserviced head must not survive this reset attempt:
    // consume every slot, dispose records that never reached a channel
    // (they can never be issued now) and keep the per-lane queued counts
    // honest. Issued records are left for the DMA completion path; a
    // consumed preemption slot activates its request exactly like the
    // deferred worker would. (R2: the same walk now also runs on the
    // GSP-lock and pending-DMA bail paths above, so every bail-out of
    // this DDI has reconciled the FIFO.)
    reconcile_d3d_fifo(
        &ctx.d3d_q,
        &ctx.d3d_q_head,
        &ctx.d3d_q_tail,
        &mut ctx.tracking,
        &ctx.lanes,
        &ctx.d3d_q_reconcile_pending,
    );
    if ctx.tracking.iter().any(scheduler::Tracking::unresolved_dma) {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    for (lane, records) in ctx.lanes.iter().zip(ctx.tracking.iter_mut()) {
        records.discard();
        lane.queued.store(0, Ordering::Release);
        lane.tracked.store(false, Ordering::Release);
        // Bug 2472 (H3): never overwrite submitted with issued_fence
        // (Merge: game/main removed the SchedulerLane.observed/aborted
        // atomics with its record-based completion model; the H3
        // submitted=completed reset below is kept per bug 2472 — their
        // issued_fence high-water mark was the pre-fix artificial
        // progress this fix removed.)
        // while completed lags — that left the lane permanently
        // undrained after a "successful" reset, so the next preemption
        // wait blocked again. Both counters are set from the same
        // post-reset observation: the last genuinely completed fence.
        // A reset proves no new GPU progress, so an aborted fence is
        // never reported as completed.
        let completed = lane.completed.load(Ordering::Acquire);
        lane.submitted.store(completed, Ordering::Release);
        lane.preemption.reset_engine();
    }
    NtStatus::from_nv_status(ctx.wddm_state.reset_from_timeout()).raw()
}

unsafe extern "system" fn dxgk_ddi_restart_from_timeout(
    miniport_device_context: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() {
        // Suppressed at the outer DDI. No command, reset or callback.
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    NtStatus::from_nv_status(ctx.wddm_state.restart_from_timeout()).raw()
}

unsafe extern "system" fn dxgk_ddi_acquire_swizzling_range(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_release_swizzling_range(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_patch(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiSetPalette` — legacy/optional (phase F note): palettized primary
/// modes are not advertised (VidPn source modes are A8R8G8B8 graphics), so the
/// desktop present path never carries palette updates. Stub returns SUCCESS.
unsafe extern "system" fn dxgk_ddi_set_palette(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiSetPointerPosition` — hardware cursor NOT yet implemented (phase F
/// follow-up): a cursor channel (RM class `0xca7a` on Blackwell2) plus cursor
/// plane methods are required, and `disp_channel.rs` currently allocates only
/// the core (`0xca7d`) and window (`0xca7e`) channels. Returning SUCCESS lets
/// dxgkrnl/DWM fall back to a software cursor.
unsafe extern "system" fn dxgk_ddi_set_pointer_position(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiSetPointerShape` — hardware cursor NOT yet implemented; see
/// `dxgk_ddi_set_pointer_position` for the blocker (no `0xca7a` cursor channel
/// machinery in `disp_channel.rs` yet). SUCCESS -> software cursor fallback.
unsafe extern "system" fn dxgk_ddi_set_pointer_shape(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

// WDK 10.0.28000.0 d3dkmddi.h:5962, DXGKARG_COLLECTDBGINFO.
#[repr(C)]
struct CollectDebugInfo {
    reason: u32,
    buffer: Pvoid,
    capacity: usize,
    extension: Pvoid,
}

const _: () = {
    assert!(offset_of!(CollectDebugInfo, buffer) == 8);
    assert!(offset_of!(CollectDebugInfo, capacity) == 16);
    assert!(offset_of!(CollectDebugInfo, extension) == 24);
    assert!(core::mem::size_of::<CollectDebugInfo>() == 32);
};

unsafe extern "system" fn dxgk_ddi_collect_dbg_info(adapter: Pvoid, args: Pvoid) -> NtStatusRaw {
    use nv_win_core::rmapi::recovery::{
        diagnostic_header, finalize_diagnostic, write_progress_record, NodeProgress,
        DIAGNOSTIC_TERMINATOR, HEAD_CHANNEL, HEAD_ISSUED, HEAD_PRESENT, HEAD_WITHDRAWN,
        PROGRESS_RECORD_SIZE, TERMINATOR_SIZE,
    };
    if adapter.is_null() || args.is_null() {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    // 140dfac78 samples before inner buffer validation. A time sample
    // alone is not a completed diagnostic record. (R5 envelope,
    // parity.md §8:2101/2089: the sample precedes validation even on
    // collection failure.)
    let ticks = unsafe { crate::nt::KeQueryPerformanceCounter(core::ptr::null_mut()) };
    nv_win_core::rmapi::recovery::begin_diagnostic_collection(ticks as u64);
    // SAFETY: Dxgkrnl provides DXGKARG_COLLECTDBGINFO and owns the
    // writable output. Leave its size and optional extension alone.
    let request = unsafe { &*args.cast::<CollectDebugInfo>() };
    if request.buffer.is_null() {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    let Some(header) = diagnostic_header(request.capacity) else {
        return NtStatus::UNSUCCESSFUL.raw();
    };
    let ctx = unsafe { &*adapter.cast::<WddmAdapterContext>() };
    let capacity = request.capacity;
    // SAFETY: dxgkrnl owns `capacity` writable bytes at `buffer`; the
    // header gate above guarantees at least 0x20 of them.
    let out = unsafe { core::slice::from_raw_parts_mut(request.buffer.cast::<u8>(), capacity) };
    out[..28].copy_from_slice(&header);
    // R5 staged envelope (parity.md §8:2101): the body is built in
    // stages and the length + additive checksum are published ONLY when
    // every stage completed. Stock's stage list (RM state -> directory
    // -> OS/adapter -> optional stages) is NOT ported — the first stock
    // stage (1400e5de0) depends on global RM ownership and no evidence
    // permits an invented stream [A]. The port's body stages are:
    // (1) the per-lane progress records (bug 2472 H2 dump visibility;
    // record layout port-defined [A] pending a stock capture),
    // (2) the terminator (content port-defined [A]). A stage that
    // cannot complete fails the collection: the partial writes stay,
    // the length/checksum remain zero and the call returns
    // STATUS_UNSUCCESSFUL (C0000001h) instead of publishing a truncated
    // body as success.
    let mut written = 28usize;
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        for (index, lane) in ctx.lanes.iter().enumerate() {
            let records = &ctx.tracking[index];
            let submitted = lane.submitted.load(Ordering::Acquire);
            let completed = lane.completed.load(Ordering::Acquire);
            if submitted == completed && records.outstanding() == 0 {
                continue;
            }
            let mut head_state = 0u32;
            let mut head_ticks = 0u64;
            if let Some(r) = records.front() {
                head_state |= HEAD_PRESENT;
                if r.issued {
                    head_state |= HEAD_ISSUED;
                }
                if r.channel != 0 {
                    head_state |= HEAD_CHANNEL;
                }
                if r.withdrawn || r.flags & (scheduler::REJECTED | scheduler::ABORTED) != 0 {
                    head_state |= HEAD_WITHDRAWN;
                }
                // An accepted-but-unissued head reports its enqueue tick
                // so the dump shows when the lane stopped making progress.
                head_ticks = if r.issued || r.channel != 0 {
                    r.issue_ticks
                } else {
                    r.enqueue_ticks
                };
            }
            let rec = NodeProgress {
                node: (index / 8) as u32,
                engine: (index % 8) as u32,
                submitted,
                completed,
                processed: records.cursors().processed,
                head_state,
                head_ticks,
            };
            // Stage 1 fit check reserves the terminator too: a record
            // that cannot fit together with the terminator fails the
            // stage instead of silently truncating the body.
            if written + PROGRESS_RECORD_SIZE + TERMINATOR_SIZE > capacity {
                return NtStatus::UNSUCCESSFUL.raw();
            }
            write_progress_record(&mut out[written..], &rec);
            written += PROGRESS_RECORD_SIZE;
        }
    }
    // Stage 2: terminator (space was reserved by the stage-1 fit check;
    // re-checked defensively).
    if written + TERMINATOR_SIZE > capacity {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    out[written..written + TERMINATOR_SIZE].copy_from_slice(&DIAGNOSTIC_TERMINATOR);
    written += TERMINATOR_SIZE;
    // Finalization: publish the length + additive checksum ONLY on full
    // success (parity.md §8:2101).
    finalize_diagnostic(out, written);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_current_fence(adapter: Pvoid, args: Pvoid) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*adapter.cast::<WddmAdapterContext>() };
    let query = unsafe { &mut *args.cast::<QueryCurrentFence>() };
    // 621.01 0x140e39572..0x140e3971e selects (node, engine). The
    // current topology exposes one physical adapter, hence engine 0.
    let Some(index) = scheduler_node(query.node_ordinal, query.engine_ordinal) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    query.current_fence = ctx.lanes[index * 8].completed.load(Ordering::Acquire);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_recommend_vid_pn_topology(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::DxgkArgRecommendVidPnTopology;
    use nv_win_core::gpu::display::vidpn::VidPnModel;
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgRecommendVidPnTopology>() };
    // Build the real topology model from the live board state: one present path per
    // connected DCB output (source = head, target = child uid), target modes from the
    // output's real EDID. Stored on the adapter for IsSupportedVidPn /
    // EnumVidPnCofuncModality / RecommendMonitorModes validation.
    VidPnModel::build_into(&ctx.display, &mut ctx.vidpn);
    klog::record(
        b"RecTopo",
        arg.vid_pn_source_id as u64,
        ctx.vidpn.path_count as u64,
        u64::from(arg.request_reason),
        0,
    );
    if ctx.vidpn.path_count == 0 {
        // No connected outputs: nothing to recommend.
        return NtStatus::NO_SUCH_DEVICE.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_close_allocation(device: Pvoid, args: Pvoid) -> NtStatusRaw {
    unsafe { allocation::close(device.cast(), args.cast()) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_vid_pn_hw_capability(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::{
        DxgkArgQueryVidPnHwCapability, D3DKMDT_VIDPN_HW_CAP_DRIVER_CLONING,
        D3DKMDT_VIDPN_HW_CAP_DRIVER_ROTATION, D3DKMDT_VIDPN_HW_CAP_DRIVER_SCALING,
    };
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // Real capability value per REA pin: stock writes 7 (ROTATION|SCALING|CLONING)
    // at +0x10.
    let arg = unsafe { &mut *args.cast::<DxgkArgQueryVidPnHwCapability>() };
    arg.vid_pn_hw_caps.value = D3DKMDT_VIDPN_HW_CAP_DRIVER_ROTATION
        | D3DKMDT_VIDPN_HW_CAP_DRIVER_SCALING
        | D3DKMDT_VIDPN_HW_CAP_DRIVER_CLONING;
    klog::record(
        b"VidPnHW",
        u64::from(arg.source_id),
        u64::from(arg.target_id),
        7,
        0,
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_stop_device_and_release_post_display_ownership(
    miniport_device_context: Pvoid,
    _target_id: u32,
    display_info: Pvoid,
) -> NtStatusRaw {
    if !display_info.is_null() {
        let out = unsafe { core::slice::from_raw_parts_mut(display_info.cast::<u8>(), 0x28) };
        for b in out.iter_mut() {
            *b = core::hint::black_box(0);
        }
    }
    unsafe { dxgk_ddi_stop_device(miniport_device_context) }
}

unsafe extern "system" fn dxgk_ddi_system_display_enable(
    _miniport_device_context: Pvoid,
    _target_id: u32,
    _flags: Pvoid,
    _width: *mut u32,
    _height: *mut u32,
    _color_format: *mut u32,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_system_display_write(
    _miniport_device_context: Pvoid,
    _source: Pvoid,
    _source_width: u32,
    _source_height: u32,
    _source_stride: u32,
    _pos_x: u32,
    _pos_y: u32,
) {
}

unsafe extern "system" fn dxgk_ddi_notify_surprise_removal(
    miniport_device_context: Pvoid,
    _removal_type: u32,
) -> NtStatusRaw {
    if !miniport_device_context.is_null() {
        clear_active_adapter_ctx(miniport_device_context.cast::<WddmAdapterContext>());
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_node_metadata(
    _adapter: Pvoid,
    node_ordinal_and_adapter_index: u32,
    node_metadata: Pvoid,
) -> NtStatusRaw {
    if node_metadata.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // Exact x64 WDK `sizeof(DXGK_NODEMETADATA) == 0x4a`.
    let out = unsafe { core::slice::from_raw_parts_mut(node_metadata.cast::<u8>(), 0x4a) };
    let node_ordinal = node_ordinal_and_adapter_index & 0xffff;
    let st = match fill_node_metadata(node_ordinal, out) {
        Ok(()) => NtStatus::SUCCESS.raw(),
        Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
    };
    klog::record(
        b"NodeMeta",
        u64::from(node_ordinal_and_adapter_index),
        u64::from(st as u32),
        0,
        0,
    );
    st
}

/// WDDM 2.4+ `DXGKARG_CREATEHWCONTEXT` (`0x28` B) for Hardware-Accelerated GPU Scheduling (HAGS).
#[repr(C)]
struct DxgkArgCreateHwContext {
    pub h_hw_context: Pvoid,
    pub node_ordinal: u32,
    pub engine_affinity: u32,
    pub flags: u32,
    pub private_driver_data_size: u32,
    pub p_private_driver_data: Pvoid,
    pub context_info_flags: u32,
    pub _pad: u32,
}

unsafe extern "system" fn dxgk_ddi_create_hw_context(device: Pvoid, args: Pvoid) -> NtStatusRaw {
    if device.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let dev = unsafe { &*device.cast::<WddmDeviceWrapper>() };
    if dev.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *dev.adapter };
    let arg = unsafe { &mut *args.cast::<DxgkArgCreateHwContext>() };
    let handle = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        match ctx
            .wddm_state
            .create_context(dev.handle, arg.node_ordinal, arg.engine_affinity)
        {
            Ok(h) => h,
            Err(e) => return NtStatus::from_nv_status(e).raw(),
        }
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmContextWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_context(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    unsafe {
        let cw = raw.cast::<WddmContextWrapper>();
        (*cw).adapter = dev.adapter;
        (*cw).handle = handle;
        (*cw).node_ordinal = arg.node_ordinal;
        (*cw).physical_adapter = 0;
    }
    arg.h_hw_context = raw;
    klog::record(
        b"CrHwCtx",
        u64::from(handle),
        u64::from(arg.node_ordinal),
        u64::from(arg.flags),
        0,
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_hw_context(h_hw_context: Pvoid) -> NtStatusRaw {
    if h_hw_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let cw = unsafe { &*h_hw_context.cast::<WddmContextWrapper>() };
    if !cw.adapter.is_null() {
        let ctx = unsafe { &mut *cw.adapter };
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_context(cw.handle);
    }
    unsafe { ExFreePoolWithTag(h_hw_context, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

/// PASSIVE_LEVEL. The WDDM 2.6 registration requires the hardware
/// scheduling provider at +148. See 140e56b7e..56c19.
unsafe extern "system" fn dxgk_ddi_reset_hw_engine(adapter: Pvoid, args: Pvoid) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    let node_ordinal = unsafe { *args.cast::<u32>() };
    let engine_ordinal = unsafe { *args.cast::<u32>().add(1) };
    if let Err(st) = check_engine_reset(ctx, node_ordinal, engine_ordinal) {
        return st.raw();
    }
    NtStatus::UNSUCCESSFUL.raw()
}

unsafe extern "system" fn dxgk_ddi_set_timings_from_vid_pn(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::{
        DxgkArgSetTimingsFromVidPn, DxgkSetTimingPathInfo, DXGK_CONNECTION_CHANGE_STATUS_SHIFT,
    };
    use nv_win_core::gpu::display::CONN_STATUS_TARGET_CONNECTED;
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    let arg = unsafe { &mut *args.cast::<DxgkArgSetTimingsFromVidPn>() };
    let n = arg.path_count as usize;
    if n > 0 && arg.p_set_timing_path_info == 0 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let infos = unsafe {
        core::slice::from_raw_parts(arg.p_set_timing_path_info as *mut DxgkSetTimingPathInfo, n)
    };
    let mut results = 0u32;
    for info in infos {
        let target = info.vid_pn_target_id;
        let status =
            (info.target_state.target_id_status >> DXGK_CONNECTION_CHANGE_STATUS_SHIFT) & 0xf;
        let Some(path) = ctx.vidpn.path_for_target(target) else {
            continue;
        };
        if status == CONN_STATUS_TARGET_CONNECTED {
            if let Some(mode) = ctx.vidpn.modes_for_target(target).first().copied() {
                let st = unsafe { disp_modeset(ctx, path.source_id, &mode) };
                if st != NtStatus::SUCCESS {
                    klog::record(
                        b"SetTmg",
                        u64::from(target),
                        u64::from(st.raw() as u32),
                        0,
                        0,
                    );
                }
            }
        } else {
            // Target gone/disabled: hide the source (software + window present off).
            let _ = ctx.display.set_visibility(path.source_id, false);
            let mgr = ctx.disp_channel;
            if !mgr.is_null() {
                use crate::disp_channel::DISP_CH_WINDOW;
                use nv_win_core::gpu::display::nvdisp_pushbuf::{WindowEncoder, WIN_UPDATE};
                let _ =
                    unsafe { &mut *mgr }.stage_and_kick(DISP_CH_WINDOW, &mut ctx.bar0_map, |pb| {
                        WindowEncoder::set_control(pb, 0)?;
                        WindowEncoder::update(pb, WIN_UPDATE)
                    });
            }
            results |= 1; // DXGK_SET_TIMING_RESULT_CONNECTION_STATUS_CHANGES
        }
    }
    if arg.p_results_flags != 0 {
        unsafe { *(arg.p_results_flags as *mut u32) = results };
    }
    klog::record(b"SetTmg", u64::from(n as u32), results as u64, 0, 0);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_target_gamma(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_target_content_type(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_target_analog_copy_protection(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_target_adjusted_colorimetry(
    _adapter: Pvoid,
    _target_id: u32,
    _adjusted_colorimetry: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_display_detect_control(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::{DxgkArgDisplayDetectControl, DXGK_DISPLAYDETECTCONTROL_TYPE_SHIFT};
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let arg = unsafe { &*args.cast::<DxgkArgDisplayDetectControl>() };
    let detect_type = (arg.value >> DXGK_DISPLAYDETECTCONTROL_TYPE_SHIFT) & 0xf;
    const POLL_ONE: u32 = 1;
    const POLL_ALL: u32 = 2;
    if detect_type == POLL_ONE || detect_type == POLL_ALL {
        // Real detect: re-poll all board outputs (HPD/DDC probe + EDID refresh).
        let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
        let mut delay = |us: u32| unsafe { crate::nt::KeStallExecutionProcessor(us) };
        ctx.display.poll_outputs(&mut ctx.bar0_map, &mut delay);
        klog::record(
            b"DispDet",
            u64::from(detect_type),
            ctx.display.child_count() as u64,
            0,
            0,
        );
    }
    // EnableHpd/DisableHpd (3/4): HPD routing is GSP-owned on Blackwell2; accept as no-op.
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_connection_change(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    use nv_win_abi::wddm::{
        DxgkArgQueryConnectionChange, DXGKARG_QUERYCONNECTIONCHANGE_SIZE_WDDM2_6,
        DXGK_CONNECTION_CHANGE_STATUS_SHIFT, DXGK_CONNECTION_CHANGE_TARGET_ID_MASK,
    };
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // WDDM 2.6 (registered interface): 0x18-byte arg, no Usb4MonitorInfo.
    let out = unsafe {
        core::slice::from_raw_parts_mut(
            args.cast::<u8>(),
            DXGKARG_QUERYCONNECTIONCHANGE_SIZE_WDDM2_6,
        )
    };
    out.fill(0);
    if adapter.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    if let Some((id, uid, status)) = ctx.display.next_connection_change() {
        let arg = unsafe { &mut *args.cast::<DxgkArgQueryConnectionChange>() };
        arg.connection_change.connection_change_id = id;
        arg.connection_change.target_id_status = (status << DXGK_CONNECTION_CHANGE_STATUS_SHIFT)
            | (uid & DXGK_CONNECTION_CHANGE_TARGET_ID_MASK);
        arg.connection_change.union_ = [0; 2];
        arg.connection_change._pad = 0;
        klog::record(b"ConnChg", id, u64::from(uid), u64::from(status), 0);
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_exchange_pre_start_info(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_calibrate_gpu_clock(
    adapter: Pvoid,
    _node_ordinal: u32,
    _engine_ordinal: u32,
    clock_calibration: Pvoid,
) -> NtStatusRaw {
    if adapter.is_null() || clock_calibration.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    use nv_win_core::gpu::MmioAccess;
    let ctx = unsafe { &*adapter.cast::<WddmAdapterContext>() };
    // Read real 64-bit GPU PTIMER nanosecond counter (NV_PTIMER_TIME_1 0x9410 / TIME_0 0x9400).
    let hi = u64::from(ctx.bar0_map.read32(0x9410));
    let lo = u64::from(ctx.bar0_map.read32(0x9400));
    let gpu_ns = (hi << 32) | lo;
    let cpu_qpc = unsafe { crate::nt::KeQueryPerformanceCounter(core::ptr::null_mut()) } as u64;
    let out = unsafe { core::slice::from_raw_parts_mut(clock_calibration.cast::<u8>(), 28) };
    // DXGK_GPUCLOCKDATA (d3dkmdt.h): +0x00 GpuFrequency, +0x08 GpuClockCounter, +0x10 CpuClockCounter, +0x18 Flags
    out[0..8].copy_from_slice(&1_000_000_000u64.to_le_bytes());
    out[8..16].copy_from_slice(&gpu_ns.to_le_bytes());
    out[16..24].copy_from_slice(&cpu_qpc.to_le_bytes());
    out[24..28].copy_from_slice(&0u32.to_le_bytes());
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_stable_power_state(_adapter: Pvoid, _args: Pvoid) {}

unsafe extern "system" fn dxgk_ddi_notify_acpi_event(
    _adapter: Pvoid,
    _event_type: u32,
    _event: u32,
    _argument: Pvoid,
    out_flags: *mut u32,
) -> NtStatusRaw {
    // WDK dispmprt.h and 621.01 at 0x14198b924 pass AcpiFlags as
    // argument five. This driver still requests no ACPI actions.
    if !out_flags.is_null() {
        unsafe { *out_flags = 0 };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_interface(
    _adapter: Pvoid,
    _query_interface: Pvoid,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_control_etw_logging(_enable: u8, _flags: u32, _level: u8) {}

unsafe extern "system" fn dxgk_ddi_stop_capture(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

/// x64 DXGKARG_FORMATHISTORYBUFFER. The two pointers are separate
/// WDDM-owned nonpaged buffers provided for the duration of this DPC.
#[repr(C)]
struct DxgkArgFormatHistoryBuffer {
    history: *const u8,
    history_size: u32,
    formatted: *mut u8,
    formatted_size: u32,
    num_timestamps: u32,
    precision_bits: u32,
    offset: u32,
}

const _: () = {
    assert!(size_of::<DxgkArgFormatHistoryBuffer>() == 40);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, history) == 0);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, history_size) == 8);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, formatted) == 16);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, formatted_size) == 24);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, num_timestamps) == 28);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, precision_bits) == 32);
    assert!(offset_of!(DxgkArgFormatHistoryBuffer, offset) == 36);
};

unsafe extern "system" fn dxgk_ddi_format_history_buffer(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let arg = unsafe { &mut *args.cast::<DxgkArgFormatHistoryBuffer>() };
    if arg.history.is_null() || arg.formatted.is_null() || arg.formatted_size == 0 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // VidSch supplies the two non-overlapping extents. The header and
    // private timestamp layout are untrusted and checked by the core.
    let src = unsafe { core::slice::from_raw_parts(arg.history, arg.history_size as usize) };
    let dst =
        unsafe { core::slice::from_raw_parts_mut(arg.formatted, arg.formatted_size as usize) };
    let Some((count, next)) = nv_win_core::wddm_state::format_history(src, dst, arg.offset) else {
        return NtStatus::INVALID_PARAMETER.raw();
    };
    arg.num_timestamps = count;
    arg.precision_bits = nv_win_core::wddm_state::HISTORY_PRECISION_BITS;
    arg.offset = next;
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_video_protected_region(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_check_multi_plane_overlay_support3(
    _adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { *args.cast::<u8>().add(0x20).cast::<u32>() = 0 };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_post_multi_plane_overlay_present(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_create_periodic_frame_notification(_args: Pvoid) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_periodic_frame_notification(
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_collect_diagnostic_info(
    _physical_device: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_multi_plane_overlay_caps(
    _adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = args.cast::<u32>();
    unsafe {
        *w.add(1) = 1;
        *w.add(2) = 1;
        *w.add(3) = 0;
        // One primary plane, no overlay features or scaling. Encode 1.0f
        // as bits to avoid floating point instructions in the kernel.
        *w.add(4) = 0;
        *w.add(5) = 0x3f80_0000;
        *w.add(6) = 0x3f80_0000;
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_post_composition_caps(
    _adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = args.cast::<u32>();
    unsafe {
        *w.add(1) = 0x3f80_0000;
        *w.add(2) = 0x3f80_0000;
    }
    NtStatus::SUCCESS.raw()
}

#[cfg(test)]
#[path = "../../tests/miniport/contracts.rs"]
mod contracts;

#[cfg(test)]
mod phase_c_ddi_tests {
    //! Offline DDI tests for the phase-C VidPn wiring (no hardware; host mocks only).
    use super::*;
    use nv_win_abi::wddm::{
        DxgkArgEnumVidPnCofuncModality, DxgkArgQueryVidPnHwCapability,
        DxgkArgRecommendMonitorModes, DxgkArgRecommendVidPnTopology, DxgkEnumPivot,
        DXGK_ENUM_PIVOT_TYPE_SOURCE, DXGK_ENUM_PIVOT_TYPE_TARGET,
    };
    use nv_win_core::gpu::display::vidpn::VidPnModel;
    use nv_win_core::gpu::display::CHILD_UID_BASE;

    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = std::boxed::Box::into_raw(storage) as *mut WddmAdapterContext;
        unsafe {
            let mut d = DisplayEngine::new();
            d.init_zeroed(); // fills the synthetic EDID (as in AddDevice)
            (&raw mut (*p).display).write(d);
            (&raw mut (*p).vidpn).write(VidPnModel::empty());
            std::boxed::Box::from_raw(p)
        }
    }

    #[test]
    fn phase_c_query_vid_pn_hw_capability_writes_7() {
        let mut ctx = test_ctx();
        let mut arg = DxgkArgQueryVidPnHwCapability {
            h_functional_vid_pn: 0,
            source_id: 0,
            target_id: CHILD_UID_BASE,
            vid_pn_hw_caps: nv_win_abi::wddm::D3dkmdtVidPnHwCapability { value: 0 },
        };
        let st = unsafe {
            dxgk_ddi_query_vid_pn_hw_capability(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(arg.vid_pn_hw_caps.value, 7); // ROTATION|SCALING|CLONING [D pin]
        let st = unsafe {
            dxgk_ddi_query_vid_pn_hw_capability(
                std::ptr::from_mut(&mut *ctx).cast(),
                core::ptr::null_mut(),
            )
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());
    }

    #[test]
    fn phase_c_recommend_topology_builds_model_and_validates() {
        let mut ctx = test_ctx();
        let mut arg = DxgkArgRecommendVidPnTopology {
            h_vid_pn: 0x1234,
            vid_pn_source_id: 0,
            request_reason: 1,
            h_fallback_topology: 0,
        };
        let st = unsafe {
            dxgk_ddi_recommend_vid_pn_topology(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        // Synthetic fallback board: one path source 0 -> target CHILD_UID_BASE.
        assert_eq!(ctx.vidpn.path_count, 1);
        assert!(ctx.vidpn.path_for_source(0).is_some());
        assert!(!ctx.vidpn.modes_for_target(CHILD_UID_BASE).is_empty());

        // IsSupportedVidPn uses the local dxgk.rs arg struct (Pvoid handle).
        let mut sup = DxgkArgIsSupportedVidPn {
            h_desired_vid_pn: core::ptr::null_mut(),
            is_vid_pn_supported: 0,
            _pad: [0; 7],
        };
        let st =
            unsafe { dxgk_ddi_is_supported_vid_pn(std::ptr::from_mut(&mut *ctx).cast(), &mut sup) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(sup.is_vid_pn_supported, 1);

        // EnumVidPnCofuncModality: source pivot 0 OK, unknown source rejected.
        let mut e = DxgkArgEnumVidPnCofuncModality {
            h_constraining_vid_pn: 0x1234,
            enum_pivot_type: DXGK_ENUM_PIVOT_TYPE_SOURCE,
            enum_pivot: DxgkEnumPivot {
                vid_pn_source_id: 0,
                vid_pn_target_id: 0,
            },
            _pad: 0,
        };
        let st = unsafe {
            dxgk_ddi_enum_vid_pn_cofunc_modality(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut e as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        e.enum_pivot.vid_pn_source_id = 9;
        let st = unsafe {
            dxgk_ddi_enum_vid_pn_cofunc_modality(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut e as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());
        // Target pivot on the known child uid OK; unknown rejected.
        e.enum_pivot_type = DXGK_ENUM_PIVOT_TYPE_TARGET;
        e.enum_pivot = DxgkEnumPivot {
            vid_pn_source_id: 0,
            vid_pn_target_id: CHILD_UID_BASE,
        };
        let st = unsafe {
            dxgk_ddi_enum_vid_pn_cofunc_modality(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut e as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        e.enum_pivot.vid_pn_target_id = 0xdead;
        let st = unsafe {
            dxgk_ddi_enum_vid_pn_cofunc_modality(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut e as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());

        // RecommendMonitorModes: known target OK, unknown rejected.
        let mut m = DxgkArgRecommendMonitorModes {
            video_present_target_id: CHILD_UID_BASE,
            _pad: 0,
            h_monitor_source_mode_set: 0,
            p_monitor_source_mode_set_interface: 0,
        };
        let st = unsafe {
            dxgk_ddi_recommend_monitor_modes(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut m as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        m.video_present_target_id = 0xdead;
        let st = unsafe {
            dxgk_ddi_recommend_monitor_modes(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut m as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());

        // Empty model (no paths) -> IsSupportedVidPn reports 0.
        ctx.vidpn = VidPnModel::empty();
        let mut sup = DxgkArgIsSupportedVidPn {
            h_desired_vid_pn: core::ptr::null_mut(),
            is_vid_pn_supported: 1,
            _pad: [0; 7],
        };
        let st =
            unsafe { dxgk_ddi_is_supported_vid_pn(std::ptr::from_mut(&mut *ctx).cast(), &mut sup) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(sup.is_vid_pn_supported, 0);
    }
}

#[cfg(test)]
mod phase_d_ddi_tests {
    //! Offline DDI tests for the phase-D modeset/scanout wiring (no hardware; host
    //! mocks only: mock BAR0 + pre-allocated pushbuffer manager, no GSP-RM traffic).
    use super::*;
    use crate::disp_channel::{DispChannelManager, DISP_CH_CORE, DISP_CH_WINDOW};
    use nv_win_abi::wddm::{
        DxgkArgCommitVidPn, DxgkArgCommitVidPnFlags, DxgkArgRecommendVidPnTopology,
        DxgkArgSetTimingsFromVidPn, DxgkConnectionChange, DxgkSetTimingFlags,
        DxgkSetTimingPathInfo, DXGK_CONNECTION_CHANGE_STATUS_SHIFT,
        DXGK_SET_TIMING_RESULT_CONNECTION_STATUS_CHANGES,
    };
    use nv_win_core::gpu::display::nvdisp_pushbuf::WIN_UPDATE;
    use nv_win_core::gpu::display::vidpn::VidPnModel;
    use nv_win_core::gpu::display::{CHILD_UID_BASE, CONN_STATUS_TARGET_CONNECTED};
    use nv_win_core::gpu::MmioAccess;

    const CORE_PUT_REG: u32 = 0x0068_0000;
    const WIN_PUT_REG: u32 = 0x0069_0000;
    const RASTER_ACTIVE_HEAD0: u32 = 0x0061_6340;

    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = std::boxed::Box::into_raw(storage) as *mut WddmAdapterContext;
        unsafe {
            let mut d = DisplayEngine::new();
            d.init_zeroed(); // fills the synthetic EDID + synthetic DCB (as in AddDevice)
            (&raw mut (*p).display).write(d);
            (&raw mut (*p).vidpn).write(VidPnModel::empty());
            std::boxed::Box::from_raw(p)
        }
    }

    /// Context with a mock 8 MiB BAR0 and a ready display-channel manager (both
    /// pushbuffer rings pre-allocated), like after a successful `allocate_live`.
    fn test_ctx_with_channel() -> std::boxed::Box<WddmAdapterContext> {
        let mut ctx = test_ctx();
        // A zeroed `Option<ProbedIdentity>` is `Some(zeroed)` (arch_family =
        // Maxwell1); force the Blackwell2 fallback used by the DDIs.
        ctx.adapter.identity = None;
        ctx.bar0_map = unsafe {
            MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
        }
        .expect("host mock BAR0 map");
        ctx.disp_channel = std::boxed::Box::into_raw(std::boxed::Box::new(
            DispChannelManager::offline_manager_for_tests(),
        ));
        // Legacy DCB mapping for the synthetic fallback output 0 (what `probe_board`
        // would set for the synthetic single-DP entry: head 0, SOR 0, DP-A).
        ctx.display.out_head[0] = 0;
        ctx.display.out_sor[0] = 0;
        ctx.display.out_protocol[0] = nv_win_core::gpu::display::nvdisp_pushbuf::SOR_PROTOCOL_DP_A;
        // Deterministic vblank math for GetScanLine.
        ctx.display.heads[0].mode = DisplayMode {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
            bits_per_pixel: 32,
        };
        ctx
    }

    fn build_model(ctx: &mut WddmAdapterContext) {
        let mut arg = DxgkArgRecommendVidPnTopology {
            h_vid_pn: 0x1234,
            vid_pn_source_id: 0,
            request_reason: 1,
            h_fallback_topology: 0,
        };
        let st = unsafe {
            dxgk_ddi_recommend_vid_pn_topology(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(ctx.vidpn.path_count, 1);
    }

    #[test]
    fn phase_d_get_scan_line_reads_real_raster_reg() {
        let mut ctx = test_ctx_with_channel();
        // NV_PDISP_RG_RASTER_ACTIVE(head0): hi 16 bits = active Y, lo = X.
        ctx.bar0_map
            .write32(RASTER_ACTIVE_HEAD0, (500u32 << 16) | 12);
        let mut arg = DxgkArgGetScanLine {
            vid_pn_target_id: CHILD_UID_BASE,
            in_vertical_blank: 0xff,
            _pad: [0; 3],
            scan_line: 0,
        };
        let st = unsafe { dxgk_ddi_get_scan_line(std::ptr::from_mut(&mut *ctx).cast(), &mut arg) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(arg.scan_line, 500);
        assert_eq!(arg.in_vertical_blank, 0); // 500 < 2160 active height
                                              // Past the active height -> in vertical blank.
        ctx.bar0_map.write32(RASTER_ACTIVE_HEAD0, 3000u32 << 16);
        let st = unsafe { dxgk_ddi_get_scan_line(std::ptr::from_mut(&mut *ctx).cast(), &mut arg) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(arg.scan_line, 3000);
        assert_eq!(arg.in_vertical_blank, 1);
    }

    #[test]
    fn phase_d_commit_vid_pn_kicks_core_modeset_no_alloc() {
        let mut ctx = test_ctx_with_channel();
        build_model(&mut ctx);
        let put_before = ctx.bar0_map.read32(CORE_PUT_REG);
        let mut arg = DxgkArgCommitVidPn {
            h_functional_vid_pn: 0x1234,
            affected_vid_pn_source_id: 0,
            monitor_connectivity_checks: 0,
            h_primary_allocation: 0,
            flags: DxgkArgCommitVidPnFlags { value: 0 },
            _pad: 0,
        };
        // The pushbuffer path must not allocate (DIRQL-safety proof).
        crate::host::fail_next_allocation();
        let st = unsafe {
            dxgk_ddi_commit_vid_pn(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        let put = ctx.bar0_map.read32(CORE_PUT_REG);
        assert!(put > put_before && put % 4 == 0);
        // Software head mirror updated to the preferred EDID mode of the path target.
        let want = ctx.vidpn.modes_for_target(CHILD_UID_BASE)[0];
        assert_eq!(ctx.display.heads[0].mode.width, want.width);
        assert_eq!(ctx.display.heads[0].mode.height, want.height);
        // The core pushbuffer starts with a real method header (nonzero method addr).
        let mgr = unsafe { &*ctx.disp_channel };
        let w0 = mgr.test_pushbuf_word(DISP_CH_CORE, 0).expect("pb word");
        assert_ne!(w0 & 0xfffc, 0);
        // Unknown source id is rejected without touching the pushbuffer.
        arg.affected_vid_pn_source_id = 9;
        let st = unsafe {
            dxgk_ddi_commit_vid_pn(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());
        assert_eq!(ctx.bar0_map.read32(CORE_PUT_REG), put);
    }

    #[test]
    fn phase_d_set_vid_pn_source_address_flips_window_channel_no_alloc() {
        let mut ctx = test_ctx_with_channel();
        let alloc = WddmAllocationWrapper {
            adapter: core::ptr::null_mut(),
            handle: 1,
            width: 1920,
            size: 1920 * 1080 * 4,
            height: 1080,
            format: 22, // D3DDDIFMT_X8R8G8B8
            pitch: 1920 * 4,
            _pad: 0,
            usage_hint: [0; 5],
        };
        let arg = DxgkArgSetVidPnSourceAddress {
            vid_pn_source_id: 0,
            primary_segment: 1,
            primary_address: 0x1_0000_0000,
            h_allocation: &raw const alloc as Pvoid,
            context_count: 1,
            _pad: 0,
        };
        // DIRQL-capable path: must not allocate.
        crate::host::fail_next_allocation();
        let st = unsafe {
            dxgk_ddi_set_vid_pn_source_address(std::ptr::from_mut(&mut *ctx).cast(), &arg)
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        let put = ctx.bar0_map.read32(WIN_PUT_REG);
        assert!(put > 0 && put % 4 == 0);
        let mgr = unsafe { &*ctx.disp_channel };
        // Window method stream: first method WIN_SET_CONTROL (0x0308) ...
        let w0 = mgr.test_pushbuf_word(DISP_CH_WINDOW, 0).expect("pb word");
        assert_eq!(w0 & 0xfffc, 0x0308);
        // ... tail is WIN_UPDATE (0x0200) with the update flag value.
        let tail_hdr = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put as usize - 8)
            .expect("pb word");
        let tail_val = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put as usize - 4)
            .expect("pb word");
        assert_eq!(tail_hdr & 0xfffc, WIN_UPDATE);
        assert_eq!(tail_val, 0x200);
        // Software mirror of the primary surface updated (no MMIO in the mirror).
        assert_eq!(ctx.display.heads[0].primary_address, 0x1_0000_0000);
        assert_eq!(ctx.display.heads[0].primary_segment, 1);
        assert_eq!(ctx.display.heads[0].flip_count, 1);
        // Null args rejected.
        let st = unsafe { dxgk_ddi_set_vid_pn_source_address(core::ptr::null_mut(), &arg) };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());
    }

    #[test]
    fn phase_d_set_timings_modesets_connected_and_blanks_disconnected() {
        let mut ctx = test_ctx_with_channel();
        build_model(&mut ctx);
        let mut results = 0u32;
        let mut info: DxgkSetTimingPathInfo = unsafe { core::mem::zeroed() };
        info.vid_pn_target_id = CHILD_UID_BASE;
        info.target_state = DxgkConnectionChange {
            connection_change_id: 1,
            target_id_status: CONN_STATUS_TARGET_CONNECTED << DXGK_CONNECTION_CHANGE_STATUS_SHIFT,
            union_: [0; 2],
            _pad: 0,
        };
        let mut arg = DxgkArgSetTimingsFromVidPn {
            h_functional_vid_pn: 0x1234,
            set_flags: DxgkSetTimingFlags { value: 0 },
            _pad: 0,
            p_results_flags: &raw mut results as u64,
            path_count: 1,
            _pad2: 0,
            p_set_timing_path_info: &raw mut info as u64,
        };
        let st = unsafe {
            dxgk_ddi_set_timings_from_vid_pn(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert!(ctx.bar0_map.read32(CORE_PUT_REG) > 0); // connected -> core modeset kicked
        assert_eq!(results, 0);
        // Disconnected target -> source hidden + results flag set + window blanked.
        let _ = ctx.display.set_visibility(0, true);
        let mut info2: DxgkSetTimingPathInfo = unsafe { core::mem::zeroed() };
        info2.vid_pn_target_id = CHILD_UID_BASE; // target_id_status = 0 -> not connected
        arg.p_set_timing_path_info = &raw mut info2 as u64;
        let st = unsafe {
            dxgk_ddi_set_timings_from_vid_pn(
                std::ptr::from_mut(&mut *ctx).cast(),
                &mut arg as *mut _ as Pvoid,
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(
            results & DXGK_SET_TIMING_RESULT_CONNECTION_STATUS_CHANGES,
            DXGK_SET_TIMING_RESULT_CONNECTION_STATUS_CHANGES
        );
        assert!(!ctx.display.heads[0].visible);
        // Window channel got the blank (WIN_SET_CONTROL=0 + WIN_UPDATE).
        let put = ctx.bar0_map.read32(WIN_PUT_REG);
        assert!(put > 0);
        let mgr = unsafe { &*ctx.disp_channel };
        let tail_hdr = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put as usize - 8)
            .expect("pb word");
        assert_eq!(tail_hdr & 0xfffc, WIN_UPDATE);
    }

    #[test]
    fn phase_d_visibility_off_blanks_window_on_reflips() {
        let mut ctx = test_ctx_with_channel();
        ctx.display.heads[0].primary_segment = 1;
        ctx.display.heads[0].primary_address = 0x2_0000_0000;
        let _ = ctx.display.set_visibility(0, true);
        let mut arg = DxgkArgSetVidPnSourceVisibility {
            vid_pn_source_id: 0,
            visible: 0,
            _pad: [0; 3],
        };
        let st = unsafe {
            dxgk_ddi_set_vid_pn_source_visibility(std::ptr::from_mut(&mut *ctx).cast(), &arg)
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert!(!ctx.display.heads[0].visible);
        let put_off = ctx.bar0_map.read32(WIN_PUT_REG);
        assert!(put_off > 0);
        let mgr = unsafe { &*ctx.disp_channel };
        // Blank = WIN_SET_CONTROL 0 followed by WIN_UPDATE at the tail.
        let tail_hdr = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put_off as usize - 8)
            .expect("pb word");
        let tail_val = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put_off as usize - 4)
            .expect("pb word");
        assert_eq!(tail_hdr & 0xfffc, WIN_UPDATE);
        assert_eq!(tail_val, 0x200);
        // Visible again -> re-flip of the stored primary (PUT advances further).
        arg.visible = 1;
        let st = unsafe {
            dxgk_ddi_set_vid_pn_source_visibility(std::ptr::from_mut(&mut *ctx).cast(), &arg)
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert!(ctx.display.heads[0].visible);
        let put_on = ctx.bar0_map.read32(WIN_PUT_REG);
        assert!(put_on > put_off);
    }
}

#[cfg(test)]
mod phase_e_ddi_tests {
    //! Offline DDI tests for the phase-E vblank interrupt wiring (no hardware;
    //! mock BAR0 + mock dxgkrnl callbacks only).
    use super::*;
    use nv_win_core::gpu::display::vidpn::VidPnModel;

    const EVT_STAT_HEAD0: u32 = 0x0061_1800;
    const RM_INTR_STAT_HEAD0: u32 = 0x0061_1c00;
    const RM_INTR_EN1_HEAD0: u32 = 0x0061_1ef0;
    const INTR_RETRIGGER: u32 = 0x0061_1f34;
    const VBLANK_BIT: u32 = 0x2; // PDISP_HEAD_TIMING_VBLANK_BIT (LAST_DATA)

    static QUEUE_CALLS: AtomicU32 = AtomicU32::new(0);
    static NOTIFY_CALLS: AtomicU32 = AtomicU32::new(0);
    static NOTIFY_TYPE: AtomicU32 = AtomicU32::new(0);
    static NOTIFY_SRC: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn mock_queue_dpc(_h: Handle) -> u8 {
        QUEUE_CALLS.fetch_add(1, Ordering::SeqCst);
        1
    }

    unsafe extern "system" fn mock_notify_interrupt(
        _h: Handle,
        data: *mut DxgkArgCbNotifyInterruptData,
    ) {
        NOTIFY_CALLS.fetch_add(1, Ordering::SeqCst);
        let d = unsafe { &*data };
        NOTIFY_TYPE.store(d.interrupt_type, Ordering::SeqCst);
        NOTIFY_SRC.store(d.submission_fence_id, Ordering::SeqCst);
    }

    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = std::boxed::Box::into_raw(storage) as *mut WddmAdapterContext;
        unsafe {
            let mut d = DisplayEngine::new();
            d.init_zeroed();
            (&raw mut (*p).display).write(d);
            (&raw mut (*p).vidpn).write(VidPnModel::empty());
            let mut ctx = std::boxed::Box::from_raw(p);
            // A zeroed `Option<ProbedIdentity>` is `Some(zeroed)` (arch_family =
            // Maxwell1); force the Blackwell2 fallback used by the DDIs.
            ctx.adapter.identity = None;
            ctx.state_lock = SpinLock::uninit();
            ctx.state_lock.init();
            ctx.wddm_state.init_zeroed();
            ctx.bar0_map = MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
            .expect("host mock BAR0 map");
            ctx.display.heads[0].connected = true;
            ctx
        }
    }

    #[test]
    fn phase_e_control_interrupt_arms_vblank_en1_reg() {
        let mut ctx = test_ctx();
        let ptr = std::ptr::from_mut(&mut *ctx).cast();
        // Stale pending LAST_DATA in EVT space is W1C-cleared by the arm helper.
        ctx.bar0_map.write32(EVT_STAT_HEAD0, VBLANK_BIT);
        // Enable (InterruptState == 0 -> enable, mirroring the DDI wrapper).
        let st = unsafe {
            dxgk_ddi_control_interrupt2(
                ptr,
                DxgkArgControlInterrupt2 {
                    interrupt_type: DXGK_INTERRUPT_CRTC_VSYNC,
                    interrupt_state: 0,
                },
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(
            ctx.bar0_map.read32(RM_INTR_EN1_HEAD0) & VBLANK_BIT,
            VBLANK_BIT
        );
        assert!(ctx.display.heads[0].vsync_enabled());
        // Disable (InterruptState != 0).
        let st = unsafe {
            dxgk_ddi_control_interrupt2(
                ptr,
                DxgkArgControlInterrupt2 {
                    interrupt_type: DXGK_INTERRUPT_CRTC_VSYNC,
                    interrupt_state: 1,
                },
            )
        };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(ctx.bar0_map.read32(RM_INTR_EN1_HEAD0) & VBLANK_BIT, 0);
        assert!(!ctx.display.heads[0].vsync_enabled());
        // Non-CRTC interrupt types stay unimplemented.
        let st = unsafe {
            dxgk_ddi_control_interrupt2(
                ptr,
                DxgkArgControlInterrupt2 {
                    interrupt_type: 1,
                    interrupt_state: 0,
                },
            )
        };
        assert_eq!(st, NtStatus::NOT_IMPLEMENTED.raw());
    }

    #[test]
    fn phase_e_isr_services_vblank_and_queues_dpc() {
        let mut ctx = test_ctx();
        let ptr = std::ptr::from_mut(&mut *ctx).cast();
        QUEUE_CALLS.store(0, Ordering::SeqCst);
        ctx.dxgk_interface.dxgk_cb_queue_dpc = Some(mock_queue_dpc);
        // Nothing pending -> not claimed, no DPC queued.
        assert_eq!(unsafe { dxgk_ddi_interrupt_routine(ptr, 0) }, 0);
        assert_eq!(QUEUE_CALLS.load(Ordering::SeqCst), 0);
        // Vblank pending on head 0 -> serviced, claimed, DPC queued.
        ctx.bar0_map.write32(RM_INTR_STAT_HEAD0, VBLANK_BIT);
        assert_eq!(unsafe { dxgk_ddi_interrupt_routine(ptr, 0) }, 1);
        assert_eq!(QUEUE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(ctx.display_vblank_pending.load(Ordering::SeqCst), 1);
        // W1C clear mask written to EVT space (mock stores the written value).
        assert_eq!(ctx.bar0_map.read32(EVT_STAT_HEAD0), VBLANK_BIT);
        // Blackwell2 retrigger pulsed so the next edge fires.
        assert_eq!(ctx.bar0_map.read32(INTR_RETRIGGER), 1);
        // Status cleared -> not claimed again.
        ctx.bar0_map.write32(RM_INTR_STAT_HEAD0, 0);
        assert_eq!(unsafe { dxgk_ddi_interrupt_routine(ptr, 0) }, 0);
        assert_eq!(QUEUE_CALLS.load(Ordering::SeqCst), 1);
        // Null context is never claimed.
        assert_eq!(
            unsafe { dxgk_ddi_interrupt_routine(core::ptr::null_mut(), 0) },
            0
        );
    }

    #[test]
    fn phase_e_dpc_notifies_vsync_per_head() {
        let mut ctx = test_ctx();
        let ptr = std::ptr::from_mut(&mut *ctx).cast();
        NOTIFY_CALLS.store(0, Ordering::SeqCst);
        NOTIFY_TYPE.store(0, Ordering::SeqCst);
        NOTIFY_SRC.store(0, Ordering::SeqCst);
        ctx.dxgk_interface.dxgk_cb_notify_interrupt = Some(mock_notify_interrupt);
        // Heads 0 and 2 fired (handoff mask from the ISR).
        ctx.display_vblank_pending.store(0b101, Ordering::SeqCst);
        // Merge note: a DPC runs at DISPATCH_LEVEL in production; the
        // game/main host harness asserts TEST_IRQL == 2 on the AtDpcLevel
        // spinlock entry points, so model the DPC IRQL around the call.
        crate::host::set_irql(2);
        unsafe { dxgk_ddi_dpc_routine(ptr) };
        crate::host::set_irql(0);
        assert_eq!(NOTIFY_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(
            NOTIFY_TYPE.load(Ordering::SeqCst),
            DXGK_INTERRUPT_CRTC_VSYNC
        );
        // Phase F: the +0x08 union slot now carries the CrtcVsync arm's
        // VidPnTargetId (WDK doc) instead of the raw head number. With an empty
        // VidPn model the fallback target is CHILD_UID_BASE + head.
        assert_eq!(
            NOTIFY_SRC.load(Ordering::SeqCst),
            nv_win_core::gpu::display::CHILD_UID_BASE + 2
        ); // last notified head's target id
        assert_eq!(ctx.display_vblank_pending.load(Ordering::SeqCst), 0);
        // Nothing pending -> no notifications.
        crate::host::set_irql(2);
        unsafe { dxgk_ddi_dpc_routine(ptr) };
        crate::host::set_irql(0);
        assert_eq!(NOTIFY_CALLS.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod phase_f_present_tests {
    //! Offline tests for the phase-F present path — `DxgkDdiPresent` /
    //! `DxgkDdiPresentToHwQueue` direct flip, the pre-allocated flip-completion
    //! queue, vblank-DPC completion, and `DxgkDdiUpdateActiveVidPnPresentPath`.
    //! No hardware: host mocks only (mock BAR0, pre-allocated pushbuffer
    //! manager, mock dxgkrnl notify callback). Runs under the tests/miniport
    //! `callbacks` target like the phase D/E DDI tests.
    use super::*;
    use crate::disp_channel::{DispChannelManager, DISP_CH_WINDOW};
    use nv_win_abi::wddm::{
        DxgkAllocationList, DxgkArgPresent, DxgkArgUpdateActiveVidPnPresentPath, DxgkPresentFlags,
        Rect, DXGK_PRESENT_ALLOCATION_LIST_ELEMENTS, DXGK_PRESENT_DESTINATION_INDEX,
        DXGK_PRESENT_FLAG_BLT, DXGK_PRESENT_FLAG_COLOR_FILL, DXGK_PRESENT_FLAG_DST_COLOR_KEY,
        DXGK_PRESENT_FLAG_FLIP, DXGK_PRESENT_FLAG_FLIP_STEREO,
        DXGK_PRESENT_FLAG_FLIP_WITH_MULTIPLANE_OVERLAY, DXGK_PRESENT_FLAG_FLIP_WITH_NO_WAIT,
        DXGK_PRESENT_FLAG_LINEAR_TO_SRGB, DXGK_PRESENT_FLAG_REDIRECTED_FLIP,
        DXGK_PRESENT_FLAG_ROTATE, DXGK_PRESENT_FLAG_SRC_COLOR_KEY, DXGK_PRESENT_SOURCE_INDEX,
    };
    use nv_win_core::gpu::display::nvdisp_pushbuf::{WIN_SET_CONTROL, WIN_UPDATE};
    use nv_win_core::gpu::display::vidpn::VidPnModel;
    use nv_win_core::gpu::display::{CHILD_UID_BASE, MAX_DISPLAY_HEADS};
    use nv_win_core::gpu::MmioAccess;

    const WIN_PUT_REG: u32 = 0x0069_0000;
    const FLIP_ADDR: u64 = 0x1_0000_0000;
    const FLIP_SEGMENT: u32 = 1;
    const SRC_HANDLE: u64 = 0xabcd;

    // Mock dxgkrnl notify capture. Only `phase_f_dpc_completes_oldest_flip_on_vblank`
    // uses these statics, so parallel test threads cannot race on them.
    static PF_NOTIFY_CALLS: AtomicU32 = AtomicU32::new(0);
    static PF_NOTIFY_TYPE: AtomicU32 = AtomicU32::new(0);
    static PF_NOTIFY_TARGET: AtomicU32 = AtomicU32::new(0);
    static PF_NOTIFY_ADDR_LO: AtomicU32 = AtomicU32::new(0);
    static PF_NOTIFY_ADDR_HI: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn pf_mock_notify(_h: Handle, data: *mut DxgkArgCbNotifyInterruptData) {
        PF_NOTIFY_CALLS.fetch_add(1, Ordering::SeqCst);
        let d = unsafe { &*data };
        PF_NOTIFY_TYPE.store(d.interrupt_type, Ordering::SeqCst);
        PF_NOTIFY_TARGET.store(d.submission_fence_id, Ordering::SeqCst);
        // The CrtcVsync arm carries the displaying buffer's address at +0x10
        // as the engine_ordinal/_pad1 pair (see `crtc_vsync`).
        PF_NOTIFY_ADDR_LO.store(d.engine_ordinal, Ordering::SeqCst);
        PF_NOTIFY_ADDR_HI.store(d._pad1, Ordering::SeqCst);
    }

    fn mode() -> DisplayMode {
        DisplayMode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pixel: 32,
        }
    }

    fn alloc_entry(handle: u64, segment: u32, address: u64) -> DxgkAllocationList {
        DxgkAllocationList {
            h_device_specific_allocation: handle,
            flags: segment << 1, // WriteOperation=0, SegmentId in bits 1..=5
            _pad: 0,
            address,
        }
    }

    /// Full-source direct-flip allocation list: element 0 always NULL,
    /// element 1 = source with pre-patch info (segment + address), element 2 =
    /// NULL destination (flip semantics per the WDK `DxgkDdiPresent` doc).
    fn flip_entries() -> [DxgkAllocationList; DXGK_PRESENT_ALLOCATION_LIST_ELEMENTS] {
        [
            alloc_entry(0, 0, 0),
            alloc_entry(SRC_HANDLE, FLIP_SEGMENT, FLIP_ADDR),
            alloc_entry(0, 0, 0),
        ]
    }

    fn present_arg(list: *const DxgkAllocationList) -> DxgkArgPresent {
        DxgkArgPresent {
            p_dma_buffer: 0,
            dma_size: 0,
            _pad: 0,
            p_dma_buffer_private_data: 0,
            dma_buffer_private_data_size: 0,
            _pad2: 0,
            p_allocation_list: list as u64,
            p_patch_location_list_out: 0,
            patch_location_list_out_size: 0,
            multipass_offset: 0,
            color: 0,
            dst_rect: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            src_rect: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            sub_rect_cnt: 0,
            p_dst_sub_rects: 0,
            flip_interval: 0,
            flags: DxgkPresentFlags {
                value: DXGK_PRESENT_FLAG_FLIP,
            },
            dma_buffer_segment_id: 0,
            _pad4: 0,
            dma_buffer_physical_address: 0,
            reserved: 0,
            _pad5: 0,
            dma_buffer_gpu_virtual_address: 0,
            num_src_allocations: 1,
            num_dst_allocations: 0,
            private_driver_data_size: 0,
            _pad6: 0,
            p_private_driver_data: 0,
        }
    }

    /// Context mirroring the post-AddDevice state the present path needs: mock
    /// BAR0, pre-allocated display-channel pushbuffers, head 0 with a current
    /// mode, empty VidPn model (head routing falls back to source 0).
    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = std::boxed::Box::into_raw(storage) as *mut WddmAdapterContext;
        unsafe {
            let mut d = DisplayEngine::new();
            d.init_zeroed();
            (&raw mut (*p).display).write(d);
            (&raw mut (*p).vidpn).write(VidPnModel::empty());
            let mut ctx = std::boxed::Box::from_raw(p);
            // A zeroed `Option<ProbedIdentity>` is `Some(zeroed)` (arch_family =
            // Maxwell1); force the Blackwell2 fallback used by the DDIs.
            ctx.adapter.identity = None;
            ctx.state_lock = SpinLock::uninit();
            ctx.state_lock.init();
            ctx.wddm_state.init_zeroed();
            ctx.present_flips = PresentFlipQueue::new();
            ctx.bar0_map = MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
            .expect("host mock BAR0 map");
            ctx.disp_channel = std::boxed::Box::into_raw(std::boxed::Box::new(
                DispChannelManager::offline_manager_for_tests(),
            ));
            ctx.display.heads[0].connected = true;
            ctx.display.heads[0].mode = mode();
            ctx
        }
    }

    fn context_wrapper(adapter: *mut WddmAdapterContext) -> WddmContextWrapper {
        WddmContextWrapper {
            device: 0,
            factory: nv_win_core::wddm_state::context::Factory::Ordinary,
            policy: nv_win_core::wddm_state::context::Policy::default(),
            adapter,
            handle: 1,
            node_ordinal: 0,
            physical_adapter: 0,
        }
    }

    // ---- pure arg-parsing tests ----

    #[test]
    fn phase_f_parse_accepts_full_source_flip() {
        let entries = flip_entries();
        let arg = present_arg(entries.as_ptr());
        let plan = parse_present_flip(&arg, &entries, mode()).expect("direct flip plan");
        assert_eq!(plan.segment, FLIP_SEGMENT);
        assert_eq!(plan.address, FLIP_ADDR);
        // FlipWithNoWait does not block the MMIO flip fast path.
        let mut arg = present_arg(entries.as_ptr());
        arg.flags.value |= DXGK_PRESENT_FLAG_FLIP_WITH_NO_WAIT;
        assert!(parse_present_flip(&arg, &entries, mode()).is_ok());
        // Rects covering the whole head mode count as full-source.
        let mut arg = present_arg(entries.as_ptr());
        arg.src_rect = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        arg.dst_rect = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(parse_present_flip(&arg, &entries, mode()).is_ok());
    }

    #[test]
    fn phase_f_parse_rejects_unsupported_shapes() {
        let entries = flip_entries();
        let base = present_arg(entries.as_ptr());
        let flag_cases: &[(u32, PresentReject)] = &[
            (0, PresentReject::NotFlip),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_BLT,
                PresentReject::Blt,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_COLOR_FILL,
                PresentReject::ColorFill,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_SRC_COLOR_KEY,
                PresentReject::ColorKey,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_DST_COLOR_KEY,
                PresentReject::ColorKey,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_ROTATE,
                PresentReject::Transform,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_LINEAR_TO_SRGB,
                PresentReject::Transform,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_FLIP_STEREO,
                PresentReject::Stereo,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_FLIP_WITH_MULTIPLANE_OVERLAY,
                PresentReject::MultiPlaneOverlay,
            ),
            (
                DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_REDIRECTED_FLIP,
                PresentReject::Redirected,
            ),
        ];
        for (flags, want) in flag_cases {
            let mut arg = base;
            arg.flags.value = *flags;
            assert_eq!(
                parse_present_flip(&arg, &entries, mode()),
                Err(*want),
                "flags {flags:#x}"
            );
        }
        // Classic DMA-buffer present: command generation is not implemented.
        let mut arg = base;
        arg.p_dma_buffer = 0x1000;
        assert_eq!(
            parse_present_flip(&arg, &entries, mode()),
            Err(PresentReject::DmaBufferPresent)
        );
        // Missing or short allocation list.
        let arg = present_arg(core::ptr::null());
        assert_eq!(
            parse_present_flip(&arg, &[], mode()),
            Err(PresentReject::NoAllocationList)
        );
        assert_eq!(
            parse_present_flip(&base, &entries[..2], mode()),
            Err(PresentReject::NoAllocationList)
        );
        // Source handle NULL.
        let mut e = flip_entries();
        e[DXGK_PRESENT_SOURCE_INDEX].h_device_specific_allocation = 0;
        assert_eq!(
            parse_present_flip(&base, &e, mode()),
            Err(PresentReject::NoSource)
        );
        // Destination handle set (blt semantics, not a flip).
        let mut e = flip_entries();
        e[DXGK_PRESENT_DESTINATION_INDEX].h_device_specific_allocation = 0x1234;
        assert_eq!(
            parse_present_flip(&base, &e, mode()),
            Err(PresentReject::HasDestination)
        );
        // Sub-rects.
        let mut arg = base;
        arg.sub_rect_cnt = 1;
        assert_eq!(
            parse_present_flip(&arg, &entries, mode()),
            Err(PresentReject::SubRects)
        );
        // Partial source rect.
        let mut arg = base;
        arg.src_rect = Rect {
            left: 0,
            top: 0,
            right: 960,
            bottom: 540,
        };
        assert_eq!(
            parse_present_flip(&arg, &entries, mode()),
            Err(PresentReject::PartialRect)
        );
        // No pre-patch info: SegmentId == 0 or address == 0.
        let mut e = flip_entries();
        e[DXGK_PRESENT_SOURCE_INDEX].flags = 0;
        assert_eq!(
            parse_present_flip(&base, &e, mode()),
            Err(PresentReject::NoPrePatchInfo)
        );
        let mut e = flip_entries();
        e[DXGK_PRESENT_SOURCE_INDEX].address = 0;
        assert_eq!(
            parse_present_flip(&base, &e, mode()),
            Err(PresentReject::NoPrePatchInfo)
        );
    }

    // ---- flip-completion queue unit tests ----

    #[test]
    fn phase_f_flip_queue_orders_and_completes_oldest() {
        let mut q = PresentFlipQueue::new();
        assert_eq!(q.push(0, 0x1000, 1), Some(1));
        assert_eq!(q.push(1, 0x2000, 1), Some(2));
        assert_eq!(q.push(0, 0x3000, 2), Some(3));
        assert_eq!(q.push(0, 0x4000, 1), None); // depth 3: all slots pending
                                                // Oldest pending flip retires first, filtered per head.
        let r = q.complete_oldest(1).expect("head 1 flip");
        assert_eq!((r.seq, r.address), (2, 0x2000));
        let r = q.complete_oldest(0).expect("head 0 oldest");
        assert_eq!((r.seq, r.address), (1, 0x1000));
        let r = q.complete_oldest(0).expect("head 0 next");
        assert_eq!((r.seq, r.address, r.segment), (3, 0x3000, 2));
        assert!(q.complete_oldest(0).is_none());
        assert!(q.complete_oldest(1).is_none());
        assert_eq!(q.completed, 3);
        // A retired slot frees capacity; rollback frees a still-pending record.
        assert_eq!(q.push(0, 0x5000, 1), Some(4));
        q.rollback(4);
        assert_eq!(q.push(0, 0x6000, 1), Some(5));
        // Rolling back an already-completed seq is a no-op.
        let r = q.complete_oldest(0).expect("seq 5");
        assert_eq!(r.seq, 5);
        q.rollback(5);
        assert!(q.complete_oldest(0).is_none());
        assert_eq!(q.completed, 4);
    }

    // ---- DDI tests with the mock adapter context ----

    #[test]
    fn phase_f_present_full_source_flip_kicks_window_channel_no_alloc() {
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let mut wrapper = context_wrapper(adapter);
        let entries = flip_entries();
        let arg = present_arg(entries.as_ptr());
        let put_before = ctx.bar0_map.read32(WIN_PUT_REG);
        // The flip path is DIRQL-capable: it must not allocate. Arm the host
        // pool-failure hook for the duration of the call, then disarm it so a
        // stale arm cannot fail a later test on this thread.
        crate::host::fail_next_allocation();
        let st = unsafe {
            dxgk_ddi_present(
                std::ptr::from_mut(&mut wrapper).cast(),
                &arg as *const DxgkArgPresent as Pvoid,
            )
        };
        crate::host::fail_allocation(0);
        assert_eq!(st, NtStatus::SUCCESS.raw());
        // Window channel kicked: PUT advanced; stream is a window flip.
        let put = ctx.bar0_map.read32(WIN_PUT_REG);
        assert!(put > put_before && put % 4 == 0);
        let mgr = unsafe { &*ctx.disp_channel };
        let w0 = mgr.test_pushbuf_word(DISP_CH_WINDOW, 0).expect("pb word");
        assert_eq!(w0 & 0xfffc, WIN_SET_CONTROL);
        let tail_hdr = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put as usize - 8)
            .expect("pb word");
        let tail_val = mgr
            .test_pushbuf_word(DISP_CH_WINDOW, put as usize - 4)
            .expect("pb word");
        assert_eq!(tail_hdr & 0xfffc, WIN_UPDATE);
        assert_eq!(tail_val, 0x200);
        // Software head state mirrored + exactly one flip record queued.
        assert_eq!(ctx.display.heads[0].primary_address, FLIP_ADDR);
        assert_eq!(ctx.display.heads[0].primary_segment, FLIP_SEGMENT);
        assert_eq!(ctx.display.heads[0].flip_count, 1);
        assert_eq!(ctx.present_flips.completed, 0);
        let rec = ctx
            .present_flips
            .complete_oldest(0)
            .expect("queued flip record");
        assert_eq!(
            (rec.seq, rec.address, rec.segment),
            (1, FLIP_ADDR, FLIP_SEGMENT)
        );
        assert_eq!(ctx.present_flips.completed, 1);
    }

    #[test]
    fn phase_f_present_rejects_unsupported_shapes_honestly() {
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let mut wrapper = context_wrapper(adapter);
        let entries = flip_entries();
        let put_before = ctx.bar0_map.read32(WIN_PUT_REG);
        let h_ctx = std::ptr::from_mut(&mut wrapper).cast();

        // Blt present -> NOT_SUPPORTED, nothing kicked, nothing queued.
        let mut arg = present_arg(entries.as_ptr());
        arg.flags.value = DXGK_PRESENT_FLAG_FLIP | DXGK_PRESENT_FLAG_BLT;
        let st = unsafe { dxgk_ddi_present(h_ctx, &arg as *const _ as Pvoid) };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());
        assert_eq!(ctx.bar0_map.read32(WIN_PUT_REG), put_before);
        assert!(ctx.present_flips.complete_oldest(0).is_none());

        // Classic DMA-buffer present (pDmaBuffer != NULL) -> NOT_SUPPORTED.
        let mut arg = present_arg(entries.as_ptr());
        arg.p_dma_buffer = 0x1000;
        let st = unsafe { dxgk_ddi_present(h_ctx, &arg as *const _ as Pvoid) };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());
        assert_eq!(ctx.bar0_map.read32(WIN_PUT_REG), put_before);

        // No allocation list -> NOT_SUPPORTED.
        let arg = present_arg(core::ptr::null());
        let st = unsafe { dxgk_ddi_present(h_ctx, &arg as *const _ as Pvoid) };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());

        // Null args -> INVALID_PARAMETER.
        let st = unsafe { dxgk_ddi_present(h_ctx, core::ptr::null_mut()) };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());

        // Null h_context (contextless present not routed yet) -> NOT_SUPPORTED.
        let arg = present_arg(entries.as_ptr());
        let st = unsafe { dxgk_ddi_present(core::ptr::null_mut(), &arg as *const _ as Pvoid) };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());

        // Nothing was ever kicked or queued across all rejections.
        assert_eq!(ctx.bar0_map.read32(WIN_PUT_REG), put_before);
        assert!(ctx.present_flips.complete_oldest(0).is_none());
        assert_eq!(ctx.present_flips.completed, 0);
    }

    #[test]
    fn phase_f_present_to_hw_queue_aliases_direct_flip() {
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let mut hwq = WddmHwQueueWrapper { adapter, handle: 7 };
        let entries = flip_entries();
        let arg = present_arg(entries.as_ptr());
        crate::host::fail_next_allocation();
        let st = unsafe {
            dxgk_ddi_present_to_hw_queue(
                std::ptr::from_mut(&mut hwq).cast(),
                &arg as *const DxgkArgPresent as Pvoid,
            )
        };
        crate::host::fail_allocation(0);
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert!(ctx.bar0_map.read32(WIN_PUT_REG) > 0);
        let rec = ctx
            .present_flips
            .complete_oldest(0)
            .expect("queued flip record");
        assert_eq!((rec.seq, rec.address), (1, FLIP_ADDR));
        // Null queue handle -> INVALID_PARAMETER.
        let st = unsafe {
            dxgk_ddi_present_to_hw_queue(core::ptr::null_mut(), &arg as *const _ as Pvoid)
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());
    }

    #[test]
    fn phase_f_present_queue_full_rejects_fourth_flip() {
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let mut wrapper = context_wrapper(adapter);
        let entries = flip_entries();
        let arg = present_arg(entries.as_ptr());
        let h_ctx = std::ptr::from_mut(&mut wrapper).cast();
        // Depth 3: three flips queue successfully...
        for expected_seq in 1..=3u64 {
            let st = unsafe { dxgk_ddi_present(h_ctx, &arg as *const _ as Pvoid) };
            assert_eq!(st, NtStatus::SUCCESS.raw(), "present seq {expected_seq}");
        }
        let put_after_three = ctx.bar0_map.read32(WIN_PUT_REG);
        assert!(put_after_three > 0);
        // ...the fourth is rejected before any hardware programming.
        let st = unsafe { dxgk_ddi_present(h_ctx, &arg as *const _ as Pvoid) };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());
        assert_eq!(ctx.bar0_map.read32(WIN_PUT_REG), put_after_three);
        // All three records still pending, retired oldest-first.
        for expected_seq in 1..=3u64 {
            let rec = ctx.present_flips.complete_oldest(0).expect("pending flip");
            assert_eq!(rec.seq, expected_seq);
        }
        assert!(ctx.present_flips.complete_oldest(0).is_none());
        assert_eq!(ctx.present_flips.completed, 3);
    }

    #[test]
    fn phase_f_dpc_completes_oldest_flip_on_vblank() {
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let mut wrapper = context_wrapper(adapter);
        let entries = flip_entries();
        let arg = present_arg(entries.as_ptr());
        let h_ctx = std::ptr::from_mut(&mut wrapper).cast();
        // Two flips queued on head 0.
        for _ in 0..2 {
            let st = unsafe { dxgk_ddi_present(h_ctx, &arg as *const _ as Pvoid) };
            assert_eq!(st, NtStatus::SUCCESS.raw());
        }
        PF_NOTIFY_CALLS.store(0, Ordering::SeqCst);
        PF_NOTIFY_TYPE.store(0, Ordering::SeqCst);
        PF_NOTIFY_TARGET.store(0, Ordering::SeqCst);
        PF_NOTIFY_ADDR_LO.store(0, Ordering::SeqCst);
        PF_NOTIFY_ADDR_HI.store(0, Ordering::SeqCst);
        ctx.dxgk_interface.dxgk_cb_notify_interrupt = Some(pf_mock_notify);
        // Vblank on head 0 -> the oldest flip retires and the CrtcVsync notify
        // carries the retired flip's address in the +0x10 slot.
        ctx.display_vblank_pending.store(1, Ordering::SeqCst);
        crate::host::set_irql(2);
        unsafe { dxgk_ddi_dpc_routine(adapter.cast()) };
        crate::host::set_irql(0);
        assert_eq!(PF_NOTIFY_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(
            PF_NOTIFY_TYPE.load(Ordering::SeqCst),
            DXGK_INTERRUPT_CRTC_VSYNC
        );
        // Empty VidPn model -> fallback target id CHILD_UID_BASE + head 0.
        assert_eq!(PF_NOTIFY_TARGET.load(Ordering::SeqCst), CHILD_UID_BASE);
        assert_eq!(PF_NOTIFY_ADDR_LO.load(Ordering::SeqCst), FLIP_ADDR as u32);
        assert_eq!(
            PF_NOTIFY_ADDR_HI.load(Ordering::SeqCst),
            (FLIP_ADDR >> 32) as u32
        );
        // Exactly one record retired; the second flip is still queued.
        assert_eq!(ctx.present_flips.completed, 1);
        let rec = ctx
            .present_flips
            .complete_oldest(0)
            .expect("second flip still queued");
        assert_eq!(rec.seq, 2);
        // Second vblank retires the second flip.
        ctx.display_vblank_pending.store(1, Ordering::SeqCst);
        crate::host::set_irql(2);
        unsafe { dxgk_ddi_dpc_routine(adapter.cast()) };
        crate::host::set_irql(0);
        assert_eq!(PF_NOTIFY_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(ctx.present_flips.completed, 2);
        assert!(ctx.present_flips.complete_oldest(0).is_none());
    }

    #[test]
    fn phase_f_update_active_vid_pn_present_path_reflips_primary() {
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let dev = adapter.cast();
        // No primary flipped yet -> NOT_SUPPORTED (nothing to re-flip).
        let mut arg: DxgkArgUpdateActiveVidPnPresentPath = unsafe { core::mem::zeroed() };
        arg.vid_pn_present_path_info.vid_pn_source_id = 0;
        arg.vid_pn_present_path_info.content_transformation.scaling = 1; // Identity
        arg.vid_pn_present_path_info.content_transformation.rotation = 1; // Identity
        let st =
            unsafe { dxgk_ddi_update_active_vid_pn_present_path(dev, &mut arg as *mut _ as Pvoid) };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());

        // With a stored primary, an identity update re-flips it through the
        // window channel and queues a completion record (no allocation).
        ctx.display.heads[0].primary_segment = FLIP_SEGMENT;
        ctx.display.heads[0].primary_address = FLIP_ADDR;
        let put_before = ctx.bar0_map.read32(WIN_PUT_REG);
        crate::host::fail_next_allocation();
        let st =
            unsafe { dxgk_ddi_update_active_vid_pn_present_path(dev, &mut arg as *mut _ as Pvoid) };
        crate::host::fail_allocation(0);
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert!(ctx.bar0_map.read32(WIN_PUT_REG) > put_before);
        let rec = ctx
            .present_flips
            .complete_oldest(0)
            .expect("queued re-flip record");
        assert_eq!(
            (rec.seq, rec.address, rec.segment),
            (1, FLIP_ADDR, FLIP_SEGMENT)
        );

        // Non-identity scaling -> NOT_SUPPORTED (scaler programming not implemented).
        let mut arg2: DxgkArgUpdateActiveVidPnPresentPath = unsafe { core::mem::zeroed() };
        arg2.vid_pn_present_path_info.vid_pn_source_id = 0;
        arg2.vid_pn_present_path_info.content_transformation.scaling = 3;
        let put_before = ctx.bar0_map.read32(WIN_PUT_REG);
        let st = unsafe {
            dxgk_ddi_update_active_vid_pn_present_path(dev, &mut arg2 as *mut _ as Pvoid)
        };
        assert_eq!(st, NtStatus::NOT_SUPPORTED.raw());
        assert_eq!(ctx.bar0_map.read32(WIN_PUT_REG), put_before);

        // Source id beyond the head count -> INVALID_PARAMETER.
        let mut arg3: DxgkArgUpdateActiveVidPnPresentPath = unsafe { core::mem::zeroed() };
        arg3.vid_pn_present_path_info.vid_pn_source_id = MAX_DISPLAY_HEADS as u32;
        let st = unsafe {
            dxgk_ddi_update_active_vid_pn_present_path(dev, &mut arg3 as *mut _ as Pvoid)
        };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());

        // Null args -> INVALID_PARAMETER.
        let st = unsafe { dxgk_ddi_update_active_vid_pn_present_path(dev, core::ptr::null_mut()) };
        assert_eq!(st, NtStatus::INVALID_PARAMETER.raw());
    }

    /// 0x10E-lesson cap/impl consistency pin (present-honesty, closes the
    /// perf-backlog P7.1 mismatch): the DriverCaps MiscCaps
    /// `SupportContextlessPresent` bit (0x1, +0x240) must be CLEAR while
    /// `dxgk_ddi_present` rejects `h_context == NULL` with NOT_SUPPORTED —
    /// never advertise what the NULL-context path cannot serve. The same
    /// present shape WITH a valid context must succeed, proving the NULL
    /// rejection is specifically the missing NULL-context adapter route
    /// (DXGKARG_PRESENT carries no adapter handle/VidPnSourceId, no global
    /// adapter route exists [A]), not the present shape itself.
    #[test]
    fn phase_f_contextless_present_cap_honesty() {
        // Cap side: MiscCaps @ +0x240 in the DriverCaps QAI buffer, for the
        // default caps and for a verified-GB202 identity — the bit must be
        // clear regardless of identity (honesty is not identity-conditional).
        for identity in [
            None,
            Some(nv_win_core::gpu::ProbedIdentity {
                boot0: 0x1b2000a1,
                boot42: 0x1b2a1000,
                boot_id: nv_win_core::gpu::chip_arch::BootId::decode(0x1b2000a1, 0x1b2a1000),
                arch_family: nv_win_core::gpu::chip_arch::ArchFamily::Blackwell2,
                gsp_abi: nv_win_core::gpu::gsp_rpc::GspAbiVersion::R620,
                gsp_firmware: None,
                pci_device_id: None,
                pci_subsystem_id: None,
            }),
        ] {
            let mut caps_raw = [0u8; 0x250];
            fill_driver_caps_for_model(
                &mut caps_raw,
                nv_win_core::scheduler::capabilities::Capabilities::default(),
                None,
                0x2600,
                identity,
            )
            .unwrap();
            let misc_caps = u32::from_le_bytes(caps_raw[0x240..0x244].try_into().unwrap());
            assert_eq!(
                misc_caps & 0x1,
                0,
                "SupportContextlessPresent must not be advertised (identity {identity:?})"
            );
        }

        // Impl side: NULL context -> NOT_SUPPORTED (defense-in-depth); the
        // identical args with a valid context -> SUCCESS.
        let mut ctx = test_ctx();
        let adapter = std::ptr::from_mut(&mut *ctx);
        let mut wrapper = context_wrapper(adapter);
        let entries = flip_entries();
        let arg = present_arg(entries.as_ptr());
        let st_null = unsafe { dxgk_ddi_present(core::ptr::null_mut(), &arg as *const _ as Pvoid) };
        assert_eq!(st_null, NtStatus::NOT_SUPPORTED.raw());
        assert!(ctx.present_flips.complete_oldest(0).is_none());
        let st_ctx = unsafe {
            dxgk_ddi_present(
                std::ptr::from_mut(&mut wrapper).cast(),
                &arg as *const DxgkArgPresent as Pvoid,
            )
        };
        assert_eq!(st_ctx, NtStatus::SUCCESS.raw());
        assert_eq!(ctx.present_flips.completed, 0);
        assert!(ctx.present_flips.complete_oldest(0).is_some());
    }
}

#[cfg(test)]
mod stage1_10e_tests {
    //! Stage-1 bugcheck 0x10E regression tests (2026-12-18, RTX 5070 Ti GB203
    //! bare metal, MEMORY.DMP at C:\temp\stage1-crash). Evidence chain, root
    //! cause and fix documentation: target/agent-notes/crash-10e.md.
    //! [V] offline host-mock tests only — no hardware, no VM, no driver load.
    use super::*;

    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = std::boxed::Box::into_raw(storage) as *mut WddmAdapterContext;
        unsafe { std::boxed::Box::from_raw(p) }
    }

    /// Every NTSTATUS the BuildPagingBuffer path can produce before the
    /// contract filter (full audit at the fix commit; crash-10e.md §returns):
    /// SUCCESS exits, mutex-acquire UNSUCCESSFUL, NOT_SUPPORTED (MapAperture2
    /// arm, FLUSH_TLB caps gate, UpdatePageTable modes, context_descriptor,
    /// allocation notify), INVALID_PARAMETER (validation paths), NO_MEMORY
    /// (allocation pin/lookup) and INSUFFICIENT_DMA 0xC01E0001 (DMA-full /
    /// paging stop).
    const PRODUCIBLE: &[u32] = &[
        0,          // SUCCESS
        0xc0000001, // STATUS_UNSUCCESSFUL (dispatch/paging mutex acquire)
        0xc00000bb, // STATUS_NOT_SUPPORTED (the stage-1 crash status, Arg3)
        0xc000000d, // STATUS_INVALID_PARAMETER
        0xc0000017, // STATUS_NO_MEMORY
        0xc01e0001, // STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER (must survive)
    ];

    #[test]
    fn contract_filter_never_emits_a_status_dxgmms2_rejects() {
        // Dump-verified dxgmms2 acceptance set (dxgmms2+0xb2074 in MEMORY.DMP):
        // non-negative status or 0xC01E0001; anything else bugchecks 0x10E
        // with Arg1=0xb.
        for &raw in PRODUCIBLE {
            let filtered = paging_contract_status(raw as i32) as u32;
            assert!(
                filtered < 0x8000_0000 || filtered == 0xc01e0001,
                "raw 0x{raw:08x} filtered to 0x{filtered:08x}; dxgmms2 would bugcheck 0x10E Arg1=0xb"
            );
        }
    }

    #[test]
    fn crash_status_not_supported_is_suppressed_to_success() {
        // The exact status that bugchecked stage-1 (Arg3=0xC00000BB) and the
        // other raw local errors must now come back as SUCCESS, matching the
        // stock 14187aa74..ab59 suppression filter (parity.md C10 [D]).
        for raw in [0xc00000bbu32, 0xc000000d, 0xc0000001, 0xc0000017] {
            assert_eq!(
                paging_contract_status(raw as i32),
                NtStatus::SUCCESS.raw(),
                "raw 0x{raw:08x} must be suppressed to SUCCESS"
            );
        }
    }

    #[test]
    fn insufficient_dma_status_and_success_are_preserved() {
        // 0xC01E0001 is the one negative status dxgmms2 accepts (retry with a
        // larger DMA buffer); the filter must not suppress it or success.
        assert_eq!(
            paging_contract_status(0xc01e0001u32 as i32) as u32,
            0xc01e0001
        );
        assert_eq!(
            paging_contract_status(NtStatus::SUCCESS.raw()),
            NtStatus::SUCCESS.raw()
        );
    }

    /// Reviewer O-1 pin (additive): `outer` preserves 0xC01E0102 (stock
    /// 621.01 14187aa74..ab59, parity.md C10 [D]), but that status is
    /// OUTSIDE the dump-verified dxgmms2 accepted set on this host build
    /// (non-negative or 0xC01E0001 only — crash-10e.md §1.2). No current
    /// BuildPagingBuffer path produces it (the PRODUCIBLE audit above
    /// excludes it). This pins the current behavior so that producing the
    /// status or dropping it from the preserve-set is a deliberate change,
    /// never a silent one.
    #[test]
    fn c01e0102_preserved_but_outside_the_dump_verified_set() {
        const C01E0102: u32 = 0xc01e0102;
        // Current behavior: preserved by the contract filter.
        assert_eq!(paging_contract_status(C01E0102 as i32) as u32, C01E0102);
        // ...but outside the dump-verified dxgmms2 accepted set.
        assert!(C01E0102 >= 0x8000_0000 && C01E0102 != 0xc01e0001);
        // ...and not producible by any current path.
        assert!(!PRODUCIBLE.contains(&C01E0102));
    }

    /// Incident shape: an adapter whose probed identity is outside the
    /// verified GB202/R620 set (the dump card is GB203 chip 0x1b3) keeps
    /// default preemption_caps, so the FLUSH_TLB gate in page_table::flush
    /// fails. dxgmms2 issued exactly this request before the bugcheck (dump
    /// Arg2 = DXGKARG_BUILDPAGINGBUFFER: operation 12, VA range
    /// [0x10000,0x11000), private size 0x1190, DMA size 0x20000). The DDI must
    /// now return a contract-valid status instead of raw STATUS_NOT_SUPPORTED.
    #[test]
    fn flush_tlb_on_unservable_caps_returns_contract_valid_status() {
        let mut ctx = test_ctx();
        ctx.access.bind();
        let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        arg.operation = 12; // DXGK_OPERATION_FLUSH_TLB (dump Arg2+0x1c)
        arg.h_system_context = 0x1000 as Pvoid; // non-null; gate returns first
        arg.dma_size = 0x20000;
        arg.dma_buffer_private_data_size = 0x1190;
        arg.payload[1] = 0xf86d0f000; // root_segment_offset (dump Arg2+0x30)
        arg.payload[3] = 0x10000; // start_virtual_address (dump Arg2+0x40)
        arg.payload[4] = 0x11000; // end_virtual_address (dump Arg2+0x48)
        let dev = &mut *ctx as *mut WddmAdapterContext as Pvoid;
        let st = unsafe { dxgk_ddi_build_paging_buffer(dev, &mut arg as *mut _ as Pvoid) };
        assert_eq!(
            st,
            NtStatus::SUCCESS.raw(),
            "FLUSH_TLB on unservable caps must be suppressed to SUCCESS, not 0x{st:08x}"
        );
        assert_ne!(st as u32, 0xc00000bb);
    }

    #[test]
    fn null_and_unbound_exits_stay_success() {
        // Pre-existing early exits are already contract-valid and unchanged.
        let st =
            unsafe { dxgk_ddi_build_paging_buffer(core::ptr::null_mut(), core::ptr::null_mut()) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        let mut ctx = test_ctx();
        let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        arg.operation = 12;
        // h_system_context null -> early SUCCESS exit.
        let dev = &mut *ctx as *mut WddmAdapterContext as Pvoid;
        let st = unsafe { dxgk_ddi_build_paging_buffer(dev, &mut arg as *mut _ as Pvoid) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
    }

    /// Stage-1 fix (c) predicate: default capabilities (any identity outside
    /// the verified GB202/R620 producer) are not flush-servable; the GB202
    /// boot identity (architecture 0x1b0) populates both flags.
    #[test]
    fn paging_flush_servable_matches_the_verified_producer() {
        use nv_win_core::scheduler::capabilities::Capabilities;
        let default = Capabilities::default();
        assert!(!default.paging_flush_servable());
        let mut gb202 = Capabilities::default();
        gb202.update_architecture(0x1b0, 2);
        assert!(gb202.paging_flush_servable());
        // architecture 0x170 implementation < 2 sets neither flag.
        let mut old = Capabilities::default();
        old.update_architecture(0x170, 1);
        assert!(!old.paging_flush_servable());
    }

    /// Stage-1 fix (b)/(c) identity shapes, taken from the crash klog
    /// (ProbeOK a=0x1b3000a1 b=0x1b3a1000 c=0x1b3 = GB203) and the verified
    /// GB202 baseline (boot42 0x1b2a1000). native_preemption_for_model only
    /// populates caps for chip 0x1b2 + R620, so the GB203 shape must stay
    /// non-servable and the GB202 shape must be servable.
    #[test]
    fn start_device_paging_gate_identity_shapes() {
        use nv_win_core::gpu::chip_arch::{ArchFamily, BootId};
        use nv_win_core::gpu::gsp_rpc::GspAbiVersion;
        use nv_win_core::gpu::ProbedIdentity;
        use nv_win_core::settings::PreemptionSettings;

        let identity = |boot0: u32, boot42: u32| ProbedIdentity {
            boot0,
            boot42,
            boot_id: BootId::decode(boot0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: None,
            pci_device_id: None,
            pci_subsystem_id: None,
        };
        let gb203 = identity(0x1b3000a1, 0x1b3a1000);
        assert_eq!(gb203.boot_id.chip_id, 0x1b3);
        let caps = nv_win_core::rmapi::native_preemption_for_model(
            gb203,
            PreemptionSettings::default(),
            0x2600,
        );
        assert!(
            !caps.paging_flush_servable(),
            "GB203 must not pass the StartDevice paging gate"
        );

        let gb202 = identity(0x1b2000a1, 0x1b2a1000);
        assert_eq!(gb202.boot_id.chip_id, 0x1b2);
        let caps = nv_win_core::rmapi::native_preemption_for_model(
            gb202,
            PreemptionSettings::default(),
            0x2600,
        );
        assert!(
            caps.paging_flush_servable(),
            "GB202/R620 must keep passing the StartDevice paging gate"
        );
    }

    /// Stage-1 fix (b) error mapping: the observed display-alloc failure
    /// (DispInit a=0xffff = NV_ERR_GENERIC after GSP-RM status 0x36) must
    /// surface as a proper error NTSTATUS from StartDevice, and the paging
    /// gate returns STATUS_NOT_SUPPORTED.
    #[test]
    fn start_device_failure_statuses_are_proper_errors() {
        use nv_win_core::gpu::display::channels::NV_ERR_GENERIC;
        assert_eq!(NV_ERR_GENERIC.0, 0xffff);
        assert_eq!(
            NtStatus::from_nv_status(NV_ERR_GENERIC),
            NtStatus::UNSUCCESSFUL
        );
        assert_eq!(
            NtStatus::from_nv_status(nv_win_abi::NvStatus::NOT_SUPPORTED),
            NtStatus::NOT_SUPPORTED
        );
        assert!(NtStatus::from_nv_status(NV_ERR_GENERIC).raw() < 0);
        assert!(NtStatus::NOT_SUPPORTED.raw() < 0);
    }

    /// Preflight selfcheck finding F-3 (stage-1 incident class,
    /// defense-in-depth): the StartDevice clean-fail status guard. Without
    /// it, `from_nv_status(NvStatus::OK)` = SUCCESS would let a clean-fail
    /// exit report a torn-down adapter as started — the exact 2026-12-18
    /// incident shape. Pin: across the entire carried-NvStatus space the
    /// guard never yields SUCCESS or any non-failure NTSTATUS, and the
    /// substitution choice is the deliberate STATUS_UNSUCCESSFUL (WDK
    /// DxgkDdiStartDevice contract: failure returns are Ntstatus.h error
    /// codes; same choice as start_gsp / the boot_probe-None exit / the
    /// from_nv_status catch-all).
    #[test]
    fn start_device_clean_fail_guard_never_returns_success() {
        use nv_win_core::gpu::display::channels::NV_ERR_GENERIC;
        // The hazard itself: OK maps to SUCCESS without the guard.
        assert_eq!(
            NtStatus::from_nv_status(nv_win_abi::NvStatus::OK),
            NtStatus::SUCCESS
        );
        assert_eq!(
            start_device_clean_fail_status(nv_win_abi::NvStatus::OK),
            NtStatus::UNSUCCESSFUL
        );
        // Every NvStatus value any clean-fail exit can carry — all named
        // variants plus the observed 0xffff and arbitrary raw values —
        // must map to a valid failure NTSTATUS (raw < 0).
        for raw in [
            0u32,       // OK (the F-3 hazard)
            0x1a,       // INSUFFICIENT_RESOURCES
            0x1f,       // INVALID_ARGUMENT
            0x22,       // INVALID_CLASS
            0x23,       // INVALID_CLIENT
            0x25,       // INVALID_DATA
            0x2f,       // INVALID_LOCK_STATE
            0x33,       // INVALID_OBJECT_HANDLE
            0x57,       // OBJECT_NOT_FOUND
            0x56,       // NOT_SUPPORTED
            0x63,       // STATE_IN_USE
            0x65,       // TIMEOUT
            0xffff,     // NV_ERR_GENERIC (the observed DispInit status)
            0xdeadbeef, // arbitrary unmapped raw value
            u32::MAX,
        ] {
            let st = start_device_clean_fail_status(nv_win_abi::NvStatus(raw));
            assert!(
                st.raw() < 0,
                "NvStatus 0x{raw:08x} mapped to non-failure 0x{:08x}",
                st.raw() as u32
            );
        }
        // Error statuses keep their deliberate mappings (unchanged behavior).
        assert_eq!(
            start_device_clean_fail_status(NV_ERR_GENERIC),
            NtStatus::UNSUCCESSFUL
        );
        assert_eq!(
            start_device_clean_fail_status(nv_win_abi::NvStatus::NOT_SUPPORTED),
            NtStatus::NOT_SUPPORTED
        );
        assert_eq!(
            start_device_clean_fail_status(nv_win_abi::NvStatus::INSUFFICIENT_RESOURCES),
            NtStatus::INSUFFICIENT_RESOURCES
        );
        assert_eq!(
            start_device_clean_fail_status(nv_win_abi::NvStatus::INVALID_ARGUMENT),
            NtStatus::INVALID_PARAMETER
        );
        // NTSTATUS-level guard (resources.decode Err exit): any non-failure
        // status in, STATUS_UNSUCCESSFUL out; failures pass through.
        assert_eq!(
            start_device_fail_ntstatus(NtStatus::SUCCESS),
            NtStatus::UNSUCCESSFUL
        );
        assert_eq!(
            start_device_fail_ntstatus(NtStatus::PENDING),
            NtStatus::UNSUCCESSFUL
        );
        assert_eq!(
            start_device_fail_ntstatus(NtStatus::NOT_SUPPORTED),
            NtStatus::NOT_SUPPORTED
        );
        assert_eq!(
            start_device_fail_ntstatus(NtStatus::INSUFFICIENT_RESOURCES),
            NtStatus::INSUFFICIENT_RESOURCES
        );
    }

    /// F-3 exit-path pin with mocked failures: drive the exact DispFail
    /// clean-fail exit decision (`disp_alloc_clean_fail_exit`, the function
    /// `dxgk_ddi_start_device` uses at the carry site) across the full
    /// `allocate_live` outcome space. Every outcome that takes the exit
    /// must return a valid failure NTSTATUS — including the
    /// `res == OK && !ready` regression shape that would recreate the
    /// stage-1 SUCCESS-on-half-initialized-adapter incident.
    #[test]
    fn disp_fail_exit_never_returns_success_for_any_mocked_outcome() {
        use nv_win_core::gpu::display::channels::NV_ERR_GENERIC;
        let outcomes = [
            nv_win_abi::NvStatus::OK,
            NV_ERR_GENERIC,
            nv_win_abi::NvStatus::INSUFFICIENT_RESOURCES,
            nv_win_abi::NvStatus::NOT_SUPPORTED,
            nv_win_abi::NvStatus::INVALID_ARGUMENT,
            nv_win_abi::NvStatus::TIMEOUT,
            nv_win_abi::NvStatus(0xdeadbeef),
        ];
        for res in outcomes {
            for ready in [false, true] {
                match disp_alloc_clean_fail_exit(res, ready) {
                    Some(st) => assert!(
                        st.raw() < 0,
                        "DispFail exit with res=0x{:08x} ready={ready} returned \
                         non-failure 0x{:08x}",
                        res.0,
                        st.raw() as u32
                    ),
                    None => assert!(
                        res == nv_win_abi::NvStatus::OK && ready,
                        "exit skipped for res=0x{:08x} ready={ready}",
                        res.0
                    ),
                }
            }
        }
        // The exact F-3 hazard shape: OK carried with ready == false (a
        // future allocate_live regression) fails with a deliberate error.
        assert_eq!(
            disp_alloc_clean_fail_exit(nv_win_abi::NvStatus::OK, false),
            Some(NtStatus::UNSUCCESSFUL)
        );
        // Today's verified invariant (allocate_live returns OK only when
        // ready, disp_channel.rs:420/596): OK + ready continues startup.
        assert_eq!(
            disp_alloc_clean_fail_exit(nv_win_abi::NvStatus::OK, true),
            None
        );
        // The observed stage-1 shape (DispInit 0xffff after the DispAlEr
        // 0x36 rejection) keeps its deliberate UNSUCCESSFUL mapping, and
        // NOT_SUPPORTED keeps its own status.
        assert_eq!(
            disp_alloc_clean_fail_exit(NV_ERR_GENERIC, false),
            Some(NtStatus::UNSUCCESSFUL)
        );
        assert_eq!(
            disp_alloc_clean_fail_exit(nv_win_abi::NvStatus::NOT_SUPPORTED, false),
            Some(NtStatus::NOT_SUPPORTED)
        );
    }

    /// Stage-1 honesty item: QAITYPE 47 (`DXGKQAITYPE_64BITONLYCAPS`) was
    /// refused via the generic `_ => NOT_SUPPORTED` fallthrough (stage-1 klog
    /// `QaiErr a=0x2f c=0xc00000bb`). It now has a named, documented arm with
    /// identical behavior — the refusal is explicit, not a silent fallthrough.
    /// [D crash-10e.md] [WDK d3dkmddi.h: DXGKQAITYPE_64BITONLYCAPS = 47]
    #[test]
    fn qaitype_47_64bitonlycaps_has_named_not_supported_arm() {
        // The ABI enum now names type 47 instead of leaving it unmapped.
        assert_eq!(
            QueryAdapterInfoType::from_raw(47),
            Some(QueryAdapterInfoType::Wddm64BitOnlyCaps)
        );
        // Behavior is unchanged: still STATUS_NOT_SUPPORTED (0xC00000BB), the
        // exact status the stage-1 klog recorded for this query.
        assert_eq!(NtStatus::NOT_SUPPORTED.raw() as u32, 0xc00000bb);
        // The named variant round-trips through its raw value.
        assert_eq!(QueryAdapterInfoType::Wddm64BitOnlyCaps as u32, 47);
    }
}

#[cfg(test)]
mod p1a_poller_wakeup_tests {
    //! P1a KEVENT poller-wakeup offline sim tests [V] (roadmap
    //! `GAMING_PERF_ROADMAP_MISTRAL_VIBE.md` §P1 quick win). Host-mock
    //! simulation only — no hardware, no VM, no driver load (AGENTS.md §2
    //! respected). The live wakeup-latency win (< 5 µs vs up to 15.6 ms
    //! timer-tick jitter) remains [A] until a live measurement window.
    use super::*;
    use crate::host::{set_irql, trace_begin, trace_end};

    /// Zeroed adapter storage with the typed fields the submit paths touch
    /// initialized (mirrors contracts.rs `with_adapter`, plus a live
    /// `hw_exec` so the submit DDIs pass their null checks).
    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let mut storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = storage.as_mut_ptr();
        let mut ctx = unsafe {
            (&raw mut (*p).dxgk_interface).write(DxgkInterface::empty());
            (&raw mut (*p).state_lock).write(SpinLock::uninit());
            (&raw mut (*p).bar0_map).write(MappedBar0::unmapped());
            (&raw mut (*p).adapter).write(GpuAdapter::new_added());
            (&raw mut (*p).rm_server).write(RmServer::new());
            (&raw mut (*p).device_group).write(rm_pool::DeviceGroup::default());
            (&raw mut (*p).wddm_state).write(WddmState::new());
            (&raw mut (*p).display).write(DisplayEngine::new());
            storage.assume_init()
        };
        unsafe {
            ctx.state_lock.init();
            ctx.dispatch_mutex.init();
            ctx.paging_mutex.init();
            ctx.paging_events.init();
            ctx.hw_exec = HwExecManager::alloc_uninit();
        }
        assert!(!ctx.hw_exec.is_null());
        ctx
    }

    fn free_ctx(mut ctx: std::boxed::Box<WddmAdapterContext>) {
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = core::ptr::null_mut();
    }

    fn event_addr(ctx: &WddmAdapterContext) -> usize {
        core::ptr::addr_of!(ctx.poller_event) as usize
    }

    #[test]
    fn idle_wait_timeout_fallback_and_signal_wakeup() {
        // Sim semantics pinned against the host mock: with no pending
        // signal the bounded wait reports STATUS_TIMEOUT (0x102) — the
        // poller then re-scans, so the periodic fallback poll still
        // happens; after one KeSetEvent the next wait returns
        // STATUS_SUCCESS immediately (wakeup on enqueue), and the
        // auto-reset event consumes the signal so a further wait times
        // out again (no double-signal storm, no lost wakeup).
        let ctx = test_ctx();
        let ev = event_addr(&ctx);
        trace_begin();
        let st1 = unsafe { poller_idle_wait(&ctx) };
        signal_poller_wakeup(&ctx);
        let st2 = unsafe { poller_idle_wait(&ctx) };
        let st3 = unsafe { poller_idle_wait(&ctx) };
        let trace = trace_end();
        assert_eq!(st1, 0x102, "unsignaled bounded wait must time out");
        assert_eq!(st2, 0, "signaled wait must wake immediately");
        assert_eq!(st3, 0x102, "auto-reset must consume the one signal");
        assert_eq!(
            trace
                .iter()
                .map(|e| (e.0, e.1))
                .collect::<std::vec::Vec<_>>(),
            [(9, ev), (7, ev), (9, ev), (9, ev)],
            "wait/set/wait/wait must all target the poller event address"
        );
        free_ctx(ctx);
    }

    #[test]
    fn double_signal_collapses_to_one_wakeup() {
        // Two enqueues while the poller is awake must not queue two
        // wakeups: the auto-reset event collapses them into one pending
        // signal, and the poller's full re-scan sees both enqueues.
        let ctx = test_ctx();
        signal_poller_wakeup(&ctx);
        signal_poller_wakeup(&ctx);
        let st1 = unsafe { poller_idle_wait(&ctx) };
        let st2 = unsafe { poller_idle_wait(&ctx) };
        assert_eq!((st1, st2), (0, 0x102));
        free_ctx(ctx);
    }

    #[test]
    fn signal_is_legal_at_dispatch_level() {
        // The enqueue sites run inside `state_lock` (raised to
        // DISPATCH_LEVEL); the host KeSetEvent mock asserts IRQL <= 2 and
        // Wait = FALSE, pinning the WDK `KeSetEvent` contract in sim.
        let ctx = test_ctx();
        set_irql(2);
        signal_poller_wakeup(&ctx);
        set_irql(0);
        assert_eq!(unsafe { poller_idle_wait(&ctx) }, 0);
        free_ctx(ctx);
    }

    #[test]
    fn legacy_submit_deferred_enqueue_signals_poller() {
        // Hold gsp_lock so `try_acquire` fails -> owner None -> defer=true,
        // driving `dxgk_ddi_submit_command` down the shared-FIFO enqueue
        // path (start == end -> sub_len 0 -> no GP entry, still enqueued).
        let mut ctx = test_ctx();
        let ev = event_addr(&ctx);
        // Raw-pointer reborrow so the guard does not tie up the `ctx`
        // borrow across the DDI calls below.
        let held = GspLockGuard::acquire(unsafe { &*core::ptr::addr_of!(ctx.gsp_lock) });
        let mut arg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        arg.submission_fence_id = 1;
        arg.node_ordinal = 0;
        arg.engine_ordinal = 0;
        trace_begin();
        let st = unsafe { dxgk_ddi_submit_command(core::ptr::from_mut(&mut *ctx).cast(), &arg) };
        let trace = trace_end();
        drop(held);
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1, "slot enqueued");
        assert!(
            trace.iter().any(|e| (e.0, e.1) == (7, ev)),
            "legacy enqueue must KeSetEvent the poller event; trace: {trace:?}"
        );
        // The poller's next idle wait consumes that signal immediately.
        assert_eq!(unsafe { poller_idle_wait(&ctx) }, 0);
        free_ctx(ctx);
    }

    #[test]
    fn virtual_submit_deferred_enqueue_signals_poller() {
        // First enqueue via the legacy path (tail 0 -> 1); the virtual
        // submit then observes head != tail and takes its own deferred
        // enqueue path, which must also signal the poller event.
        let mut ctx = test_ctx();
        let ev = event_addr(&ctx);
        let held = GspLockGuard::acquire(unsafe { &*core::ptr::addr_of!(ctx.gsp_lock) });
        let mut larg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        larg.submission_fence_id = 1;
        assert_eq!(
            unsafe { dxgk_ddi_submit_command(core::ptr::from_mut(&mut *ctx).cast(), &larg) },
            NtStatus::SUCCESS.raw()
        );
        let mut private = [0u8; 0x10];
        let mut varg: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
        varg.dma_buffer_private_data = core::ptr::from_mut(&mut private).cast();
        varg.dma_buffer_private_data_size = 0x10;
        varg.submission_fence_id = 2;
        varg.flags = 0x40; // contextless: h_context may be NULL
        varg.node_ordinal = 0;
        varg.engine_ordinal = 0;
        trace_begin();
        let st = unsafe {
            dxgk_ddi_submit_command_virtual(core::ptr::from_mut(&mut *ctx).cast(), &varg)
        };
        let trace = trace_end();
        drop(held);
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(
            ctx.d3d_q_tail.load(Ordering::Acquire),
            2,
            "second slot enqueued"
        );
        assert!(
            trace.iter().any(|e| (e.0, e.1) == (7, ev)),
            "virtual enqueue must KeSetEvent the poller event; trace: {trace:?}"
        );
        free_ctx(ctx);
    }
}

#[cfg(test)]
mod p01_perf_counter_tests {
    //! P0.1 perf-counter site-wiring tests [V] — host-mock sim only; no
    //! hardware, no VM, no driver load (AGENTS.md §2). Counter statics are
    //! shared with `klog::perf_tests`, so every test serializes on
    //! `klog::perf::TEST_LOCK` and restores production defaults on drop.
    use super::*;
    use crate::host::set_irql;
    use crate::klog::perf;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        perf::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            // Restore the host-test default (gate off) for other tests.
            perf::set_enabled(false);
            perf::set_sample_every(1000);
            perf::clear();
        }
    }

    fn read_u64(buf: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
    }

    fn snapshot() -> [u8; perf::SNAPSHOT_BYTES] {
        let mut buf = [0u8; perf::SNAPSHOT_BYTES];
        assert_eq!(perf::read_into(&mut buf), Some(perf::SNAPSHOT_BYTES));
        buf
    }

    /// Same fixture shape as the P1a tests: zeroed adapter storage with the
    /// typed fields the submit paths touch, plus a live zeroed `hw_exec`.
    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let mut storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = storage.as_mut_ptr();
        let mut ctx = unsafe {
            (&raw mut (*p).dxgk_interface).write(DxgkInterface::empty());
            (&raw mut (*p).state_lock).write(SpinLock::uninit());
            (&raw mut (*p).bar0_map).write(MappedBar0::unmapped());
            (&raw mut (*p).adapter).write(GpuAdapter::new_added());
            (&raw mut (*p).rm_server).write(RmServer::new());
            (&raw mut (*p).device_group).write(rm_pool::DeviceGroup::default());
            (&raw mut (*p).wddm_state).write(WddmState::new());
            (&raw mut (*p).display).write(DisplayEngine::new());
            storage.assume_init()
        };
        unsafe {
            ctx.state_lock.init();
            ctx.dispatch_mutex.init();
            ctx.paging_mutex.init();
            ctx.paging_events.init();
            ctx.hw_exec = HwExecManager::alloc_uninit();
        }
        assert!(!ctx.hw_exec.is_null());
        ctx
    }

    fn free_ctx(mut ctx: std::boxed::Box<WddmAdapterContext>) {
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = core::ptr::null_mut();
    }

    /// Drives `dxgk_ddi_submit_command` down the deferred FIFO enqueue path
    /// (gsp_lock held -> owner None -> defer = true), like the P1a tests.
    fn drive_deferred_legacy_submit(ctx: &mut WddmAdapterContext, fence: u32) -> NtStatusRaw {
        let held = GspLockGuard::acquire(unsafe { &*core::ptr::addr_of!(ctx.gsp_lock) });
        let mut arg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        arg.submission_fence_id = fence;
        arg.node_ordinal = 0;
        arg.engine_ordinal = 0;
        let st = unsafe { dxgk_ddi_submit_command(core::ptr::from_mut(ctx).cast(), &arg) };
        drop(held);
        st
    }

    #[test]
    fn submit_path_counts_samples_and_enqueue_handoff() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        perf::set_enabled(true);
        perf::set_sample_every(1);
        let mut ctx = test_ctx();
        assert_eq!(
            drive_deferred_legacy_submit(&mut ctx, 1),
            NtStatus::SUCCESS.raw()
        );
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1, "slot enqueued");
        // Enqueue stamp landed on slot 0 before the tail publish.
        assert!(
            ctx.d3d_q[0].enqueued_at.load(Ordering::Relaxed) != 0,
            "sampled enqueue must stamp the slot"
        );
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x28), 1, "submits_total counted");
        assert_eq!(read_u64(&buf, 0x50), 1, "submit_cpu_ns sampled once");
        assert!(
            read_u64(&buf, 0x60) >= 1,
            "state_lock_wait_ns sampled at the timed submit-path lock"
        );
        // Dispatch-side consume of the stamped slot.
        record_dispatch_perf(&ctx.d3d_q[0]);
        assert_eq!(
            ctx.d3d_q[0].enqueued_at.load(Ordering::Relaxed),
            0,
            "dispatch consumed the stamp"
        );
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x80), 1, "enqueue_to_dispatch_us sampled");
        free_ctx(ctx);
    }

    #[test]
    fn gate_off_zero_counter_activity_at_sites() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        perf::set_enabled(false);
        let mut ctx = test_ctx();
        assert_eq!(
            drive_deferred_legacy_submit(&mut ctx, 1),
            NtStatus::SUCCESS.raw(),
            "submit still works with the gate off"
        );
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1);
        assert_eq!(
            ctx.d3d_q[0].enqueued_at.load(Ordering::Relaxed),
            0,
            "no stamp while disabled"
        );
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x28), 0, "no submit counted while disabled");
        assert_eq!(read_u64(&buf, 0x50), 0, "no submit_cpu samples");
        assert_eq!(read_u64(&buf, 0x60), 0, "no lock-wait samples");
        assert_eq!(read_u32(&buf, 0x08), 0, "enabled field reads 0");
        free_ctx(ctx);
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    #[test]
    fn flush_tlb_counts_and_samples() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        perf::set_enabled(true);
        perf::set_sample_every(1);
        let mut ctx = test_ctx();
        // Host-mock BAR0: MmMapIoSpace backs the mapping with real memory, so
        // the flush's MMIO reads/writes are ordinary volatile accesses (the
        // mock memory stays zero except where the flush itself writes).
        ctx.bar0_map = unsafe {
            MappedBar0::map(nv_win_abi::wddm::PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x800000,
            })
        }
        .expect("host mock BAR0 map");
        crate::hw_exec::flush_tlb_gb202(&mut ctx.bar0_map);
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x40), 1, "tlb_flushes_total counted");
        assert_eq!(read_u64(&buf, 0x70), 1, "flush_tlb_ns sampled once");
        assert!(read_u64(&buf, 0x68) > 0, "flush latency measured");
        unsafe { ctx.bar0_map.unmap() };
        free_ctx(ctx);
    }

    #[test]
    fn vblank_dpc_counts_present_flip_completion() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        perf::set_enabled(true);
        perf::set_sample_every(1);
        let mut ctx = test_ctx();
        ctx.present_flips = PresentFlipQueue::new();
        // Sampled push stamps the flip record's enqueue time.
        ctx.present_flips
            .push(0, 0x1_0000_0000, 1)
            .expect("flip queued");
        ctx.display_vblank_pending.store(1, Ordering::SeqCst);
        // The DPC runs at DISPATCH_LEVEL in production; the host harness
        // asserts TEST_IRQL == 2 on the AtDpcLevel entry points.
        set_irql(2);
        unsafe { dxgk_ddi_dpc_routine(core::ptr::from_mut(&mut *ctx).cast()) };
        set_irql(0);
        assert_eq!(ctx.present_flips.completed, 1, "flip retired by the DPC");
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x38), 1, "vblank_wait_count incremented");
        assert_eq!(
            read_u64(&buf, 0xB0),
            1,
            "present_to_flip_complete_us sampled once"
        );
        free_ctx(ctx);
    }

    #[test]
    fn doorbell_observation_handoff() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        perf::set_enabled(true);
        perf::set_sample_every(1);
        let ctx = test_ctx();
        let hw = unsafe { &*ctx.hw_exec };
        let ch = &hw.channels[0];
        // Stamp a doorbell time (as submit_async_ex/publish_group_sync do
        // when the gate fires), then consume it at the observation site.
        let t0 = perf::now_ticks();
        ch.last_doorbell_at.store(t0, Ordering::Relaxed);
        observe_completion_perf(ch);
        assert_eq!(
            ch.last_doorbell_at.load(Ordering::Relaxed),
            0,
            "doorbell stamp consumed"
        );
        assert!(
            ch.last_observed_at.load(Ordering::Relaxed) != 0,
            "observation time published for the notify handoff"
        );
        let buf = snapshot();
        assert_eq!(read_u64(&buf, 0x90), 1, "doorbell_to_complete_us sampled");
        // Retire-side consume of the observation timestamp.
        let mut newest = 0u64;
        consume_observation_perf(ch, &mut newest);
        assert!(newest != 0, "retire consumed the observation time");
        assert_eq!(ch.last_observed_at.load(Ordering::Relaxed), 0);
        // No pending stamp -> the observation site is a no-op (one load).
        observe_completion_perf(ch);
        let buf = snapshot();
        assert_eq!(
            read_u64(&buf, 0x90),
            1,
            "no double sample without a pending stamp"
        );
        free_ctx(ctx);
    }
}

#[cfg(test)]
mod p6_log_gating_tests {
    //! P6 factor 3 — hot-path log gating offline tests [V] (roadmap
    //! §P6.5). Host-mock sim only — no hardware, no VM, no driver load
    //! (AGENTS.md §2). Serializes on `klog::perf::TEST_LOCK` because the
    //! perf gate is thread-local in test builds and the klog ring is
    //! global.
    use super::*;
    use crate::klog::perf;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        perf::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            perf::set_enabled(false);
            perf::set_sample_every(1000);
            perf::clear();
        }
    }

    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let mut storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = storage.as_mut_ptr();
        let mut ctx = unsafe {
            (&raw mut (*p).dxgk_interface).write(DxgkInterface::empty());
            (&raw mut (*p).state_lock).write(SpinLock::uninit());
            (&raw mut (*p).bar0_map).write(MappedBar0::unmapped());
            (&raw mut (*p).adapter).write(GpuAdapter::new_added());
            (&raw mut (*p).rm_server).write(RmServer::new());
            (&raw mut (*p).device_group).write(rm_pool::DeviceGroup::default());
            (&raw mut (*p).wddm_state).write(WddmState::new());
            (&raw mut (*p).display).write(DisplayEngine::new());
            storage.assume_init()
        };
        unsafe {
            ctx.state_lock.init();
            ctx.dispatch_mutex.init();
            ctx.paging_mutex.init();
            ctx.paging_events.init();
            ctx.hw_exec = HwExecManager::alloc_uninit();
        }
        assert!(!ctx.hw_exec.is_null());
        ctx
    }

    fn free_ctx(mut ctx: std::boxed::Box<WddmAdapterContext>) {
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = core::ptr::null_mut();
    }

    /// Counts klog lines carrying the exact tag `tag` (space-delimited).
    fn count_tag(tag: &[u8]) -> usize {
        let mut buf = [0u8; 4096];
        let n = klog::read_into(&mut buf);
        let hay = &buf[..n];
        let mut needle = std::vec::Vec::new();
        needle.push(b' ');
        needle.extend_from_slice(tag);
        needle.push(b' ');
        hay.windows(needle.len())
            .filter(|w| *w == needle.as_slice())
            .count()
    }

    #[test]
    fn submit_log_sampled_follows_perf_gate() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        // Gate disabled: never sampled (one relaxed load per call).
        perf::set_enabled(false);
        for _ in 0..64 {
            assert!(!submit_log_sampled(), "disabled gate must never sample");
        }
        // Enabled with sample_every=1: every call sampled.
        perf::set_enabled(true);
        perf::set_sample_every(1);
        perf::clear();
        for _ in 0..8 {
            assert!(submit_log_sampled(), "sample_every=1 must sample all");
        }
        // Enabled with sample_every=4: exactly one in four (sequence
        // starts at 0 after clear, so calls 1 and 5 of 8 sample).
        perf::set_sample_every(4);
        perf::clear();
        let sampled = (0..8).filter(|_| submit_log_sampled()).count();
        assert_eq!(sampled, 2, "sample_every=4 must sample 2 of 8 calls");
    }

    #[test]
    fn paging_summary_due_requires_perf_gate() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        let interval = AtomicU32::new(0);
        // Disabled: never due AND the interval counter is never advanced
        // (proves the hot path performs no fetch_add when gated off).
        perf::set_enabled(false);
        for _ in 0..2048 {
            assert!(!paging_summary_due(&interval));
        }
        assert_eq!(
            interval.load(Ordering::Relaxed),
            0,
            "disabled gate must not advance the interval counter"
        );
        // Enabled: due exactly at the 1024-multiples (fetch_add returns
        // the previous value, so calls 1 and 1025 of 2048 are due).
        perf::set_enabled(true);
        let due = (0..2048).filter(|_| paging_summary_due(&interval)).count();
        assert_eq!(due, 2, "enabled gate must fire every 1024 submits");
        assert_eq!(interval.load(Ordering::Relaxed), 2048);
    }

    #[test]
    fn legacy_submit_record_is_gated_off_when_perf_disabled() {
        let _g = lock();
        let _r = Reset;
        perf::clear();
        perf::set_enabled(false);
        perf::set_sample_every(1);
        klog::clear();
        let mut ctx = test_ctx();
        // Direct-issue path: gsp_lock free, empty queue, zero-length
        // submit (start == end -> no GP entry) reaches the final record.
        let mut arg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        arg.submission_fence_id = 1;
        arg.node_ordinal = 0;
        arg.engine_ordinal = 0;
        let st = unsafe { dxgk_ddi_submit_command(core::ptr::from_mut(&mut *ctx).cast(), &arg) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(
            count_tag(b"Submit"),
            0,
            "perf gate disabled must suppress the per-submit klog record"
        );
        // Same drive with the gate enabled and sample_every=1: the record
        // must appear (sampling preserves diagnosability).
        perf::set_enabled(true);
        perf::clear();
        klog::clear();
        arg.submission_fence_id = 2;
        let st = unsafe { dxgk_ddi_submit_command(core::ptr::from_mut(&mut *ctx).cast(), &arg) };
        assert_eq!(st, NtStatus::SUCCESS.raw());
        assert_eq!(
            count_tag(b"Submit"),
            1,
            "perf gate enabled + sample_every=1 must emit the record"
        );
        free_ctx(ctx);
    }
}

#[cfg(test)]
mod identity_statics_qai_tests {
    //! GB203 identity-statics audit [V] (target/agent-notes/identity-statics.md,
    //! register items #9/#10/#15) + F12 device-id threading
    //! (target/agent-notes/identity-deviceid.md): the NodePerfData /
    //! AdapterPerfData static maxima must come from the per-identity table
    //! (`nv_win_core::rmapi::identity_statics_for`, keyed by the probed
    //! (chip id, PCI device id) — the device id takes precedence when
    //! present), never from the GB202 hardcoded constants. Host-mock sim
    //! only — no hardware, no VM, no driver load (AGENTS.md §2). Pins: GB202
    //! unchanged [O] (regression guard), GB203 5070 Ti 2.45 GHz / 5080
    //! 2.62 GHz [E-pub NVIDIA public spec], unpinned identity and
    //! present-but-unpinned device id conservative 0 [A]; `None` keeps the
    //! offline default-5090 convention. Serializes on `klog::perf::TEST_LOCK`
    //! then `live_telemetry::TEST_LOCK` (documented order, klog.rs) and
    //! resets the telemetry cache so the static fallbacks are deterministic.
    use super::*;
    use crate::klog::perf;
    use nv_win_core::gpu::chip_arch::{ArchFamily, BootId};
    use nv_win_core::gpu::gsp_rpc::GspAbiVersion;
    use nv_win_core::gpu::ProbedIdentity;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        perf::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn identity(boot0: u32, boot42: u32) -> ProbedIdentity {
        ProbedIdentity {
            boot0,
            boot42,
            boot_id: BootId::decode(boot0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: None,
            pci_device_id: None,
            pci_subsystem_id: None,
        }
    }

    /// Identity with a probed PCI device id (F12,
    /// target/agent-notes/identity-deviceid.md): board variants sharing one
    /// chip are distinguished by the device id.
    fn board(boot0: u32, boot42: u32, device_id: u16) -> ProbedIdentity {
        ProbedIdentity {
            pci_device_id: Some(device_id),
            pci_subsystem_id: Some(0x10b0),
            ..identity(boot0, boot42)
        }
    }

    fn test_ctx() -> std::boxed::Box<WddmAdapterContext> {
        let mut storage = std::boxed::Box::<WddmAdapterContext>::new_zeroed();
        let p = storage.as_mut_ptr();
        let mut ctx = unsafe {
            (&raw mut (*p).dxgk_interface).write(DxgkInterface::empty());
            (&raw mut (*p).state_lock).write(SpinLock::uninit());
            (&raw mut (*p).bar0_map).write(MappedBar0::unmapped());
            (&raw mut (*p).adapter).write(GpuAdapter::new_added());
            (&raw mut (*p).rm_server).write(RmServer::new());
            (&raw mut (*p).device_group).write(rm_pool::DeviceGroup::default());
            (&raw mut (*p).wddm_state).write(WddmState::new());
            (&raw mut (*p).display).write(DisplayEngine::new());
            storage.assume_init()
        };
        unsafe {
            ctx.state_lock.init();
            ctx.dispatch_mutex.init();
            ctx.paging_mutex.init();
            ctx.paging_events.init();
        }
        ctx
    }

    fn query(ctx: &mut WddmAdapterContext, kind: QueryAdapterInfoType, out: &mut [u8]) -> i32 {
        let mut q: DxgkArgQueryAdapterInfo = unsafe { core::mem::zeroed() };
        q.r#type = kind as u32;
        q.output_data = out.as_mut_ptr().cast();
        q.output_data_size = out.len() as u32;
        unsafe { dxgk_ddi_query_adapter_info(core::ptr::from_mut(ctx).cast(), &mut q) }
    }

    fn read_u64(buf: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
    }

    #[test]
    fn perf_data_statics_follow_the_probed_identity() {
        let _g = lock();
        let _t = crate::live_telemetry::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::live_telemetry::reset_for_tests();

        let gb202 = identity(0x1b2000a1, 0x1b2a1000);
        let gb203 = identity(0x1b3000a1, 0x1b3a1000);
        let gb207 = identity(0x1b7000a1, 0x1b7a1000);
        assert_eq!(gb202.boot_id.chip_id, 0x1b2);
        assert_eq!(gb203.boot_id.chip_id, 0x1b3);
        assert_eq!(gb207.boot_id.chip_id, 0x1b7);

        // F12 device-keyed boards: GB203 chip 0x1b3 shared by the RTX 5070
        // Ti (DEV_2C05) and RTX 5080 (DEV_2C02); GB202 + DEV_2B85 = 5090.
        let gb202_5090 = board(0x1b2000a1, 0x1b2a1000, 0x2b85);
        let gb203_5070ti = board(0x1b3000a1, 0x1b3a1000, 0x2c05);
        let gb203_5080 = board(0x1b3000a1, 0x1b3a1000, 0x2c02);
        let gb203_unknown_dev = board(0x1b3000a1, 0x1b3a1000, 0x9999);

        let mut ctx = test_ctx();
        // (identity, expected GPC max Hz, expected memory max Hz)
        let cases: [(Option<ProbedIdentity>, u64, u64); 8] = [
            // None = offline default-5090 convention: unchanged [O].
            (None, 2_407_000_000, 14_000_000_000),
            // GB202 regression guard: byte-identical to the old constants [O].
            (Some(gb202), 2_407_000_000, 14_000_000_000),
            // GB203: pinned NVIDIA public spec boost 2.45 GHz [E-pub];
            // memory max carries the GB202 [O] value forward [A-provisional].
            (Some(gb203), 2_450_000_000, 14_000_000_000),
            // Unpinned identity: conservative serve-less defaults [A].
            (Some(gb207), 0, 0),
            // F12: device id takes precedence — pinned boards serve their
            // own variant's statics.
            (Some(gb202_5090), 2_407_000_000, 14_000_000_000),
            (Some(gb203_5070ti), 2_450_000_000, 14_000_000_000),
            // RTX 5080: reference boost 2.62 GHz [E-pub NVIDIA public spec].
            (Some(gb203_5080), 2_620_000_000, 14_000_000_000),
            // Present but unpinned device id: conservative [A] — no pinned
            // board's clocks are served to an unknown board.
            (Some(gb203_unknown_dev), 0, 0),
        ];
        for (id, expected_gpc_hz, expected_mem_hz) in cases {
            ctx.adapter.identity = id;

            // DXGK_NODE_PERFDATA (type 24): Frequency / MaxFrequency /
            // MaxFrequencyOC at +0x00/+0x08/+0x10. No live session exists in
            // this fixture, so Frequency is the static fallback.
            let mut node = [0x55u8; 0x20];
            assert_eq!(
                query(&mut ctx, QueryAdapterInfoType::NodePerfData, &mut node),
                NtStatus::SUCCESS.raw(),
                "NodePerfData status for {id:?}"
            );
            assert_eq!(
                read_u64(&node, 0x00),
                expected_gpc_hz,
                "NodePerfData Frequency fallback for {id:?}"
            );
            assert_eq!(
                read_u64(&node, 0x08),
                expected_gpc_hz,
                "NodePerfData MaxFrequency for {id:?}"
            );
            assert_eq!(
                read_u64(&node, 0x10),
                expected_gpc_hz,
                "NodePerfData MaxFrequencyOC for {id:?}"
            );

            // DXGK_ADAPTER_PERFDATA (type 25): MemoryFrequency /
            // MaxMemoryFrequency / MaxMemoryFrequencyOC at +0x00/+0x08/+0x10.
            let mut adapter = [0x55u8; 0x38];
            assert_eq!(
                query(
                    &mut ctx,
                    QueryAdapterInfoType::AdapterPerfData,
                    &mut adapter
                ),
                NtStatus::SUCCESS.raw(),
                "AdapterPerfData status for {id:?}"
            );
            assert_eq!(
                read_u64(&adapter, 0x00),
                expected_mem_hz,
                "AdapterPerfData MemoryFrequency fallback for {id:?}"
            );
            assert_eq!(
                read_u64(&adapter, 0x08),
                expected_mem_hz,
                "AdapterPerfData MaxMemoryFrequency for {id:?}"
            );
            assert_eq!(
                read_u64(&adapter, 0x10),
                expected_mem_hz,
                "AdapterPerfData MaxMemoryFrequencyOC for {id:?}"
            );
        }
        ctx.adapter.identity = None;
        crate::live_telemetry::reset_for_tests();
    }

    /// Register #10 (target/agent-notes/perf-statics.md §2b): the
    /// AdapterPerfDataCaps `MaxMemoryBandwidth` (+0x00) must serve the
    /// per-board identity table row [E-pub NVIDIA public spec], not the
    /// GB202 1792 GB/s figure for every board. GB202/`None` stay
    /// byte-identical (regression guard + offline default-5090 convention);
    /// unpinned classes serve 0 [A]. The remaining caps fields
    /// (+0x08/+0x10/+0x14/+0x18) are unpinned status quo [A] and are
    /// asserted unchanged here as regression guards.
    #[test]
    fn perf_data_caps_bandwidth_follows_the_probed_identity() {
        let _g = lock();
        let _t = crate::live_telemetry::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::live_telemetry::reset_for_tests();

        let gb202 = identity(0x1b2000a1, 0x1b2a1000);
        let gb203 = identity(0x1b3000a1, 0x1b3a1000);
        let gb207 = identity(0x1b7000a1, 0x1b7a1000);
        let gb202_5090 = board(0x1b2000a1, 0x1b2a1000, 0x2b85);
        let gb203_5070ti = board(0x1b3000a1, 0x1b3a1000, 0x2c05);
        let gb203_5080 = board(0x1b3000a1, 0x1b3a1000, 0x2c02);
        let gb203_unknown_dev = board(0x1b3000a1, 0x1b3a1000, 0x9999);

        let mut ctx = test_ctx();
        // (identity, expected MaxMemoryBandwidth B/s)
        let cases: [(Option<ProbedIdentity>, u64); 8] = [
            (None, 1_792_000_000_000),             // offline default-5090 [E-pub]
            (Some(gb202), 1_792_000_000_000),      // GB202 regression guard [E-pub]
            (Some(gb203), 896_000_000_000),        // chip-keyed 5070 Ti row [E-pub]
            (Some(gb207), 0),                      // unpinned [A]
            (Some(gb202_5090), 1_792_000_000_000), // pinned 5090 [E-pub]
            (Some(gb203_5070ti), 896_000_000_000), // 28 Gbps x 256-bit / 8 [E-pub]
            (Some(gb203_5080), 960_000_000_000),   // 30 Gbps x 256-bit / 8 [E-pub]
            (Some(gb203_unknown_dev), 0),          // present-but-unpinned [A]
        ];
        for (id, expected_bps) in cases {
            ctx.adapter.identity = id;
            let mut caps = [0x55u8; 0x1c];
            assert_eq!(
                query(
                    &mut ctx,
                    QueryAdapterInfoType::AdapterPerfDataCaps,
                    &mut caps
                ),
                NtStatus::SUCCESS.raw(),
                "AdapterPerfDataCaps status for {id:?}"
            );
            assert_eq!(
                read_u64(&caps, 0x00),
                expected_bps,
                "MaxMemoryBandwidth for {id:?}"
            );
            // Unpinned status-quo fields: regression guards [A].
            assert_eq!(read_u64(&caps, 0x08), 64_000_000_000, "MaxPCIEBandwidth");
            assert_eq!(
                u32::from_le_bytes(caps[0x10..0x14].try_into().unwrap()),
                3200,
                "MaxFanRPM"
            );
            assert_eq!(
                u32::from_le_bytes(caps[0x14..0x18].try_into().unwrap()),
                900,
                "TemperatureMax"
            );
            assert_eq!(
                u32::from_le_bytes(caps[0x18..0x1c].try_into().unwrap()),
                880,
                "TemperatureWarning"
            );
        }
        ctx.adapter.identity = None;
        crate::live_telemetry::reset_for_tests();
    }

    /// Preflight selfcheck finding F-1: the GpuVersion QAI arm must serve
    /// the per-identity strings from the shared identity-statics table —
    /// GB202/`None` byte-identical to the previous unconditional arm [O],
    /// pinned GB203 boards the family-only "Blackwell" name with a
    /// serve-less VBIOS string [A], unpinned identities serve-less
    /// (empty) [A]. No non-GB202 identity is ever told it is a GB202, and
    /// no non-GB202 VBIOS/arch string is invented.
    #[test]
    fn gpu_version_strings_follow_the_probed_identity() {
        let _g = lock();
        let gb202 = identity(0x1b2000a1, 0x1b2a1000);
        let gb203 = identity(0x1b3000a1, 0x1b3a1000);
        let gb207 = identity(0x1b7000a1, 0x1b7a1000);
        let gb202_5090 = board(0x1b2000a1, 0x1b2a1000, 0x2b85);
        let gb203_5070ti = board(0x1b3000a1, 0x1b3a1000, 0x2c05);
        let gb203_5080 = board(0x1b3000a1, 0x1b3a1000, 0x2c02);
        let gb203_unknown_dev = board(0x1b3000a1, 0x1b3a1000, 0x9999);

        // Decode a zero-terminated UTF-16LE string from the reply.
        let read_wstr = |buf: &[u8], off: usize| -> std::string::String {
            let mut s = std::string::String::new();
            for i in 0..32 {
                let c = u16::from_le_bytes([buf[off + i * 2], buf[off + i * 2 + 1]]);
                if c == 0 {
                    break;
                }
                s.push(char::from_u32(u32::from(c)).unwrap());
            }
            s
        };

        let mut ctx = test_ctx();
        // (identity, expected BiosVersion, expected GpuArchitecture, is_gb202_class)
        let cases: [(Option<ProbedIdentity>, &str, &str, bool); 8] = [
            // None = offline default-5090 convention: unchanged [O].
            (None, "98.02.2E.00.01", "Blackwell (GB202)", true),
            // GB202 regression guards: byte-identical to the old arm [O].
            (Some(gb202), "98.02.2E.00.01", "Blackwell (GB202)", true),
            (
                Some(gb202_5090),
                "98.02.2E.00.01",
                "Blackwell (GB202)",
                true,
            ),
            // Pinned GB203 boards: family-only name, serve-less VBIOS [A].
            (Some(gb203), "", "Blackwell", false),
            (Some(gb203_5070ti), "", "Blackwell", false),
            (Some(gb203_5080), "", "Blackwell", false),
            // Unpinned chip / present-but-unpinned device id: serve-less [A].
            (Some(gb207), "", "", false),
            (Some(gb203_unknown_dev), "", "", false),
        ];
        for (id, expected_bios, expected_arch, is_gb202) in cases {
            ctx.adapter.identity = id;
            let mut out = [0x55u8; 0x80];
            assert_eq!(
                query(&mut ctx, QueryAdapterInfoType::GpuVersion, &mut out),
                NtStatus::SUCCESS.raw(),
                "GpuVersion status for {id:?}"
            );
            let bios = read_wstr(&out, 0x00);
            let arch = read_wstr(&out, 0x40);
            assert_eq!(bios, expected_bios, "BiosVersion for {id:?}");
            assert_eq!(arch, expected_arch, "GpuArchitecture for {id:?}");
            // Honesty invariant: a non-GB202 identity is never told GB202.
            if !is_gb202 {
                assert!(
                    !bios.contains("GB202"),
                    "BiosVersion claims GB202 for {id:?}"
                );
                assert!(
                    !arch.contains("GB202"),
                    "GpuArchitecture claims GB202 for {id:?}"
                );
            }
        }
        ctx.adapter.identity = None;
    }
}
