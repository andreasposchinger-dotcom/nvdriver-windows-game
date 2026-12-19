//! Offline regression set for the `SupportContextlessPresent` cap/impl
//! mismatch (perf-backlog P7.1) — the stage-1 0x10E lesson applied to the
//! present path: **never advertise what you cannot serve**.
//!
//! Mismatch at HEAD before this fix [A]:
//! - cap advertised: MiscCaps `SupportContextlessPresent` (0x1) at +0x240 in
//!   `fill_driver_caps_for_model` (src/nvidia/src/rmapi/mod.rs), consumed by
//!   the DriverCaps QueryAdapterInfo path (kernel-wddm/src/dxgk.rs);
//! - impl: `dxgk_ddi_present` returns STATUS_NOT_SUPPORTED for
//!   `h_context == NULL` (kernel-wddm/src/dxgk.rs) because
//!   `DXGKARG_PRESENT` carries no adapter handle or VidPnSourceId and no
//!   adapter route from a NULL context exists — the only adapter source in
//!   the DDI is the `h_context` wrapper and the driver has no global
//!   adapter registry [A].
//!
//! Fix (honest-off, option (b)): the bit is cleared in the MiscCaps fill
//! with a code comment citing the 0x10E lesson; the NULL-context
//! NOT_SUPPORTED return stays as defense-in-depth. Option (a) (implement a
//! NULL-context route) was rejected after tracing: it would require
//! inventing a global adapter singleton — unverifiable offline,
//! multi-adapter-unsafe, and not pinned by any stock REA note [A].
//!
//! The DDI-side half of the consistency invariant (NULL context ->
//! NOT_SUPPORTED while the same args succeed with a valid context) is
//! pinned in-kernel at
//! `dxgk::phase_f_present_tests::phase_f_contextless_present_cap_honesty`
//! (kernel-wddm/src/dxgk.rs); this file pins the cap side through the
//! public nv-win-core API, mirroring the stage1_10e.rs pattern.
//!
//! Evidence tags: [A] static analysis of current code · [D] stock
//! disassembly pin nvlddmkm.sys 0x14188357c ("h_context may be NULL when
//! SupportContextlessPresent == 1") · [V] these offline tests. No hardware,
//! no VM, no driver load. Full note: target/agent-notes/present-honesty.md.

use nv_win_abi::NtStatus;
use nv_win_core::gpu::chip_arch::{ArchFamily, BootId};
use nv_win_core::gpu::gsp_rpc::GspAbiVersion;
use nv_win_core::gpu::ProbedIdentity;
use nv_win_core::rmapi::{
    fill_driver_caps_baseline, fill_driver_caps_for_model, native_preemption_for_model,
};
use nv_win_core::scheduler::capabilities::Capabilities;
use nv_win_core::settings::PreemptionSettings;

/// DXGK_DRIVERCAPS.MiscCaps offset (+0x240) and the
/// SupportContextlessPresent bit (0x1) — same offsets the fill uses.
const MISC_CAPS_OFFSET: usize = 0x240;
const SUPPORT_CONTEXT_LESS_PRESENT: u32 = 0x1;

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

fn misc_caps(buf: &[u8]) -> u32 {
    u32::from_le_bytes(
        buf[MISC_CAPS_OFFSET..MISC_CAPS_OFFSET + 4]
            .try_into()
            .unwrap(),
    )
}

/// The baseline fill (default caps, no identity) must not advertise
/// SupportContextlessPresent — the cap is off unconditionally, not gated on
/// identity.
#[test]
fn baseline_misc_caps_contextless_present_cleared() {
    let mut raw = [0u8; 0x250];
    fill_driver_caps_baseline(&mut raw).unwrap();
    assert_eq!(
        misc_caps(&raw) & SUPPORT_CONTEXT_LESS_PRESENT,
        0,
        "SupportContextlessPresent must not be advertised"
    );
    assert_eq!(misc_caps(&raw), 0, "MiscCaps must be fully zero");
}

/// Identity-independence: verified GB202/R620, unverified GB203, and no
/// identity all fill MiscCaps = 0. Honesty is not identity-conditional —
/// the NULL-context route does not exist for any class [A]. Caps argument
/// mirrors the real QAI flow (`native_preemption_for_model`, the same
/// shared table the StartDevice PgGate consumes).
#[test]
fn misc_caps_cleared_for_every_identity_class() {
    let gb202 = identity(0x1b2000a1, 0x1b2a1000);
    let gb203 = identity(0x1b3000a1, 0x1b3a1000);
    assert_eq!(gb202.boot_id.chip_id, 0x1b2);
    assert_eq!(gb203.boot_id.chip_id, 0x1b3);

    for (name, id) in [("gb202", gb202), ("gb203", gb203)] {
        let caps = native_preemption_for_model(id, PreemptionSettings::default(), 0x2600);
        let mut raw = [0u8; 0x250];
        fill_driver_caps_for_model(&mut raw, caps, None, 0x2600, Some(id)).unwrap();
        assert_eq!(
            misc_caps(&raw) & SUPPORT_CONTEXT_LESS_PRESENT,
            0,
            "SupportContextlessPresent must not be advertised for {name}"
        );
    }

    let mut raw = [0u8; 0x250];
    fill_driver_caps_for_model(&mut raw, Capabilities::default(), None, 0x2600, None).unwrap();
    assert_eq!(misc_caps(&raw) & SUPPORT_CONTEXT_LESS_PRESENT, 0);
}

