//! Per-identity static values served to the UMD/WDDM (clock maxima and the
//! local-memory ceiling). Audit trail: `target/agent-notes/identity-statics.md`;
//! register items #9/#10/#15 in `target/agent-notes/rea-backlog.md` §6.
//!
//! Keyed by the SAME probed-identity mechanism as [`super::capabilities`]
//! (`ProbedIdentity.boot_id.chip_id`, probed once in `GpuAdapter::start_with_pci`
//! and stored in `ctx.adapter.identity`); `None` keeps the offline RM server's
//! default-5090 convention (classifies as GB202), exactly like
//! [`super::capabilities::paging_identity_class`]. No new detection scheme is
//! introduced — this table is another consumer of the existing probe.
//!
//! This classification is deliberately SEPARATE from `PagingIdentityClass`:
//! paging caps are GSP-ABI-keyed (a *serving capability* of this driver),
//! while these statics are chip-property-keyed (a *silicon/board fact* —
//! GB202 silicon keeps its boost clock regardless of the GSP ABI).
//!
//! Evidence tags: `[O]` observed stock behavior (live-verified RTX 5090 /
//! GB202 621.01), `[E-pub]` NVIDIA public specification (external reference,
//! never copied), `[A]` assumption/unknown — conservative, never guessed.

use crate::gpu::ProbedIdentity;

/// Identity classes for the static-value table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticIdentityClass {
    /// GB202 (chip `0x1b2`, e.g. RTX 5090): clock values live-verified on
    /// stock 621.01 `[O]`; FB ceiling from the NVIDIA public spec `[E-pub]`.
    Gb202,
    /// GB203 (chip `0x1b3`, RTX 5070 Ti `DEV_2C05`): values pinned from
    /// NVIDIA public specifications `[E-pub]`; no stock capture exists in
    /// this repo (`captures/golden/` holds GB202 only).
    Gb203,
    /// Any other probed identity (GB205/GB206/GB207/GB20B, GB100, Rubin,
    /// pre-Blackwell): no pins exist anywhere. Conservative serve-less
    /// defaults `[A]`: clock maxima `0` (claim nothing unverified — the
    /// same serve-less pattern `paging_caps_info` uses for unserved
    /// classes) and no FB ceiling beyond the physical BAR1 bound.
    Unpinned,
}

/// Classify a probed identity for the static-value table.
///
/// `None` is the offline RM server's default-5090 convention (mirrors
/// `paging_identity_class`); the live driver always passes
/// `Some(identity)` after the `GpuAdapter` probe (`ProbeOK` klog).
/// Keyed on `boot_id.chip_id` only: these are chip properties, so the
/// GSP ABI (unlike paging caps) does not participate.
pub const fn static_identity_class(identity: Option<ProbedIdentity>) -> StaticIdentityClass {
    match identity {
        None => StaticIdentityClass::Gb202,
        Some(id) => match id.boot_id.chip_id {
            0x1b2 => StaticIdentityClass::Gb202,
            0x1b3 => StaticIdentityClass::Gb203,
            _ => StaticIdentityClass::Unpinned,
        },
    }
}

/// Per-identity static values served to the UMD/WDDM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityStatics {
    /// `DXGK_NODE_PERFDATA.MaxFrequency` / `MaxFrequencyOC` (Hz) and the
    /// static `Frequency` fallback when no live telemetry value exists.
    pub max_gpc_hz: u64,
    /// `DXGK_ADAPTER_PERFDATA.MaxMemoryFrequency` / `MaxMemoryFrequencyOC`
    /// (Hz) and the static `MemoryFrequency` fallback.
    pub max_mem_hz: u64,
    /// Never advertise more local (VRAM) segment bytes than this ceiling,
    /// on top of the BAR1-derived size and the 30 GiB reservation cap in
    /// `segments::local_bytes`. `u64::MAX` = no additional ceiling.
    pub fb_ceiling_bytes: u64,
}

/// The static-value table. GB202 keeps its current verified values `[O]`
/// (regression guard: byte-identical to the previous hardcoded constants).
/// GB203 gets its `[E-pub]`-pinned values. Anything unpinned stays
/// conservative `[A]` — no clock or memory size is ever guessed.
pub const fn identity_statics_info(class: StaticIdentityClass) -> IdentityStatics {
    match class {
        StaticIdentityClass::Gb202 => IdentityStatics {
            // RTX 5090 / GB202 boost 2.407 GHz, live-verified [O] on stock
            // 621.01 (the previous hardcoded `2_407_000_000` at
            // `kernel-wddm/src/dxgk.rs` NodePerfData).
            max_gpc_hz: 2_407_000_000,
            // RTX 5090 / GB202 MCLK 14 GHz, live-verified [O] (the previous
            // hardcoded `14_000_000_000` at dxgk.rs AdapterPerfData).
            max_mem_hz: 14_000_000_000,
            // NVIDIA public spec: RTX 5090 = 32 GB GDDR7 [E-pub]. The 30 GiB
            // reservation cap in `segments::local_bytes` still binds first,
            // so GB202 behavior is unchanged.
            fb_ceiling_bytes: 32u64 << 30,
        },
        StaticIdentityClass::Gb203 => IdentityStatics {
            // NVIDIA public spec: RTX 5070 Ti boost clock 2.45 GHz [E-pub]
            // (nvidia.com RTX 5070 family specifications). No stock capture
            // on the 5070 Ti exists in this repo; a stock QAI capture would
            // upgrade this to [O].
            max_gpc_hz: 2_450_000_000,
            // No independent GB203 MCLK pin exists in any allowed source
            // (NVIDIA public specs state the 28 Gbps GDDR7 transfer rate,
            // not an MHz clock). Per the audit rule "leave current behavior,
            // never guess", this carries the GB202 [O] value forward
            // unchanged [A-provisional]; context: the 5070 Ti uses the same
            // 28 Gbps GDDR7 memory technology as the 5090 [E-pub]. Closing
            // evidence: stock AdapterPerfData capture on the 5070 Ti or an
            // NVIDIA public MCLK (MHz) specification.
            max_mem_hz: 14_000_000_000,
            // NVIDIA public spec: RTX 5070 Ti = 16 GB GDDR7 [E-pub].
            fb_ceiling_bytes: 16u64 << 30,
        },
        StaticIdentityClass::Unpinned => IdentityStatics {
            // [A] Conservative: claim no unverified clock maximum (0 =
            // unspecified) rather than serving another chip's clock.
            max_gpc_hz: 0,
            max_mem_hz: 0,
            // [A] No unverified ceiling: BAR1 physically bounds the local
            // segment (BAR1 <= physical FB), so the existing
            // `segments::local_bytes` bound is already conservative.
            fb_ceiling_bytes: u64::MAX,
        },
    }
}

