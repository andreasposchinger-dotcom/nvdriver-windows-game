//! Offline regression set for the stage-1 bugcheck 0x10E
//! (VIDEO_MEMORY_MANAGEMENT_INTERNAL, Arg1=0xb "Driver returned an invalid
//! error code from BuildPagingBuffer", Arg3=0xC00000BB STATUS_NOT_SUPPORTED),
//! 2026-12-18, RTX 5070 Ti GB203 bare metal.
//!
//! Evidence (secured on the host, analyzed read-only with kd):
//! - `target/agent-notes/stage1-crash-klog.txt` — driver klog up to the crash.
//! - `target/agent-notes/stage1-crash-analyze.txt` — !analyze -v + kv.
//! - `C:\temp\stage1-crash\MEMORY.DMP` — full kernel dump; the DXGKARG_
//!   BUILDPAGINGBUFFER at bugcheck Arg2 and the dxgmms2 status check were
//!   recovered from it (addresses authoritative; see
//!   `target/agent-notes/crash-10e.md` for the full chain).
//!
//! Root cause chain (all [O]/[H] dump+klog evidence, fixes [V] offline):
//! 1. The driver advertises GPU-MMU paging unconditionally (GpuMmuCaps with
//!    ExplicitPageTableInvalidation, 47-bit VA, CPU_VIRTUAL updates;
//!    DriverCaps MemoryManagementCaps 0x77; paging node), so VidMm issues
//!    DXGK_OPERATION_FLUSH_TLB (op 12) — exactly the request in the dump.
//! 2. The FLUSH_TLB path is gated on preemption caps that only the verified
//!    GB202/R620 producer populates; the GB203 card (chip 0x1b3) keeps
//!    default all-false caps, so every flush returned raw STATUS_NOT_SUPPORTED.
//! 3. dxgmms2 accepts only a non-negative status or 0xC01E0001 from
//!    BuildPagingBuffer (dump-verified check at dxgmms2+0xb2074); any other
//!    negative status bugchecks 0x10E Arg1=0xb.
//! 4. StartDevice ignored the rejected display channel alloc (DispAlEr
//!    0xca7d / DispInit 0xffff) and returned SUCCESS, letting dxgkrnl
//!    proceed to VidMm setup on the half-initialized adapter.
//!
//! Fixes (kernel-wddm/src/dxgk.rs, page_table.rs,
//! src/nvidia/src/scheduler/capabilities.rs):
//! (a) every BuildPagingBuffer exit passes the stock suppression filter
//!     (`paging::manager::outer`, 621.01 14187aa74..ab59) so no
//!     dxgmms2-invalid status can cross the DDI boundary;
//! (b) StartDevice fails cleanly when the display channel alloc is rejected;
//! (c) StartDevice fails earlier (STATUS_NOT_SUPPORTED, klog PgGate) when
//!     `Capabilities::paging_flush_servable()` is false, so an adapter whose
//!     advertised paging this driver cannot serve never reaches VidMm.
//!
//! [V] these offline tests model the incident inputs against the public
//! nv-win-core API. No hardware, no VM, no driver load.

use nv_win_abi::NtStatus;
use nv_win_core::gpu::chip_arch::{ArchFamily, BootId};
use nv_win_core::gpu::gsp_rpc::GspAbiVersion;
use nv_win_core::gpu::ProbedIdentity;
use nv_win_core::paging::manager::{outer, Route, Stops};
use nv_win_core::rmapi::native_preemption_for_model;
use nv_win_core::scheduler::capabilities::Capabilities;
use nv_win_core::settings::PreemptionSettings;
use nv_win_core::wddm_state::PagingOperation;

/// dxgmms2 acceptance set for BuildPagingBuffer returns, verified by
/// disassembling the crashing build in MEMORY.DMP (dxgmms2+0xb2074:
/// `test r12d,r12d; js; cmp r12d,0xC01E0001; jne -> KeBugCheckEx(0x10E,0xb)`).
fn dxgmms2_accepts(status: u32) -> bool {
    status < 0x8000_0000 || status == 0xc01e0001
}

/// The bugcheck status: STATUS_NOT_SUPPORTED (Arg3 of the 0x10E).
const CRASH_STATUS: u32 = 0xc00000bb;