/// Model-independence: the bit stays clear at every DriverModel the fill
/// accepts (WDDM 2.6 interface model and the 3.2 driver-model default).
#[test]
fn misc_caps_cleared_for_every_model() {
    for model in [0x2600u32, 0x3200] {
        let mut raw = [0u8; 0x250];
        fill_driver_caps_for_model(&mut raw, Capabilities::default(), None, model, None).unwrap();
        assert_eq!(
            u32::from_le_bytes(raw[0x150..0x154].try_into().unwrap()),
            model,
            "WDDMVersion echo must still work"
        );
        assert_eq!(
            misc_caps(&raw) & SUPPORT_CONTEXT_LESS_PRESENT,
            0,
            "SupportContextlessPresent must not be advertised at model 0x{model:x}"
        );
    }
}

/// Buffer-length edges: the MiscCaps block is written only when the output
/// buffer reaches +0x244; shorter (valid) buffers keep the zero-fill and
/// still succeed, and undersized buffers fail with INVALID_ARGUMENT —
/// no partial cap write, no panic.
#[test]
fn misc_caps_fill_respects_buffer_length() {
    // Minimum valid size: MiscCaps block skipped entirely, still Ok.
    let mut small = [0u8; 0x154];
    fill_driver_caps_baseline(&mut small).unwrap();
    assert_eq!(
        u32::from_le_bytes(small[0x150..0x154].try_into().unwrap()),
        nv_win_core::rmapi::WDDM_VERSION,
        "WDDMVersion field must still be filled at the minimum size"
    );

    // Just below the MiscCaps block: skipped, the zero-fill survives.
    let mut just_below = [0u8; 0x243];
    fill_driver_caps_baseline(&mut just_below).unwrap();
    assert_eq!(&just_below[0x240..0x243], &[0, 0, 0]);

    // Exact block reach: written as zero.
    let mut exact = [0u8; 0x244];
    fill_driver_caps_baseline(&mut exact).unwrap();
    assert_eq!(misc_caps(&exact), 0);

    // Below the minimum: honest error, no write.
    let mut too_small = [0u8; 0x100];
    assert_eq!(
        fill_driver_caps_baseline(&mut too_small),
        Err(nv_win_abi::NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(too_small, [0u8; 0x100]);
}

/// Cap/impl consistency invariant, cap side: with the bit clear, dxgkrnl
/// never calls DxgkDdiPresent with a NULL context [A: WDK
/// DXGK_DRIVERCAPS.MiscCaps semantics; D stock pin 0x14188357c], so the
/// driver's NULL-context NOT_SUPPORTED (pinned in-kernel at
/// `phase_f_contextless_present_cap_honesty`) can never be reached through
/// an advertised capability. This test pins the precondition — the
/// advertised bit is clear — and documents the direction of the invariant:
/// bit set would OBLIGATE a NULL-context route this driver does not have.
#[test]
fn cap_impl_consistency_invariant_cap_side() {
    let mut raw = [0u8; 0x250];
    fill_driver_caps_baseline(&mut raw).unwrap();
    let advertised = misc_caps(&raw) & SUPPORT_CONTEXT_LESS_PRESENT != 0;
    // The NULL-context route does not exist [A] (no adapter handle in
    // DXGKARG_PRESENT, no global adapter registry) — so the cap MUST be
    // off. If this ever flips to true without a matching DDI route, this
    // test fails and the 0x10E mismatch class is re-opened.
    let null_context_route_exists = false; // [A] traced: dxgk_ddi_present
    assert_eq!(
        advertised, null_context_route_exists,
        "cap/impl mismatch: SupportContextlessPresent advertised={advertised} but \
         NULL-context route exists={null_context_route_exists} — never advertise \
         what you cannot serve (0x10E lesson)"
    );
    // Sanity: the status the DDI returns for NULL context is the honest
    // NOT_SUPPORTED, not a silent success.
    assert_eq!(NtStatus::NOT_SUPPORTED.raw() as u32, 0xc00000bb);
}