/// Convenience: the static-value table entry for a probed identity.
pub const fn identity_statics_for(identity: Option<ProbedIdentity>) -> IdentityStatics {
    identity_statics_info(static_identity_class(identity))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::chip_arch::{ArchFamily, BootId};
    use crate::gpu::gsp_rpc::GspAbiVersion;

    fn identity(chip_id: u32, family: ArchFamily, abi: GspAbiVersion) -> ProbedIdentity {
        ProbedIdentity {
            boot0: 0,
            boot42: (chip_id << 20) | (0xa << 16) | (0x1 << 12),
            boot_id: BootId::decode(0, (chip_id << 20) | (0xa << 16) | (0x1 << 12)),
            arch_family: family,
            gsp_abi: abi,
            gsp_firmware: None,
        }
    }

    fn gb202() -> ProbedIdentity {
        identity(0x1b2, ArchFamily::Blackwell2, GspAbiVersion::R620)
    }

    fn gb203() -> ProbedIdentity {
        identity(0x1b3, ArchFamily::Blackwell2, GspAbiVersion::R620)
    }

    #[test]
    fn classification_keys_on_chip_id_with_none_as_gb202_convention() {
        // None = offline RM server default-5090 convention (mirrors
        // paging_identity_class).
        assert_eq!(static_identity_class(None), StaticIdentityClass::Gb202);
        assert_eq!(
            static_identity_class(Some(gb202())),
            StaticIdentityClass::Gb202
        );
        assert_eq!(
            static_identity_class(Some(gb203())),
            StaticIdentityClass::Gb203
        );
        // Any other chip (GB207 shown; GB205/GB206/GB20B/GB100/Rubin and
        // pre-Blackwell behave identically) is Unpinned.
        assert_eq!(
            static_identity_class(Some(identity(
                0x1b7,
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            ))),
            StaticIdentityClass::Unpinned
        );
        assert_eq!(
            static_identity_class(Some(identity(0x192, ArchFamily::Ada, GspAbiVersion::R580))),
            StaticIdentityClass::Unpinned
        );
        // Chip property, not ABI property: GB202 silicon on a non-R620 ABI
        // keeps the GB202 class (unlike PagingIdentityClass).
        assert_eq!(
            static_identity_class(Some(identity(
                0x1b2,
                ArchFamily::Blackwell2,
                GspAbiVersion::R580
            ))),
            StaticIdentityClass::Gb202
        );
    }

    #[test]
    fn gb202_values_are_unchanged_regression_guard() {
        // Byte-identical to the previous hardcoded constants [O]:
        // dxgk.rs NodePerfData 2_407_000_000, AdapterPerfData 14_000_000_000.
        let s = identity_statics_for(Some(gb202()));
        assert_eq!(s.max_gpc_hz, 2_407_000_000);
        assert_eq!(s.max_mem_hz, 14_000_000_000);
        // 32 GiB ceiling never binds below the existing 30 GiB reservation
        // cap, so GB202 local_bytes behavior is unchanged.
        assert_eq!(s.fb_ceiling_bytes, 32u64 << 30);
        // None (offline default-5090 convention) serves the same entry.
        assert_eq!(identity_statics_for(None), s);
    }

    #[test]
    fn gb203_values_are_the_pinned_public_specs() {
        let s = identity_statics_for(Some(gb203()));
        // [E-pub] NVIDIA public spec: RTX 5070 Ti boost 2.45 GHz.
        assert_eq!(s.max_gpc_hz, 2_450_000_000);
        // [A-provisional] carries the GB202 [O] MCLK forward (see table
        // comment); pinned here so a future stock capture flips one constant.
        assert_eq!(s.max_mem_hz, 14_000_000_000);
        // [E-pub] NVIDIA public spec: RTX 5070 Ti = 16 GB GDDR7.
        assert_eq!(s.fb_ceiling_bytes, 16u64 << 30);
    }

    #[test]
    fn unpinned_identity_stays_conservative() {
        let s = identity_statics_for(Some(identity(
            0x1b7,
            ArchFamily::Blackwell2,
            GspAbiVersion::R620,
        )));
        // [A] Claim no unverified clock; no unverified FB ceiling.
        assert_eq!(s.max_gpc_hz, 0);
        assert_eq!(s.max_mem_hz, 0);
        assert_eq!(s.fb_ceiling_bytes, u64::MAX);
    }
}
