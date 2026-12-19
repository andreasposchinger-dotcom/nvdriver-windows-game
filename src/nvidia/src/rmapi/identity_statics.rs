//! Per-identity static values served to the UMD/WDDM (clock maxima, the
//! local-memory ceiling, the CPU-side no-session clock fallbacks, the
//! memory-bandwidth cap, the UMDRIVERPRIVATE FB_INFO cache RAM size
//! [preflight F-2] and the QAI GpuVersion strings [preflight F-1]).
//! Audit trail: `target/agent-notes/identity-statics.md`,
//! `target/agent-notes/identity-deviceid.md` (F12) and
//! `target/agent-notes/perf-statics.md` (register #10); register items
//! #9/#10/#15 in `target/agent-notes/rea-backlog.md` §6; preflight
//! findings F-1/F-2 in `target/agent-notes/preflight-selfcheck.md` §5
//! (fixed in `target/agent-notes/preflight-fixes.md`).
//!
//! Keyed by the SAME probed-identity mechanism as [`super::capabilities`]
//! (`ProbedIdentity`, probed once in `GpuAdapter::start_with_pci` and stored
//! in `ctx.adapter.identity`); `None` keeps the offline RM server's
//! default-5090 convention (classifies as GB202), exactly like
//! [`super::capabilities::paging_identity_class`]. No new detection scheme is
//! introduced — this table is another consumer of the existing probe.
//!
//! The key is `(boot_id.chip_id, pci_device_id)`: the PCI device ID probed
//! from the PDO config-space header takes precedence when present, because
//! board variants share silicon (GB203 `0x1b3` = RTX 5070 Ti `DEV_2C05` and
//! RTX 5080 `DEV_2C02`). A present but unpinned `(chip, device)` pair stays
//! conservative [`A`] (the `Unpinned` class) — no pinned board's values are
//! served to an unknown board. A missing device ID (`None`, offline/tests)
//! falls back to the chip-id keying, unchanged from the previous table.
//!
//! This classification is deliberately SEPARATE from `PagingIdentityClass`:
//! paging caps are GSP-ABI-keyed (a *serving capability* of this driver),
//! while these statics are chip/board-property-keyed (a *silicon/board
//! fact* — GB202 silicon keeps its boost clock regardless of the GSP ABI).
//!
//! Evidence tags: `[O]` observed stock behavior (live-verified RTX 5090 /
//! GB202 621.01), `[E-pub]` NVIDIA public specification (external reference,
//! never copied), `[A]` assumption/unknown — conservative, never guessed.

use crate::gpu::ProbedIdentity;

/// Identity classes for the static-value table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticIdentityClass {
    /// GB202 (chip `0x1b2`, e.g. RTX 5090 `DEV_2B85`): clock values
    /// live-verified on stock 621.01 `[O]`; FB ceiling from the NVIDIA
    /// public spec `[E-pub]`.
    Gb202,
    /// GB203 / RTX 5070 Ti (chip `0x1b3`, `DEV_2C05`): values pinned from
    /// NVIDIA public specifications `[E-pub]`; no stock capture exists in
    /// this repo (`captures/golden/` holds GB202 only).
    Gb203,
    /// GB203 / RTX 5080 (chip `0x1b3`, `DEV_2C02`): the other pinned GB203
    /// board variant. Device-id pin `[D]`: repo INF
    /// (`packaging/inf/nvdriver_wddm.inf`), repo product table
    /// (`src/nvidia/src/hardware.rs`), Linux reference
    /// `device_name_vectors.rs:960` and `display_outputs.rs` (MSI RTX 5080
    /// = GB203, `10de:2c02`). Spec values `[E-pub]` NVIDIA public spec.
    Gb203_5080,
    /// Any other probed identity (GB205/GB206/GB207/GB20B, GB100, Rubin,
    /// pre-Blackwell, or a present-but-unpinned `(chip, device)` pair): no
    /// pins exist anywhere. Conservative serve-less defaults `[A]`: clock
    /// maxima `0` (claim nothing unverified — the same serve-less pattern
    /// `paging_caps_info` uses for unserved classes) and no FB ceiling
    /// beyond the physical BAR1 bound.
    Unpinned,
}