/// Bugcheck Arg2 from MEMORY.DMP: the DXGKARG_BUILDPAGINGBUFFER on the
/// dxgmms2 stack, as displayed by `dd ffff978f85656dc0 L20` (dword values,
/// little-endian qwords recombine pairwise). WDK layout: pDmaBuffer +0x00,
/// DmaSize +0x08, pDmaBufferPrivateData +0x10, PrivateDataSize +0x18,
/// Operation +0x1c, MultipassOffset +0x20, payload union +0x28
/// (FLUSHTLB: root_segment_id +0x00, root_segment_offset +0x08, h_process
/// +0x10, start_va +0x18, end_va +0x20), hSystemContext +0x128.
const DUMP_ARG2_DWORDS: [u32; 20] = [
    0x99080000, 0xffffb18c, // +0x00 pDmaBuffer = 0xffffb18c99080000
    0x00020000, 0x00000000, // +0x08 DmaSize = 0x20000
    0xb07dd000, 0xffffd584, // +0x10 pPrivateData = 0xffffd584b07dd000
    0x00001190, 0x0000000c, // +0x18 PrivateDataSize, +0x1c Operation = 12
    0x00000000, 0x00000000, // +0x20 MultipassOffset = 0
    0x00000000, 0x00000000, // +0x28 payload root_segment_id/pad = 0
    0x86d0f000, 0x0000000f, // +0x30 root_segment_offset = 0xf86d0f000
    0xbe4ffe30, 0xffffd584, // +0x38 h_process = 0xffffd584be4ffe30
    0x00010000, 0x00000000, // +0x40 start_va = 0x10000
    0x00011000, 0x00000000, // +0x48 end_va = 0x11000
];

fn qword(d: &[u32; 20], i: usize) -> u64 {
    u64::from(d[i]) | (u64::from(d[i + 1]) << 32)
}

/// The dump request is DXGK_OPERATION_FLUSH_TLB (12) for VA range
/// [0x10000, 0x11000) — pin the incident input shape byte-for-byte.
#[test]
fn dump_arg2_is_a_flush_tlb_for_one_page() {
    let d = &DUMP_ARG2_DWORDS;
    assert_eq!(qword(d, 0), 0xffffb18c99080000); // pDmaBuffer
    assert_eq!(d[2], 0x20000); // DmaSize
    assert_eq!(qword(d, 4), 0xffffd584b07dd000); // pPrivateData
    assert_eq!(d[6], 0x1190); // PrivateDataSize
    assert_eq!(d[7], 12); // Operation = DXGK_OPERATION_FLUSH_TLB
    assert_eq!(d[8], 0); // MultipassOffset
    assert_eq!(qword(d, 12), 0xf86d0f000); // root_segment_offset
    assert_eq!(qword(d, 16), 0x10000); // start_va
    assert_eq!(qword(d, 18), 0x11000); // end_va
    assert_eq!(
        PagingOperation::try_from(d[7]),
        Ok(PagingOperation::FlushTlb)
    );
}

/// The crash status is outside the dxgmms2 acceptance set; every status the
/// driver can produce must be mapped into the set by the stock suppression
/// filter (`outer`, 621.01 14187aa74..ab59) applied at the DDI boundary.
#[test]
fn contract_filter_maps_every_producible_status_into_the_accepted_set() {
    assert!(!dxgmms2_accepts(CRASH_STATUS));
    // Audited producible set (crash-10e.md §returns): SUCCESS, UNSUCCESSFUL,
    // NOT_SUPPORTED, INVALID_PARAMETER, NO_MEMORY, INSUFFICIENT_DMA.
    for raw in [
        0u32,
        0xc0000001,
        0xc00000bb,
        0xc000000d,
        0xc0000017,
        0xc01e0001,
    ] {
        let filtered = outer(NtStatus(raw as i32)).raw() as u32;
        assert!(
            dxgmms2_accepts(filtered),
            "raw 0x{raw:08x} filtered to 0x{filtered:08x} — dxgmms2 would bugcheck"
        );
    }
    // The one negative status dxgmms2 accepts must survive the filter.
    assert_eq!(outer(NtStatus(0xc01e0001u32 as i32)).raw() as u32, 0xc01e0001);
    // The exact crash status is suppressed to SUCCESS.
    assert_eq!(outer(NtStatus(CRASH_STATUS as i32)).raw(), NtStatus::SUCCESS.raw());
}

