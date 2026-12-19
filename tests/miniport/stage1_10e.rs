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
        pci_device_id: None,
        pci_subsystem_id: None,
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

// ---------------------------------------------------------------------------
// Stage-1 follow-up (independent pre-live review finding A4, additive):
// identity-aware paging-capability advertisement. The shared identity table
// (`nv_win_core::rmapi::paging_caps_for`) is the single source of truth for
// BOTH the QueryAdapterInfo advertisement (GpuMmuCaps, PageTableLevelDesc,
// DriverCaps MemoryManagementCaps + paging node) and the StartDevice/flush
// gate (`native_preemption_for_model` -> `capabilities::gb202` -> the same
// `paging_identity_class`), so advertisement and gate can never diverge.
// ---------------------------------------------------------------------------

use nv_win_abi::wddm::QueryGpuMmuCaps;
use nv_win_abi::{NvStatus, Wire};
use nv_win_core::rmapi::{
    fill_driver_caps_for_model, fill_gpu_mmu_caps, fill_page_table_level_desc, paging_caps_for,
    paging_caps_info, paging_identity_class, PagingIdentityClass,
};

fn identity_of(boot42: u32, family: ArchFamily, abi: GspAbiVersion) -> ProbedIdentity {
    ProbedIdentity {
        boot0: 0,
        boot42,
        boot_id: BootId::decode(0, boot42),
        arch_family: family,
        gsp_abi: abi,
        gsp_firmware: None,
        pci_device_id: None,
        pci_subsystem_id: None,
    }
}