/// Classify a probed identity for the static-value table.
///
/// `None` is the offline RM server's default-5090 convention (mirrors
/// `paging_identity_class`); the live driver always passes
/// `Some(identity)` after the `GpuAdapter` probe (`ProbeOK` klog).
///
/// Keyed on `(boot_id.chip_id, pci_device_id)`: the probed PCI device ID
/// takes precedence when present — pinned `(chip, device)` pairs classify
/// as their board variant; a present but UNPINNED pair classifies
/// `Unpinned` `[A]` (conservative: no pinned board's clocks or FB ceiling
/// are served to an unknown board). When no device ID was probed
/// (`None` — offline/tests), the chip-id keying applies unchanged.
pub const fn static_identity_class(identity: Option<ProbedIdentity>) -> StaticIdentityClass {
    match identity {
        None => StaticIdentityClass::Gb202,
        Some(id) => {
            if let Some(dev) = id.pci_device_id {
                match (id.boot_id.chip_id, dev) {
                    (0x1b2, 0x2b85) => return StaticIdentityClass::Gb202,
                    (0x1b3, 0x2c05) => return StaticIdentityClass::Gb203,
                    (0x1b3, 0x2c02) => return StaticIdentityClass::Gb203_5080,
                    // Present but unpinned (chip, device) pair [A]:
                    // conservative — serve no pinned board's values.
                    _ => return StaticIdentityClass::Unpinned,
                }
            }
            match id.boot_id.chip_id {
                0x1b2 => StaticIdentityClass::Gb202,
                0x1b3 => StaticIdentityClass::Gb203,
                _ => StaticIdentityClass::Unpinned,
            }
        }
    }
}