fn identity(boot0: u32, boot42: u32) -> ProbedIdentity {
    ProbedIdentity {
        boot0,
        boot42,
        boot_id: BootId::decode(boot0, boot42),
        arch_family: ArchFamily::Blackwell2,
        gsp_abi: GspAbiVersion::R620,
        gsp_firmware: None,
    }
}

/// Post-DispAlEr adapter state (fix (b)/(c) shape): the GB203 identity from
/// the crash klog (ProbeOK a=0x1b3000a1 b=0x1b3a1000 c=0x1b3) keeps default
/// all-false preemption caps, so the FLUSH_TLB gate cannot serve the request
/// and StartDevice must fail earlier (PgGate) instead of reaching VidMm.
#[test]
fn gb203_state_fails_the_start_device_paging_gate() {
    let gb203 = identity(0x1b3000a1, 0x1b3a1000);
    assert_eq!(gb203.boot_id.chip_id, 0x1b3);
    assert_eq!(gb203.boot_id.architecture, 0x1b0);
    let caps = native_preemption_for_model(gb203, PreemptionSettings::default(), 0x2600);
    assert!(!caps.paging_flush_servable());
    // The internal flush gate rejects with NOT_SUPPORTED...
    let internal = NtStatus::NOT_SUPPORTED;
    // ...and the DDI boundary filter maps it to a contract-valid status.
    let at_ddi = outer(internal).raw() as u32;
    assert!(dxgmms2_accepts(at_ddi));
    assert_eq!(at_ddi, 0);
}

/// The verified GB202/R620 baseline must keep passing the gate so the fix
/// does not regress the golden configuration.
#[test]
fn gb202_state_passes_the_start_device_paging_gate() {
    let gb202 = identity(0x1b2000a1, 0x1b2a1000);
    assert_eq!(gb202.boot_id.chip_id, 0x1b2);
    let caps = native_preemption_for_model(gb202, PreemptionSettings::default(), 0x2600);
    assert!(caps.paging_flush_servable());
    let mut direct = Capabilities::default();
    direct.update_architecture(0x1b0, 2);
    assert!(direct.paging_flush_servable());
}

/// `Stops::route` receives the negotiated DriverModel (0x2600-style, see the
/// MODELS table in kernel-wddm/src/dma/policy.rs mapping interface version
/// 0xb004 -> model 0x2600), so the op-17 gate `>= 0x2900` is correct in that
/// encoding: at the WDDM 2.6 model, MAP_APERTURE_SEGMENT2 is rejected and the
/// rejection is suppressed to a contract-valid status. (Verified during the
/// 0x10E analysis; an earlier hypothesis that the gate used the wrong
/// encoding was disproven by this table.)
#[test]
fn route_uses_the_driver_model_encoding() {
    let stops = Stops::new(0);
    // The dump request: op 12 at the WDDM 2.6 model routes to FlushTlb.
    assert_eq!(
        stops.route(12, 0x2600),
        Ok(Route::Operation(PagingOperation::FlushTlb))
    );
    // Op 17 (MAP_APERTURE_SEGMENT2, WDDM 2.9+) is rejected at model 0x2600...
    assert_eq!(
        stops.route(17, 0x2600),
        Ok(Route::Reject(NtStatus::INVALID_PARAMETER))
    );
    // ...and the rejection crosses the DDI boundary as SUCCESS.
    let rejected = match stops.route(17, 0x2600) {
        Ok(Route::Reject(e)) => outer(e).raw() as u32,
        other => panic!("unexpected route: {other:?}"),
    };
    assert!(dxgmms2_accepts(rejected));
    // At a WDDM 2.9+ model the same op routes to the MapAperture2 arm, whose
    // raw NOT_SUPPORTED is likewise filtered at the DDI boundary (fix (a)).
    assert_eq!(stops.route(17, 0x2900), Ok(Route::MapAperture2));
    let arm = outer(NtStatus::NOT_SUPPORTED).raw() as u32;
    assert!(dxgmms2_accepts(arm));
}