/// Every probed identity shape classifies into exactly one table class, and
/// the gate predicate (`paging_flush_servable` via the verified producer)
/// equals the table's `flush_servable` for that class — the property that
/// prevents a repeat of the stage-1 divergence (advertised paging the
/// FLUSH_TLB path could not serve).
#[test]
fn identity_table_classification_matches_the_gate() {
    let gb202 = identity_of(
        (0x1b2 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Blackwell2,
        GspAbiVersion::R620,
    );
    // The incident card: GB203 chip 0x1b3 (crash klog ProbeOK c=0x1b3).
    let gb203 = identity_of(
        (0x1b3 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Blackwell2,
        GspAbiVersion::R620,
    );
    let gb207 = identity_of(
        (0x1b7 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Blackwell2,
        GspAbiVersion::R620,
    );
    // Verified chip with the wrong GSP ABI is not the verified config.
    let gb202_r580 = identity_of(
        (0x1b2 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Blackwell2,
        GspAbiVersion::R580,
    );
    let ada = identity_of(
        (0x192 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Ada,
        GspAbiVersion::R580,
    );

    let cases: [(Option<ProbedIdentity>, PagingIdentityClass); 6] = [
        (None, PagingIdentityClass::Gb202Verified), // offline default-5090
        (Some(gb202), PagingIdentityClass::Gb202Verified),
        (Some(gb203), PagingIdentityClass::BlackwellUnverified),
        (Some(gb207), PagingIdentityClass::BlackwellUnverified),
        (Some(gb202_r580), PagingIdentityClass::BlackwellUnverified),
        (Some(ada), PagingIdentityClass::PreBlackwell),
    ];
    for (id, expected) in cases {
        assert_eq!(paging_identity_class(id), expected, "identity {id:?}");
        let table = paging_caps_for(id);
        assert_eq!(table, paging_caps_info(expected));
        if let Some(id) = id {
            let gate = native_preemption_for_model(id, PreemptionSettings::default(), 0x2600);
            assert_eq!(
                table.flush_servable,
                gate.paging_flush_servable(),
                "gate/advertisement diverged for {expected:?}"
            );
        }
    }
}

/// The advertisement fill functions emit exactly the shared table values:
/// the verified GB202 class keeps the stock 621.01 capture [O] (GpuMmuCaps
/// flags 0x3d, 47-bit VA, 4 levels; MemoryManagementCaps 0x77 + paging
/// node), and every unserved class (GB203/GB207/pre-Blackwell) is refused
/// (GpuMmuCaps/PageTableLevelDesc -> NOT_SUPPORTED) and advertises the
/// conservative serve-less MemoryManagementCaps 0 with no paging node [A].
#[test]
fn advertisement_fill_functions_emit_the_table_values() {
    let gb202 = identity_of(
        (0x1b2 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Blackwell2,
        GspAbiVersion::R620,
    );
    let gb203 = identity_of(
        (0x1b3 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Blackwell2,
        GspAbiVersion::R620,
    );
    let ada = identity_of(
        (0x192 << 20) | (0xa << 16) | (0x1 << 12),
        ArchFamily::Ada,
        GspAbiVersion::R580,
    );

    for id in [Some(gb202), Some(gb203), Some(ada), None] {
        let table = paging_caps_for(id);
        // GpuMmuCaps.
        let mut mmu_raw = [0u8; QueryGpuMmuCaps::SIZE];
        let mmu = fill_gpu_mmu_caps(id, &mut mmu_raw);
        assert_eq!(mmu.is_ok(), table.gpu_mmu_served, "identity {id:?}");
        if mmu.is_ok() {
            let decoded = QueryGpuMmuCaps::decode(&mmu_raw).unwrap();
            assert_eq!(decoded.flags, table.mmu_flags);
            assert_eq!(decoded.va_bit_count, table.va_bit_count);
            assert_eq!(decoded.page_table_level_count, table.page_table_level_count);
        } else {
            assert_eq!(mmu, Err(NvStatus::NOT_SUPPORTED));
        }
        // PageTableLevelDesc.
        let mut pt_raw = [0u8; 0x14];
        assert_eq!(
            fill_page_table_level_desc(id, 0, &mut pt_raw).is_ok(),
            table.gpu_mmu_served,
            "identity {id:?}"
        );
        // DriverCaps MemoryManagementCaps (+0x44) and paging node (+0x48).
        let mut caps_raw = [0u8; 0x250];
        let gate_caps = id.map_or_else(Capabilities::default, |i| {
            native_preemption_for_model(i, PreemptionSettings::default(), 0x2600)
        });
        fill_driver_caps_for_model(&mut caps_raw, gate_caps, None, 0x2600, id).unwrap();
        assert_eq!(
            u32::from_le_bytes(caps_raw[0x44..0x48].try_into().unwrap()),
            table.memory_management_caps,
            "identity {id:?}"
        );
        let expected_node = if table.paging_node_advertised {
            nv_win_core::wddm_state::PAGING_NODE
        } else {
            0
        };
        assert_eq!(
            u32::from_le_bytes(caps_raw[0x48..0x4c].try_into().unwrap()),
            expected_node,
            "identity {id:?}"
        );
    }

    // Pin the exact verified values so they cannot silently change.
    let verified = paging_caps_info(PagingIdentityClass::Gb202Verified);
    assert_eq!(verified.mmu_flags, 0x3d);
    assert_eq!(
        (verified.va_bit_count, verified.page_table_level_count),
        (47, 4)
    );
    assert_eq!(verified.memory_management_caps, 0x77);
    assert!(verified.gpu_mmu_served && verified.paging_node_advertised && verified.flush_servable);
    for class in [
        PagingIdentityClass::BlackwellUnverified,
        PagingIdentityClass::PreBlackwell,
    ] {
        let t = paging_caps_info(class);
        assert!(!t.gpu_mmu_served && !t.paging_node_advertised && !t.flush_servable);
        assert_eq!(t.memory_management_caps, 0);
    }
}

/// Reviewer O-1 pin (additive): `outer` preserves 0xC01E0102 (stock 621.01
/// 14187aa74..ab59, parity.md C10 [D]) although that status is outside the
/// dump-verified dxgmms2 accepted set on this host build (non-negative or
/// 0xC01E0001 only — crash-10e.md §1.2). No current BuildPagingBuffer path
/// produces it, so there is no live risk today; this pins the current
/// behavior so a change cannot happen silently.
#[test]
fn c01e0102_is_preserved_by_the_filter_but_outside_the_accepted_set() {
    const C01E0102: u32 = 0xc01e0102;
    // Current filter behavior: preserved.
    assert_eq!(outer(NtStatus(C01E0102 as i32)).raw() as u32, C01E0102);
    // ...but dxgmms2 (dump-verified check) would not accept it.
    assert!(!dxgmms2_accepts(C01E0102));
}