/// CPU-side no-session RM-control clock fallback (kHz), served by
/// `handle_clk_info`, `handle_clk_get_info_v2` (`0x2080_9004`),
/// `0x2080_9064`, `0x2080_2080`, the UMDRIVERPRIVATE `+0xA8` clock cache and
/// the `admin.rs` `0x2080_1002` marshaling when no live GSP session exists
/// (register item #10). `0` = serve-less [A]: claim no unverified clock
/// rather than another board's figure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkFallbackKhz {
    /// GPC/SM clock fallback (kHz).
    pub gpc_khz: u32,
    /// MCLK fallback (kHz).
    pub mem_khz: u32,
    /// Video-engine clock fallback (kHz).
    pub vid_khz: u32,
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
    /// CPU-side no-session RM-control clock fallback (kHz) — see
    /// [`ClkFallbackKhz`].
    pub clk_fallback_khz: ClkFallbackKhz,
    /// `DXGK_ADAPTER_PERFDATACAPS.MaxMemoryBandwidth` (bytes/second).
    /// `0` = serve-less [A] for unpinned identities.
    pub max_mem_bandwidth_bps: u64,
    /// UMDRIVERPRIVATE FB_INFO cache (`NV2080_CTRL_FB_INFO[69]`) RAM_SIZE /
    /// TOTAL_RAM_SIZE entries `0x07`/`0x08` (KiB) — preflight selfcheck
    /// finding F-2. This is the OBSERVED stock FB_INFO figure, deliberately
    /// distinct from [`fb_ceiling_bytes`](Self::fb_ceiling_bytes) (a
    /// public-spec segment cap): GB202 serves the live-verified
    /// `0x01fd_7c00` KiB [O], not the 32 GiB spec ceiling. `0` = serve-less
    /// [A] for unpinned identities — an unknown board is never served
    /// another board's VRAM size.
    pub fb_info_ram_kib: u32,
    /// `DXGK_GPUVERSION.GpuArchitecture` source bytes (ASCII; the QAI arm
    /// widens them to UTF-16LE) — preflight selfcheck finding F-1. GB202
    /// keeps the verified stock string [O]; pinned non-GB202 classes serve
    /// a family-only name that claims no specific chip [A]; unpinned
    /// classes serve less (empty) [A]. Never an invented per-chip string.
    pub gpu_architecture: &'static [u8],
    /// `DXGK_GPUVERSION.BiosVersion` source bytes (ASCII, widened to
    /// UTF-16LE by the QAI arm) — preflight selfcheck finding F-1. GB202
    /// keeps the verified stock VBIOS string [O]; every other class serves
    /// less (empty) [A]: no non-GB202 VBIOS string is pinned in any allowed
    /// source, and composing one would be invention. Closing evidence:
    /// stock QAI GpuVersion capture per board.
    pub bios_version: &'static [u8],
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
            clk_fallback_khz: ClkFallbackKhz {
                // [O] GB202 boost — byte-identical to the previous
                // hardcoded catch-all arms in controls.rs / rmapi/mod.rs.
                gpc_khz: 2_407_000,
                // [A] status-quo RM-path synthetic (perf-plan.md: the port
                // reports fixed 2407000/14001000/1950000 kHz where stock is
                // observed-variable). NOTE: `handle_clk_info`'s 0x2b85 arm
                // and admin.rs serve a different status-quo synthetic
                // (14_000_000 kHz) on their own paths — that pre-existing
                // cross-path split is preserved byte-identical, not unified
                // (resolving it needs a stock capture; see
                // target/agent-notes/perf-statics.md §5 item 2).
                mem_khz: 14_001_000,
                // [A] status-quo synthetic; no VID-clock pin exists for any
                // board in any allowed source.
                vid_khz: 1_950_000,
            },
            // NVIDIA public spec: RTX 5090 memory bandwidth 1792 GB/s
            // [E-pub] = 28 Gbps GDDR7 x 512-bit / 8 — byte-identical to the
            // previous hardcoded `1_792_000_000_000` at dxgk.rs
            // AdapterPerfDataCaps.
            max_mem_bandwidth_bps: 1_792_000_000_000,
            // [O] Observed stock 621.01 GB202 FB_INFO RAM_SIZE (KiB) —
            // byte-identical to `capabilities::GB202_RAM_KIB` (preflight
            // F-2 regression guard). NOT the 32 GiB spec ceiling above:
            // the UMD FB cache carries the observed figure.
            fb_info_ram_kib: super::capabilities::GB202_RAM_KIB,
            // [O] Verified stock 621.01 GB202 QAI GpuVersion strings
            // (preflight F-1 regression guard — byte-identical to the
            // previous unconditional arm at dxgk.rs GpuVersion).
            gpu_architecture: b"Blackwell (GB202)",
            bios_version: b"98.02.2E.00.01",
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
            clk_fallback_khz: ClkFallbackKhz {
                // [E-pub] NVIDIA public spec: RTX 5070 Ti boost 2.45 GHz.
                gpc_khz: 2_450_000,
                // [A] No GB203 MCLK (MHz) pin exists in any allowed source
                // (repo / Linux reference / NVIDIA public specs state
                // transfer rates, not MHz clocks) — serve-less 0 rather
                // than the GB202 figure or a guess. This session does not
                // extend the QAI max_mem_hz [A-provisional] carry-over to
                // current-clock fallbacks. Closing evidence: stock
                // CLK_GET_INFO_V2 / 0x2080_9064 capture on the 5070 Ti or
                // an NVIDIA public MCLK (MHz) spec.
                mem_khz: 0,
                // [A] No VID-clock pin exists for any board — serve-less 0.
                vid_khz: 0,
            },
            // NVIDIA public spec: RTX 5070 Ti memory bandwidth 896 GB/s
            // [E-pub] = 28 Gbps GDDR7 x 256-bit / 8 (cross-validated:
            // rate x width / 8 reproduces the published figure).
            max_mem_bandwidth_bps: 896_000_000_000,
            // [E-pub] NVIDIA public spec: RTX 5070 Ti = 16 GB GDDR7
            // (16 * 1024 * 1024 KiB) — preflight F-2. Matches the pinned
            // `chip_specs` vram_mb the RM-control FB_INFO path serves, so
            // the two advertisement paths agree for this board.
            fb_info_ram_kib: 16 * 1024 * 1024,
            // [A] Family-only architecture name (preflight F-1): the
            // probed arch family is Blackwell, but no GB203-specific
            // arch/VBIOS string is pinned in any allowed source — serving
            // "Blackwell" claims the probed family and nothing more; an
            // empty VBIOS string claims no unverified firmware.
            gpu_architecture: b"Blackwell",
            bios_version: b"",
        },
        StaticIdentityClass::Gb203_5080 => IdentityStatics {
            // NVIDIA public spec: RTX 5080 reference boost clock 2.62 GHz
            // [E-pub] (nvidia.com RTX 5080 specifications; some AIB partner
            // cards advertise 2617 MHz — board-partner variance, not the
            // NVIDIA reference pin used here). No stock capture on the 5080
            // exists in this repo.
            max_gpc_hz: 2_620_000_000,
            // No independent GB203 MCLK pin exists in any allowed source.
            // Carries the GB202 [O] value forward unchanged
            // [A-provisional]; context: public specs (two independent
            // sources, this session) put the desktop RTX 5080 on 30 Gbps
            // GDDR7 (960 GB/s), FASTER than the 5090/5070 Ti 28 Gbps class
            // — so the carried-forward 14 GHz is a conservative
            // UNDER-claim, not a same-technology carry-over (comment
            // corrected this session; value unchanged). Closing evidence:
            // stock AdapterPerfData capture on the 5080 or an NVIDIA public
            // MCLK (MHz) specification.
            max_mem_hz: 14_000_000_000,
            // NVIDIA public spec: RTX 5080 = 16 GB GDDR7 [E-pub].
            fb_ceiling_bytes: 16u64 << 30,
            clk_fallback_khz: ClkFallbackKhz {
                // [E-pub] NVIDIA public spec: RTX 5080 reference boost
                // 2.62 GHz.
                gpc_khz: 2_620_000,
                // [A] No GB203 MCLK (MHz) pin — serve-less 0 (same open
                // item as the 5070 Ti entry above).
                mem_khz: 0,
                // [A] No VID-clock pin — serve-less 0.
                vid_khz: 0,
            },
            // NVIDIA public spec: RTX 5080 memory bandwidth 960 GB/s
            // [E-pub] = 30 Gbps GDDR7 x 256-bit / 8 (two independent public
            // sources this session; cross-validated by the rate x width / 8
            // derivation).
            max_mem_bandwidth_bps: 960_000_000_000,
            // [E-pub] NVIDIA public spec: RTX 5080 = 16 GB GDDR7
            // (16 * 1024 * 1024 KiB) — preflight F-2.
            fb_info_ram_kib: 16 * 1024 * 1024,
            // [A] Family-only architecture name + serve-less VBIOS
            // (preflight F-1) — same conservative choice as the 5070 Ti
            // row; no GB203-specific string is pinned anywhere.
            gpu_architecture: b"Blackwell",
            bios_version: b"",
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
            clk_fallback_khz: ClkFallbackKhz {
                // [A] Serve-less: claim no unverified fallback clock.
                gpc_khz: 0,
                mem_khz: 0,
                vid_khz: 0,
            },
            // [A] Serve-less: claim no unverified bandwidth.
            max_mem_bandwidth_bps: 0,
            // [A] Serve-less: an unpinned identity claims no VRAM size —
            // never a pinned board's figure (preflight F-2). `0` KiB is
            // the FB-cache analog of the serve-less clock/bandwidth rows.
            fb_info_ram_kib: 0,
            // [A] Serve-less: claim no unverified architecture name or
            // VBIOS string (preflight F-1) — an unknown identity is told
            // nothing rather than another board's identity.
            gpu_architecture: b"",
            bios_version: b"",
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
        board(chip_id, None, family, abi)
    }

    fn board(
        chip_id: u32,
        device_id: Option<u16>,
        family: ArchFamily,
        abi: GspAbiVersion,
    ) -> ProbedIdentity {
        ProbedIdentity {
            boot0: 0,
            boot42: (chip_id << 20) | (0xa << 16) | (0x1 << 12),
            boot_id: BootId::decode(0, (chip_id << 20) | (0xa << 16) | (0x1 << 12)),
            arch_family: family,
            gsp_abi: abi,
            gsp_firmware: None,
            pci_device_id: device_id,
            pci_subsystem_id: device_id.map(|_| 0x10b0),
        }
    }

    fn gb202() -> ProbedIdentity {
        identity(0x1b2, ArchFamily::Blackwell2, GspAbiVersion::R620)
    }

    fn gb203() -> ProbedIdentity {
        identity(0x1b3, ArchFamily::Blackwell2, GspAbiVersion::R620)
    }

    /// RTX 5070 Ti: GB203 chip + DEV_2C05 (the host card).
    fn gb203_5070ti() -> ProbedIdentity {
        board(
            0x1b3,
            Some(0x2c05),
            ArchFamily::Blackwell2,
            GspAbiVersion::R620,
        )
    }

    /// RTX 5080: GB203 chip + DEV_2C02 (the other pinned GB203 variant).
    fn gb203_5080() -> ProbedIdentity {
        board(
            0x1b3,
            Some(0x2c02),
            ArchFamily::Blackwell2,
            GspAbiVersion::R620,
        )
    }

    /// RTX 5090: GB202 chip + DEV_2B85.
    fn gb202_5090() -> ProbedIdentity {
        board(
            0x1b2,
            Some(0x2b85),
            ArchFamily::Blackwell2,
            GspAbiVersion::R620,
        )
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
    fn device_id_takes_precedence_over_chip_id_when_present() {
        // Pinned (chip, device) pairs classify as their board variant.
        assert_eq!(
            static_identity_class(Some(gb202_5090())),
            StaticIdentityClass::Gb202
        );
        assert_eq!(
            static_identity_class(Some(gb203_5070ti())),
            StaticIdentityClass::Gb203
        );
        // The RTX 5080 shares chip 0x1b3 with the 5070 Ti — only the
        // device id distinguishes them (F12).
        assert_eq!(
            static_identity_class(Some(gb203_5080())),
            StaticIdentityClass::Gb203_5080
        );
        assert_ne!(
            static_identity_class(Some(gb203_5080())),
            static_identity_class(Some(gb203_5070ti()))
        );
    }

    #[test]
    fn present_but_unpinned_device_id_stays_conservative() {
        // Unknown device id on a pinned chip: no pinned board's values are
        // served [A].
        assert_eq!(
            static_identity_class(Some(board(
                0x1b3,
                Some(0x9999),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            ))),
            StaticIdentityClass::Unpinned
        );
        // Known PRODUCTS-table device whose (chip, device) pair is not
        // pinned for serving (e.g. RTX 5090 D DEV_2B87 on chip 0x1b2):
        // conservative, not the 5090's entry [A].
        assert_eq!(
            static_identity_class(Some(board(
                0x1b2,
                Some(0x2b87),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            ))),
            StaticIdentityClass::Unpinned
        );
        // Device id present on an unpinned chip stays Unpinned.
        assert_eq!(
            static_identity_class(Some(board(
                0x1b7,
                Some(0x2d04),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            ))),
            StaticIdentityClass::Unpinned
        );
        // ...while the same chips with NO device id keep the chip-keyed
        // classification (offline/tests convention, unchanged).
        assert_eq!(
            static_identity_class(Some(identity(
                0x1b2,
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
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
        // The pinned (0x1b2, DEV_2B85) board serves the identical entry.
        assert_eq!(identity_statics_for(Some(gb202_5090())), s);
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
        // The pinned (0x1b3, DEV_2C05) board serves the identical entry.
        assert_eq!(identity_statics_for(Some(gb203_5070ti())), s);
    }

    #[test]
    fn gb203_5080_values_are_the_pinned_public_specs() {
        let s = identity_statics_for(Some(gb203_5080()));
        // [E-pub] NVIDIA public spec: RTX 5080 reference boost 2.62 GHz.
        assert_eq!(s.max_gpc_hz, 2_620_000_000);
        // [A-provisional] same open MCLK item as the 5070 Ti (see table).
        assert_eq!(s.max_mem_hz, 14_000_000_000);
        // [E-pub] NVIDIA public spec: RTX 5080 = 16 GB GDDR7.
        assert_eq!(s.fb_ceiling_bytes, 16u64 << 30);
        // Distinct from the 5070 Ti entry (F12: shared chip, different board).
        assert_ne!(s, identity_statics_for(Some(gb203_5070ti())));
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
        // A present-but-unpinned device id serves the same conservative entry.
        assert_eq!(
            identity_statics_for(Some(board(
                0x1b3,
                Some(0x9999),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            ))),
            s
        );
    }

    #[test]
    fn clk_fallback_rows_are_per_board() {
        // GB202: byte-identical to the previous hardcoded catch-all arms
        // [O gpc / A status-quo mem+vid synthetics].
        let gb202 = identity_statics_for(Some(gb202()));
        assert_eq!(
            gb202.clk_fallback_khz,
            ClkFallbackKhz {
                gpc_khz: 2_407_000,
                mem_khz: 14_001_000,
                vid_khz: 1_950_000,
            }
        );
        // None (offline default-5090 convention) and the pinned 5090 board
        // serve the identical row.
        assert_eq!(
            identity_statics_for(None).clk_fallback_khz,
            gb202.clk_fallback_khz
        );
        assert_eq!(
            identity_statics_for(Some(gb202_5090())).clk_fallback_khz,
            gb202.clk_fallback_khz
        );
        // GB203 boards: pinned GPC boost [E-pub]; MCLK/VID serve-less 0 [A]
        // (no MHz pin exists in any allowed source).
        let ti = identity_statics_for(Some(gb203_5070ti()));
        assert_eq!(
            ti.clk_fallback_khz,
            ClkFallbackKhz {
                gpc_khz: 2_450_000,
                mem_khz: 0,
                vid_khz: 0,
            }
        );
        let ti80 = identity_statics_for(Some(gb203_5080()));
        assert_eq!(
            ti80.clk_fallback_khz,
            ClkFallbackKhz {
                gpc_khz: 2_620_000,
                mem_khz: 0,
                vid_khz: 0,
            }
        );
        // Device-id-less GB203 keeps the chip-keyed 5070 Ti row (offline
        // convention, same keying as chip_specs).
        assert_eq!(
            identity_statics_for(Some(gb203())).clk_fallback_khz,
            ti.clk_fallback_khz
        );
        // Unpinned classes serve nothing.
        let unpinned = identity_statics_for(Some(identity(
            0x1b7,
            ArchFamily::Blackwell2,
            GspAbiVersion::R620,
        )));
        assert_eq!(
            unpinned.clk_fallback_khz,
            ClkFallbackKhz {
                gpc_khz: 0,
                mem_khz: 0,
                vid_khz: 0,
            }
        );
        assert_eq!(
            identity_statics_for(Some(board(
                0x1b3,
                Some(0x9999),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            )))
            .clk_fallback_khz,
            unpinned.clk_fallback_khz
        );
    }

    #[test]
    fn bandwidth_rows_are_per_board() {
        // [E-pub] NVIDIA public specs; GB202 byte-identical to the previous
        // hardcoded AdapterPerfDataCaps value.
        assert_eq!(
            identity_statics_for(Some(gb202())).max_mem_bandwidth_bps,
            1_792_000_000_000
        );
        assert_eq!(
            identity_statics_for(None).max_mem_bandwidth_bps,
            1_792_000_000_000
        );
        assert_eq!(
            identity_statics_for(Some(gb202_5090())).max_mem_bandwidth_bps,
            1_792_000_000_000
        );
        // 5070 Ti: 896 GB/s = 28 Gbps x 256-bit / 8 [E-pub].
        assert_eq!(
            identity_statics_for(Some(gb203_5070ti())).max_mem_bandwidth_bps,
            896_000_000_000
        );
        // 5080: 960 GB/s = 30 Gbps x 256-bit / 8 [E-pub].
        assert_eq!(
            identity_statics_for(Some(gb203_5080())).max_mem_bandwidth_bps,
            960_000_000_000
        );
        // Unpinned: serve-less 0 [A].
        assert_eq!(
            identity_statics_for(Some(identity(
                0x1b7,
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            )))
            .max_mem_bandwidth_bps,
            0
        );
        assert_eq!(
            identity_statics_for(Some(board(
                0x1b3,
                Some(0x9999),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            )))
            .max_mem_bandwidth_bps,
            0
        );
    }

    /// Preflight F-2 (UMDRIVERPRIVATE FB_INFO cache) + F-1 (QAI GpuVersion
    /// strings): the new table rows are per-board, GB202/`None` stay
    /// byte-identical [O], pinned GB203 boards serve their [E-pub] 16 GiB
    /// and the family-only arch name, and unpinned identities stay
    /// serve-less [A] — no unknown board is ever served a pinned board's
    /// VRAM size or identity strings.
    #[test]
    fn fb_info_ram_and_gpu_version_rows_are_per_board() {
        // F-2: FB_INFO cache RAM_SIZE/TOTAL_RAM_SIZE (KiB).
        let gb202 = identity_statics_for(Some(gb202()));
        assert_eq!(gb202.fb_info_ram_kib, 0x01fd_7c00);
        // Byte-identical to the verified constant the GB202-gated paths use.
        assert_eq!(
            gb202.fb_info_ram_kib,
            super::super::capabilities::GB202_RAM_KIB
        );
        // None (offline default-5090 convention) and the pinned 5090 board
        // serve the identical row.
        assert_eq!(identity_statics_for(None).fb_info_ram_kib, 0x01fd_7c00);
        assert_eq!(
            identity_statics_for(Some(gb202_5090())).fb_info_ram_kib,
            0x01fd_7c00
        );
        // [E-pub] pinned GB203 boards: 16 GiB = 16 * 1024 * 1024 KiB.
        assert_eq!(
            identity_statics_for(Some(gb203())).fb_info_ram_kib,
            16 * 1024 * 1024
        );
        assert_eq!(
            identity_statics_for(Some(gb203_5070ti())).fb_info_ram_kib,
            16 * 1024 * 1024
        );
        assert_eq!(
            identity_statics_for(Some(gb203_5080())).fb_info_ram_kib,
            16 * 1024 * 1024
        );
        // [A] Unpinned chip and present-but-unpinned device id: serve-less.
        assert_eq!(
            identity_statics_for(Some(identity(
                0x1b7,
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            )))
            .fb_info_ram_kib,
            0
        );
        assert_eq!(
            identity_statics_for(Some(board(
                0x1b3,
                Some(0x9999),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620
            )))
            .fb_info_ram_kib,
            0
        );

        // F-1: QAI GpuVersion strings.
        assert_eq!(gb202.gpu_architecture, b"Blackwell (GB202)");
        assert_eq!(gb202.bios_version, b"98.02.2E.00.01");
        assert_eq!(
            identity_statics_for(None).gpu_architecture,
            b"Blackwell (GB202)"
        );
        assert_eq!(identity_statics_for(None).bios_version, b"98.02.2E.00.01");
        assert_eq!(
            identity_statics_for(Some(gb202_5090())).gpu_architecture,
            b"Blackwell (GB202)"
        );
        // Pinned GB203 boards: family-only name, serve-less VBIOS [A].
        for id in [gb203(), gb203_5070ti(), gb203_5080()] {
            let s = identity_statics_for(Some(id));
            assert_eq!(s.gpu_architecture, b"Blackwell");
            assert_eq!(s.bios_version, b"");
        }
        // Unpinned: serve-less both [A].
        for id in [
            identity(0x1b7, ArchFamily::Blackwell2, GspAbiVersion::R620),
            board(
                0x1b3,
                Some(0x9999),
                ArchFamily::Blackwell2,
                GspAbiVersion::R620,
            ),
        ] {
            let s = identity_statics_for(Some(id));
            assert_eq!(s.gpu_architecture, b"");
            assert_eq!(s.bios_version, b"");
        }
        // Honesty invariant: no non-GB202 class ever claims GB202.
        for class in [
            StaticIdentityClass::Gb203,
            StaticIdentityClass::Gb203_5080,
            StaticIdentityClass::Unpinned,
        ] {
            let s = identity_statics_info(class);
            for bytes in [s.gpu_architecture, s.bios_version] {
                assert!(
                    !bytes.windows(b"GB202".len()).any(|w| w == b"GB202"),
                    "class {class:?} serves a GB202-claiming string"
                );
            }
        }
    }
}
