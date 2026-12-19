//! Core CUDA & NVML RM Control handlers (`NV0000`, `NV0080`, `NV2080`) ported from `nvdriver`.
//!
//! Preserves `nvdriver`'s artificial-restriction unlocks:
//! - Resizable BAR enabled by default
//! - Unrestricted PCIe & dynamic BAR1 P2P (no GeForce/Blackwell brand denylist)
//! - Unrestricted NVENC concurrent sessions (`0xFFFF`)
//! - Unprivileged CUPTI / profiling enabled
//! - No artificial hypervisor/vGPU CPUID downgrade or Pre-GSP branch cutoff
//!
//! All handlers are `#[inline(never)]` to keep kernel stack frames well below 1,024 bytes.

use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::ProbedIdentity;
use nv_win_abi::{NvStatus, DRIVER_VERSION};

use super::identity_statics_for;

/// Standard NVIDIA RM Control Command IDs (`NV0000`, `NV0080`, `NV2080`).
pub mod cmd {
    // NV0000_CTRL_SYSTEM_*
    pub const NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION: u32 = 0x0000_0101;
    pub const NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS: u32 = 0x0000_0127;
    pub const NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_V2: u32 = 0x0000_012b;
    pub const NV0000_CTRL_CMD_SYSTEM_GET_FEATURES: u32 = 0x0000_01f0;

    // NV0000_CTRL_GPU_*
    pub const NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS: u32 = 0x0000_0201;
    pub const NV0000_CTRL_CMD_GPU_GET_ID_INFO: u32 = 0x0000_0202;
    pub const NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS: u32 = 0x0000_0204;
    pub const NV0000_CTRL_CMD_GPU_GET_VIDEO_LINKS: u32 = 0x0000_0210;
    pub const NV0000_CTRL_CMD_GPU_GET_SLI_CONFIG_INFO: u32 = 0x0000_0213;
    pub const NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO: u32 = 0x0000_0102;
    pub const NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID: u32 = 0x0000_0275;
    pub const NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS: u32 = 0x0000_0301;
    pub const NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2: u32 = 0x0000_0205;
    pub const NV0000_CTRL_CMD_GPU_GET_PROBED_IDS: u32 = 0x0000_0214;
    pub const NV0000_CTRL_CMD_GPU_ATTACH_IDS: u32 = 0x0000_0215;
    pub const NV0000_CTRL_CMD_GPU_DETACH_IDS: u32 = 0x0000_0216;
    pub const NV0000_CTRL_CMD_GPU_GET_INIT_STATUS: u32 = 0x0000_0203;
    pub const NV0000_CTRL_CMD_GPU_GET_PCI_INFO: u32 = 0x0000_021b;
    pub const NV0000_CTRL_CMD_GPU_GET_DRAIN_AND_RESET: u32 = 0x0000_0279;
    pub const NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID: u32 = 0x0000_0289;
    pub const NV0000_CTRL_CMD_GPU_WAIT_ATTACH_ID: u32 = 0x0000_0290;

    // NV0080_CTRL_*
    pub const NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES: u32 = 0x0080_0280;
    pub const NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE: u32 = 0x0080_0289;
    pub const NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2: u32 = 0x0080_0292;
    pub const NV0080_CTRL_CMD_FB_GET_CAPS_V2: u32 = 0x0080_1307;
    pub const NV0080_CTRL_CMD_FIFO_GET_CAPS_V2: u32 = 0x0080_1713;
    pub const NV0080_CTRL_CMD_HOST_GET_CAPS_V2: u32 = 0x0080_1402;
    pub const NV0080_CTRL_CMD_GR_GET_CAPS_V2: u32 = 0x0080_1109;
    pub const NV2080_CTRL_CMD_FB_GET_GPU_CACHE_INFO: u32 = 0x2080_1315;
    pub const NV0080_CTRL_CMD_DMA_ADV_SCHED_GET_VA_CAPS: u32 = 0x0080_1806;
    pub const NV0080_CTRL_CMD_DMA_GET_CAPS: u32 = 0x0080_180d;

    // NV2080_CTRL_GPU_*
    pub const NV2080_CTRL_CMD_GPU_GET_NAME_STRING: u32 = 0x2080_0110;
    pub const NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING: u32 = 0x2080_0111;
    pub const NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO: u32 = 0x2080_0119;
    pub const NV2080_CTRL_CMD_GPU_GET_ID: u32 = 0x2080_0142;
    pub const NV2080_CTRL_CMD_GPU_GET_GID_INFO: u32 = 0x2080_014a;
    pub const NV2080_CTRL_CMD_GPU_GET_ENGINES_V2: u32 = 0x2080_0170;
    pub const NV2080_CTRL_CMD_GPU_GET_INFO_V2: u32 = 0x2080_0175;
    pub const NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS: u32 = 0x2080_0197;

    // NV2080_CTRL_EVENT_* / TIMER_*
    pub const NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION: u32 = 0x2080_0301;
    pub const NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO: u32 = 0x2080_0406;

    // NV2080_CTRL_THERMAL_*
    pub const NV2080_CTRL_CMD_THERMAL_GET_TEMPERATURE: u32 = 0x2080_0504;
    pub const NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2: u32 = 0x2080_0513;

    // NV2080_CTRL_CLK_*
    pub const NV2080_CTRL_CMD_CLK_GET_DOMAINS: u32 = 0x2080_1001;
    pub const NV2080_CTRL_CMD_CLK_GET_INFO: u32 = 0x2080_1002;
    pub const NV2080_CTRL_CMD_CLK_GET_PSTATES2_INFO: u32 = 0x2080_1005;

    // NV2080_CTRL_FIFO_*
    pub const NV2080_CTRL_CMD_FIFO_GET_INFO: u32 = 0x2080_1101;

    // NV2080_CTRL_GR_*
    pub const NV2080_CTRL_CMD_GR_GET_INFO_V2: u32 = 0x2080_1227;

    // NV2080_CTRL_FB_*
    pub const NV2080_CTRL_CMD_FB_GET_INFO_V2: u32 = 0x2080_1303;

    // NV2080_CTRL_MC_*
    pub const NV2080_CTRL_CMD_MC_GET_ARCH_INFO: u32 = 0x2080_1701;

    // NV2080_CTRL_BUS_*
    pub const NV2080_CTRL_CMD_BUS_GET_PCI_INFO: u32 = 0x2080_1801;
    pub const NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO: u32 = 0x2080_1803;
    pub const NV2080_CTRL_CMD_BUS_GET_INFO_V2: u32 = 0x2080_1823;
    pub const NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS: u32 = 0x2080_182a;
    pub const NV2080_CTRL_CMD_BUS_GET_C2C_INFO: u32 = 0x2080_182b;

    // NV2080_CTRL_PERF_*
    pub const NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE: u32 = 0x2080_2068;
    pub const NV2080_CTRL_CMD_PERF_GET_UTILIZATION: u32 = 0x2080_2083;

    // NV2080_CTRL_PMGR_* / FAN_*
    //
    // PMGR command encoding [E-pub NVIDIA public MIT headers `ctrlxxxx.h` /
    // `ctrl2080base.h`]: cmd = class[31:16] | category[13:8] | index[7:0], and
    // the low byte (message index) is identical across category encodings.
    // `NV2080_CTRL_PMGR` = 0x26 (current), 0xa6 = 0x26 | 0x80
    // (legacy-non-privileged), 0xe6 = 0x26 | 0xc0 (legacy-privileged). The
    // 0xa6xx legacy-non-privileged family is the pinned, authoritative encoding
    // for R620 GSP-RM on Blackwell [E Linux live-580 derivation + O stock 615
    // userspace capture + O this repo's live-verified legacy-non-privileged
    // telemetry controls 0x2080_9004 / 0x2080_852b / 0x2080_a097]; whether R620
    // also accepts the 0x26xx current encoding of the same messages is
    // unpinned [A] (open register R-2).
    //
    // Message-index pins [E Linux `hwmon_telemetry.rs:32-46` + O captured 615
    // `abi_tests.rs:32`]: msg 0x12 = PWR_MONITOR_GET_INFO, msg 0x13 =
    // PWR_MONITOR_GET_STATUS, msg 0x18 = PWR_POLICY_GET_INFO, msg 0x1f =
    // PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET.
    /// PMGR msg 0x04 in the current (0x26) category encoding. Function unknown
    /// [A] (open register R-1): no pin exists in the Linux reference, the
    /// parity notes, or the public headers. The previous label
    /// `PWR_MONITOR_GET_STATUS` was a mis-transcription — the pinned
    /// MONITOR_GET_STATUS is msg 0x13. Deliberately NOT answered by the
    /// CPU-side fallback (falls through to `NOT_SUPPORTED`).
    pub const NV2080_CTRL_CMD_PMGR_MSG_04_CURRENT_ENCODING: u32 = 0x2080_2604;
    /// PMGR msg 0x12 = `PWR_MONITOR_GET_INFO` in the current (0x26) category
    /// encoding. The pinned authoritative encoding of this message is
    /// legacy-non-privileged `0x2080_a612`
    /// (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO` below); R620 acceptance of
    /// this 0x26xx form is unpinned [A] (R-2). The previous label
    /// `PWR_POLICY_LIMIT_GET` contradicted the msg-0x12 pin (the policy-limit
    /// read is msg 0x1f). Deliberately NOT answered by the CPU-side fallback.
    pub const NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO_CURRENT_ENCODING: u32 = 0x2080_2612;
    /// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO` (`0x2080_a612`, PMGR msg
    /// 0x12 legacy-non-privileged; pinned reply 11680 B with `channelMask`
    /// u32 @ +0x08) [E Linux `hwmon_telemetry.rs:32-33` + O captured 615].
    /// Same ID as `gpu::gsp_telemetry::CMD_PMGR_PWR_MONITOR_GET_INFO`.
    pub const NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO: u32 = 0x2080_a612;
    /// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS` (`0x2080_a613`, PMGR msg
    /// 0x13 legacy-non-privileged; board power mW u32 @ +0x08). Reply size
    /// 16916 B on 580.x, grew to 79936 B in 615 — the R620 size is unverified
    /// [A] (open register R-3) [E Linux `hwmon_telemetry.rs:35-36` +
    /// `ga10x_gsp.rs:6977` comment]. Same ID as
    /// `gpu::gsp_telemetry::CMD_PMGR_PWR_MONITOR_GET_STATUS`.
    pub const NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS: u32 = 0x2080_a613;
    /// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO` (`0x2080_a618`, PMGR msg
    /// 0x18 legacy-non-privileged; pinned reply 8620 B with the TGP
    /// policy-index hint u8 @ +0x28) [E Linux `hwmon_telemetry.rs:41` +
    /// O captured 615]. Same ID as
    /// `gpu::gsp_telemetry::CMD_PMGR_PWR_POLICY_GET_INFO`.
    pub const NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
    /// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`
    /// (`0x2080_a61f`, PMGR msg 0x1f legacy-non-privileged; 8 B with the
    /// active power cap mW u32 @ +0x04) [E Linux `hwmon_telemetry.rs:45`].
    /// Same ID as `gpu::gsp_telemetry::CMD_PMGR_PWR_POLICY_LIMIT_GET`.
    pub const NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET: u32 = 0x2080_a61f;
    pub const NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS: u32 = 0x2080_2702;

    // NV2080_CTRL_NVLINK_* / ECC_*
    pub const NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS: u32 = 0x2080_3001;
    pub const NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS: u32 = 0x2080_3002;
    pub const NV2080_CTRL_CMD_ECC_GET_AGGREGATE_ERROR_COUNTS: u32 = 0x2080_3403;

    // NV2080_CTRL_GSP_*
    pub const NV2080_CTRL_CMD_GSP_GET_FEATURES: u32 = 0x2080_3601;

    // VASpace & NVENC session controls
    pub const NV90F1_CTRL_CMD_VASPACE_GET_GMMU_FORMAT: u32 = 0x90f1_0101;
    pub const NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO: u32 = 0xa0bc_0101;
}

/// Unlocked capability bits advertised in `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS*`.
pub const P2P_CAPS_UNLOCKED_MASK: u32 = (1 << 0) // READ
    | (1 << 1) // WRITE
    | (1 << 4) // BAR1_P2P
    | (1 << 5); // ATOMICS_CAPABLE

/// Unlocked system feature mask (`NV0000_CTRL_CMD_SYSTEM_GET_FEATURES`).
pub const SYSTEM_FEATURES_UNLOCKED_MASK: u32 = (1 << 0) // Resizable BAR
    | (1 << 1) // Dynamic BAR1 P2P
    | (1 << 2) // Unprivileged profiling
    | (1 << 3); // Unrestricted NVENC sessions

/// Unrestricted concurrent NVENC sessions reported by `nvdriver-windows`.
pub const NVENC_SESSIONS_UNLIMITED: u32 = 0xFFFF;

#[derive(Clone, Copy, Debug)]
struct ChipSpecs {
    name: &'static [u8],
    short_name: &'static [u8],
    pci_device_id: u16,
    vram_mb: u32,
    bus_width_bits: u32,
    sm_count: u32,
    max_threads_per_sm: u32,
    cc_major: u32,
    pcie_gen: u32,
    pcie_lanes: u32,
    uses_gsp: bool,
}

/// RTX 5090 / GB202 (chip `0x1b2`, `DEV_2B85`): the live-verified `[O]`
/// entry. The `None` identity and device-id-less GB202 identities keep this
/// entry (offline default-5090 convention) — byte-identical regression
/// guard. Every other device-id-less Blackwell2 chip (GB205/GB206/GB207/
/// GB20B) is unpinned `[A]` and keeps this representative entry — open item
/// in identity-statics.md; do not invent per-chip values without a pin.
fn gb202_5090_specs() -> ChipSpecs {
    ChipSpecs {
        name: b"NVIDIA GeForce RTX 5090\0",
        short_name: b"GB202-A\0",
        pci_device_id: 0x2b85,
        vram_mb: 32 * 1024,
        bus_width_bits: 512,
        sm_count: 170,
        max_threads_per_sm: 1536,
        cc_major: 12,
        pcie_gen: 5,
        pcie_lanes: 16,
        uses_gsp: true,
    }
}

/// RTX 5070 Ti / GB203 (chip `0x1b3`, `DEV_2C05`): `[D]` repo product table
/// (`hardware.rs`) / Linux reference device tables / repo INF, `[E-pub]`
/// NVIDIA public specifications. Audit: `target/agent-notes/identity-statics.md`
/// finding F9 and `target/agent-notes/identity-deviceid.md` (F12).
fn gb203_5070ti_specs() -> ChipSpecs {
    ChipSpecs {
        name: b"NVIDIA GeForce RTX 5070 Ti\0", // [D]/[E-pub]
        short_name: b"GB203\0",                // [D] chip name
        pci_device_id: 0x2c05,                 // [D] DEV_2C05
        vram_mb: 16 * 1024,                    // [E-pub] 16 GB GDDR7
        bus_width_bits: 256,                   // [E-pub] 256-bit
        // [E-pub derived] 8960 CUDA cores / 128 FP32 lanes per
        // Blackwell SM = 70 SMs. No stock GB203 GR-info capture
        // exists; entries derived from this count remain [A].
        sm_count: 70,
        // [A] Blackwell-family value (GB202 [O]); no GB203-specific
        // pin exists. Conservative same-family carry-over.
        max_threads_per_sm: 1536,
        cc_major: 12,   // [E-pub] compute capability 12.0
        pcie_gen: 5,    // [E-pub]
        pcie_lanes: 16, // [E-pub]
        uses_gsp: true, // [D]/[H] GSP-RM boot observed on GB203
    }
}

/// RTX 5080 / GB203 (chip `0x1b3`, `DEV_2C02`): the other pinned GB203 board
/// variant (F12) — shares chip `0x1b3` with the 5070 Ti, distinguished only
/// by the PCI device ID. Device-id pin `[D]`: repo INF
/// (`packaging/inf/nvdriver_wddm.inf`), repo product table
/// (`src/nvidia/src/hardware.rs`), Linux reference `device_name_vectors.rs:960`
/// and `display_outputs.rs` (MSI GeForce RTX 5080 = GB203, `10de:2c02`).
/// Spec values `[E-pub]` NVIDIA public specification (nvidia.com RTX 5080).
fn gb203_5080_specs() -> ChipSpecs {
    ChipSpecs {
        name: b"NVIDIA GeForce RTX 5080\0", // [D]/[E-pub]
        short_name: b"GB203\0",             // [D] chip name (shared silicon)
        pci_device_id: 0x2c02,              // [D] DEV_2C02
        vram_mb: 16 * 1024,                 // [E-pub] 16 GB GDDR7
        bus_width_bits: 256,                // [E-pub] 256-bit
        // [E-pub derived] 10752 CUDA cores / 128 FP32 lanes per Blackwell
        // SM = 84 SMs. No stock GB203 GR-info capture exists; entries
        // derived from this count remain [A].
        sm_count: 84,
        // [A] Blackwell-family value (GB202 [O]); no GB203-specific pin.
        max_threads_per_sm: 1536,
        cc_major: 12,   // [E-pub] compute capability 12.0
        pcie_gen: 5,    // [E-pub]
        pcie_lanes: 16, // [E-pub]
        uses_gsp: true, // [D] Blackwell2 requires GSP-RM
    }
}

fn chip_specs(identity: Option<ProbedIdentity>) -> ChipSpecs {
    let family = identity.map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    match family {
        ArchFamily::Blackwell2 => {
            // F12: key on (chip_id, pci_device_id) — the PCI device ID probed
            // from the PDO config-space header (threaded through
            // `ProbedIdentity.pci_device_id`) takes precedence when present,
            // because board variants share silicon (GB203 `0x1b3` = RTX 5070
            // Ti `DEV_2C05` and RTX 5080 `DEV_2C02`). Audit trail:
            // `target/agent-notes/identity-deviceid.md`.
            match identity.and_then(|id| id.pci_device_id.map(|dev| (id.boot_id.chip_id, dev))) {
                Some((0x1b2, 0x2b85)) => gb202_5090_specs(),
                Some((0x1b3, 0x2c05)) => gb203_5070ti_specs(),
                Some((0x1b3, 0x2c02)) => gb203_5080_specs(),
                // Present but unpinned (chip, device) pair [A]: conservative
                // generic entry — serve the PROBED device id (a fact from the
                // PDO header, never a guess) with a generic name that claims
                // no specific board model, and serve-less capacity fields
                // (0 = claim nothing unverified). Every `== 0x2b85`-keyed
                // consumer (BAR0 size, clk_info, PMGR power) automatically
                // takes its conservative else-branch on the probed id.
                Some((_chip, dev)) => ChipSpecs {
                    name: b"NVIDIA GPU\0",    // [A] generic — no board claim
                    short_name: b"UNKNOWN\0", // [A] generic
                    pci_device_id: dev,       // probed fact
                    vram_mb: 0,               // [A] serve-less
                    bus_width_bits: 0,        // [A] serve-less
                    sm_count: 0,              // [A] serve-less
                    // [A] Blackwell-family carry-over (the value every
                    // Blackwell2 entry uses) so GR-info derivations stay sane.
                    max_threads_per_sm: 1536,
                    cc_major: 12,   // [E-pub] Blackwell family CC 12.0
                    pcie_gen: 5,    // [E-pub] Blackwell family PCIe 5.0
                    pcie_lanes: 16, // [E-pub]
                    uses_gsp: true, // [D] Blackwell2 requires GSP-RM
                },
                // No device ID probed (offline/tests): chip-id keying,
                // unchanged from the previous table.
                None => match identity.map(|id| id.boot_id.chip_id) {
                    Some(0x1b3) => gb203_5070ti_specs(),
                    _ => gb202_5090_specs(),
                },
            }
        }
        ArchFamily::Volta => ChipSpecs {
            name: b"NVIDIA Tesla V100-SXM2-32GB\0",
            short_name: b"GV100\0",
            pci_device_id: 0x1db5,
            vram_mb: 32 * 1024,
            bus_width_bits: 4096,
            sm_count: 80,
            max_threads_per_sm: 2048,
            cc_major: 7,
            pcie_gen: 3,
            pcie_lanes: 16,
            uses_gsp: false,
        },
        ArchFamily::Hopper => ChipSpecs {
            name: b"NVIDIA H100\0",
            short_name: b"GH100\0",
            pci_device_id: 0x2330,
            vram_mb: 80 * 1024,
            bus_width_bits: 5120,
            sm_count: 132,
            max_threads_per_sm: 2048,
            cc_major: 9,
            pcie_gen: 5,
            pcie_lanes: 16,
            uses_gsp: true,
        },
        ArchFamily::Blackwell1 => ChipSpecs {
            name: b"NVIDIA B200\0",
            short_name: b"GB100\0",
            pci_device_id: 0x2901,
            vram_mb: 192 * 1024,
            bus_width_bits: 8192,
            sm_count: 160,
            max_threads_per_sm: 2048,
            cc_major: 10,
            pcie_gen: 5,
            pcie_lanes: 16,
            uses_gsp: true,
        },
        ArchFamily::Ada => ChipSpecs {
            name: b"NVIDIA GeForce RTX 4090\0",
            short_name: b"AD102\0",
            pci_device_id: 0x2684,
            vram_mb: 24 * 1024,
            bus_width_bits: 384,
            sm_count: 128,
            max_threads_per_sm: 1536,
            cc_major: 8,
            pcie_gen: 4,
            pcie_lanes: 16,
            uses_gsp: true,
        },
        ArchFamily::Ampere if identity.is_some_and(|id| id.boot_id.implementation == 0) => {
            // Linux nvdriver PR #654: GA100 (A100 PCIe 40GB HBM2e, cc 8.0, 108 SMs, 5120-bit)
            ChipSpecs {
                name: b"NVIDIA A100-PCIE-40GB\0",
                short_name: b"GA100\0",
                pci_device_id: 0x20f1,
                vram_mb: 40 * 1024,
                bus_width_bits: 5120,
                sm_count: 108,
                max_threads_per_sm: 2048,
                cc_major: 8,
                pcie_gen: 4,
                pcie_lanes: 16,
                uses_gsp: true,
            }
        }
        ArchFamily::Ampere => ChipSpecs {
            name: b"NVIDIA GeForce RTX 3090\0",
            short_name: b"GA102\0",
            pci_device_id: 0x2204,
            vram_mb: 24 * 1024,
            bus_width_bits: 384,
            sm_count: 82,
            max_threads_per_sm: 1536,
            cc_major: 8,
            pcie_gen: 4,
            pcie_lanes: 16,
            uses_gsp: true,
        },
        ArchFamily::Turing => ChipSpecs {
            name: b"NVIDIA GeForce RTX 2080 Ti\0",
            short_name: b"TU102\0",
            pci_device_id: 0x1e04,
            vram_mb: 11 * 1024,
            bus_width_bits: 352,
            sm_count: 68,
            max_threads_per_sm: 1024,
            cc_major: 7,
            pcie_gen: 3,
            pcie_lanes: 16,
            uses_gsp: true,
        },
        ArchFamily::Pascal if identity.is_some_and(|id| id.boot_id.implementation == 4) => {
            // Linux nvdriver PR #809: GP104 (Tesla P4, cc 6.1, 20 SMs, 256-bit GDDR5)
            ChipSpecs {
                name: b"NVIDIA Tesla P4\0",
                short_name: b"GP104\0",
                pci_device_id: 0x1bb3,
                vram_mb: 8 * 1024,
                bus_width_bits: 256,
                sm_count: 20,
                max_threads_per_sm: 2048,
                cc_major: 6,
                pcie_gen: 3,
                pcie_lanes: 16,
                uses_gsp: false,
            }
        }
        ArchFamily::Pascal => ChipSpecs {
            name: b"NVIDIA GeForce GTX 1080 Ti\0",
            short_name: b"GP102\0",
            pci_device_id: 0x1b06,
            vram_mb: 11 * 1024,
            bus_width_bits: 352,
            sm_count: 28,
            max_threads_per_sm: 2048,
            cc_major: 6,
            pcie_gen: 3,
            pcie_lanes: 16,
            uses_gsp: false,
        },
        ArchFamily::Maxwell1 | ArchFamily::Maxwell2 => ChipSpecs {
            name: b"NVIDIA GeForce GTX 980 Ti\0",
            short_name: b"GM200\0",
            pci_device_id: 0x17c8,
            vram_mb: 6 * 1024,
            bus_width_bits: 384,
            sm_count: 22,
            max_threads_per_sm: 2048,
            cc_major: 5,
            pcie_gen: 3,
            pcie_lanes: 16,
            uses_gsp: false,
        },
        ArchFamily::Rubin => ChipSpecs {
            name: b"NVIDIA Rubin GR100\0",
            short_name: b"GR100\0",
            pci_device_id: 0x3000,
            vram_mb: 256 * 1024,
            bus_width_bits: 8192,
            sm_count: 224,
            max_threads_per_sm: 2048,
            cc_major: 13,
            pcie_gen: 6,
            pcie_lanes: 16,
            uses_gsp: true,
        },
    }
}

#[inline(always)]
fn rd32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline(always)]
fn wr32(buf: &mut [u8], off: usize, v: u32) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
    buf[off + 2] = b[2];
    buf[off + 3] = b[3];
}

#[inline(never)]
fn handle_sys_build_version(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return NvStatus::INVALID_ARGUMENT;
    }
    // `NV0000_CTRL_SYSTEM_GET_BUILD_VERSION_PARAMS` (40 B):
    // +0x00 sizeOfStrings, +0x08 pDriverVersionBuffer, +0x10 pVersionBuffer,
    // +0x18 pTitleBuffer, +0x20 changelistNumber, +0x24 officialChangelistNumber.
    // Preserve caller user-mode pointers at +0x08..+0x20!
    if params.len() >= 48 {
        params.fill(0);
        wr32(params, 0, 32);
        let n = DRIVER_VERSION.len().min(31);
        params[16..16 + n].copy_from_slice(&DRIVER_VERSION[..n]);
    } else {
        wr32(params, 0, 64);
        if params.len() >= 0x28 {
            wr32(params, 0x20, 62101);
            wr32(params, 0x24, 62101);
        }
    }
    NvStatus::OK
}

#[inline(never)]
fn handle_sys_p2p_caps(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return NvStatus::INVALID_ARGUMENT;
    }
    // Always advertise unlocked PCIe & BAR1 P2P without brand/GeForce denylists.
    wr32(params, 0x08, P2P_CAPS_UNLOCKED_MASK);
    wr32(params, 0x0c, 0); // p2pOptimalReadCEs / status = OK
    NvStatus::OK
}

#[inline(never)]
fn handle_sys_features(params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return NvStatus::INVALID_ARGUMENT;
    }
    wr32(params, 0, SYSTEM_FEATURES_UNLOCKED_MASK);
    NvStatus::OK
}

#[inline(never)]
fn handle_dev_classlist(identity: Option<ProbedIdentity>, params: &mut [u8]) -> NvStatus {
    if super::capabilities::gb202(identity) {
        return super::classes::write_list(super::classes::GB202, params);
    }
    if params.len() < 8 {
        return NvStatus::INVALID_ARGUMENT;
    }
    const CLASSES: [u32; 21] = [
        0x0080, // NV01_DEVICE_0
        0x2080, // NV20_SUBDEVICE_0
        0x90f1, // FERMI_VASPACE_A
        0x503b, // NV50_P2P (unlocked)
        0xa0bc, // NVENC_SW_SESSION (unlocked)
        0xb2cc, // MAXWELL_PROFILER_DEVICE (unprivileged)
        0xc96f, // HOPPER_CHANNEL_GPFIFO_A
        0xca6f, // BLACKWELL_CHANNEL_GPFIFO_B
        0xce97, // BLACKWELL_B (3D)
        0xcab5, // BLACKWELL_DMA_COPY_A
        0xceb5, // BLACKWELL_DMA_COPY_B
        0xcec0, // BLACKWELL_COMPUTE_B (GB202)
        0xcdc0, // BLACKWELL_COMPUTE_A
        0xd1b0, // NVD1B0_VIDEO_DECODER (Blackwell NVDEC)
        0xcfb0, // NVCFB0_VIDEO_DECODER
        0xceb0, // NVCEB0_VIDEO_DECODER
        0xd1b7, // NVD1B7_VIDEO_ENCODER (Blackwell NVENC)
        0xcfb7, // NVCFB7_VIDEO_ENCODER
        0xceb7, // NVCEB7_VIDEO_ENCODER
        0xcefa, // NVCEFA_VIDEO_OFA (Blackwell OFA)
        0xc9d1, // NVC9D1_VIDEO_NVJPG (NVJPG)
    ];
    let cap = ((params.len() - 4) / 4).min(CLASSES.len());
    wr32(params, 0, cap as u32);
    for (i, &cls) in CLASSES[..cap].iter().enumerate() {
        wr32(params, 4 + i * 4, cls);
    }
    NvStatus::OK
}

#[inline(never)]
fn handle_gpu_name(specs: &ChipSpecs, short: bool, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return NvStatus::INVALID_ARGUMENT;
    }
    // Live-verified [O] on RTX 5090 621.01:
    // - 0x2080_0110 (68B in R620, 132B in R580): +0x00 = flags (0), +0x04 = ASCII name
    // - 0x2080_0111 (64B): +0x00 = ASCII short name ("GB202-A\0"), NO 4-byte flags prefix!
    let (src, dst_off) = if short {
        (specs.short_name, 0)
    } else {
        (specs.name, 4)
    };
    params.fill(0);
    let max_len = params.len().saturating_sub(dst_off);
    let n = src.len().min(max_len);
    params[dst_off..dst_off + n].copy_from_slice(&src[..n]);
    NvStatus::OK
}

#[inline(never)]
fn handle_gpu_info_v2(identity: Option<ProbedIdentity>, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    let max_items = (params.len() - 4) / 8;
    if count > max_items {
        return NvStatus::INVALID_ARGUMENT;
    }
    let (major_rev, minor_rev) = identity.map_or((0xa, 0x1), |id| {
        (id.boot_id.major_rev, id.boot_id.minor_rev)
    });
    for i in 0..count {
        let base = 4 + i * 8;
        let idx = rd32(params, base);
        let val = match idx {
            0x01 => major_rev,                // EC_MAJOR_REV
            0x02 => minor_rev,                // EC_MINOR_REV
            0x14 => NVENC_SESSIONS_UNLIMITED, // NVENC max sessions (unlocked!)
            0x15 => 1,                        // Unprivileged profiling allowed
            _ => 0,
        };
        wr32(params, base + 4, val);
    }
    NvStatus::OK
}

#[inline(never)]
fn handle_fb_info_v2(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    let max_items = (params.len() - 4) / 8;
    if count > max_items {
        return NvStatus::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let base = 4 + i * 8;
        let idx = rd32(params, base);
        let val = match idx {
            // Linux nvdriver PR #824: NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE (0x07) is physical VRAM KiB,
            // BUS_WIDTH is 0x05, HEAP_SIZE is 0x13. Keep 0x00..0x02/0x09 aliases for legacy callers.
            0x00 | 0x01 | 0x02 | 0x07 | 0x09 | 0x13 => specs.vram_mb * 1024,
            0x05 => specs.bus_width_bits, // BUS_WIDTH
            _ => 0,
        };
        wr32(params, base + 4, val);
    }
    NvStatus::OK
}

#[inline(never)]
fn handle_mc_arch_info(identity: Option<ProbedIdentity>, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let (arch, impl_id, rev) = match identity {
        Some(id) => (
            id.boot_id.architecture,
            id.boot_id.implementation,
            (id.boot_id.major_rev << 4) | (id.boot_id.minor_rev & 0xf),
        ),
        None => (0x1b0, 0x2, 0xa1), // GB202 A1
    };
    wr32(params, 0x00, arch);
    wr32(params, 0x04, impl_id);
    wr32(params, 0x08, rev);
    if params.len() >= 16 {
        wr32(params, 0x0c, 1); // subRevision (live-verified [O] on GB202 A1)
    }
    NvStatus::OK
}

#[inline(never)]
fn handle_bus_pci_info(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let pci_dev_id = (u32::from(specs.pci_device_id) << 16) | 0x10de;
    wr32(params, 0x00, pci_dev_id);
    wr32(params, 0x04, 0x1761_19da); // subsys
    wr32(params, 0x08, 0xa1); // rev
    wr32(params, 0x0c, u32::from(specs.pci_device_id)); // pciExtDeviceId (live-verified [O])
    NvStatus::OK
}

/// Live-verified `[O]` 200-byte `NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO` (`0x2080_1803`, `621.01`).
#[inline(never)]
fn handle_bus_pci_bar_info(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    if params.len() < 200 {
        return NvStatus::INVALID_ARGUMENT;
    }
    params.fill(0);
    // 4 BARs matching live RTX 5090: BAR0 64 MiB, BAR1 full ReBAR VRAM, BAR2 32 MiB, BAR3 IO
    wr32(params, 0x00, 4);
    // Each entry is 24 bytes starting at +0x08: [flags:u32, barSizeMB:u32, barSizeBytes:u64, barOffset:u64]
    let bar0_mb: u32 = if specs.pci_device_id == 0x2b85 {
        64
    } else {
        16
    };
    let bar0_bytes = u64::from(bar0_mb) << 20;
    let bar1_mb = specs.vram_mb;
    let bar1_bytes = u64::from(bar1_mb) << 20;
    let bar2_mb: u32 = 32;
    let bar2_bytes = u64::from(bar2_mb) << 20;

    wr32(params, 0x0c, bar0_mb);
    params[0x10..0x18].copy_from_slice(&bar0_bytes.to_le_bytes());
    params[0x18..0x20].copy_from_slice(&0x0000_0000_8000_0000u64.to_le_bytes());

    wr32(params, 0x24, bar1_mb);
    params[0x28..0x30].copy_from_slice(&bar1_bytes.to_le_bytes());
    params[0x30..0x38].copy_from_slice(&0x0000_3828_0000_0000u64.to_le_bytes());

    wr32(params, 0x3c, bar2_mb);
    params[0x40..0x48].copy_from_slice(&bar2_bytes.to_le_bytes());
    params[0x48..0x50].copy_from_slice(&0x0000_3830_0000_0000u64.to_le_bytes());

    params[0x60..0x68].copy_from_slice(&0x6000u64.to_le_bytes());
    NvStatus::OK
}

#[inline(never)]
fn handle_bus_info_v2(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    let max_items = (params.len() - 4) / 8;
    if count > max_items {
        return NvStatus::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let base = 4 + i * 8;
        let idx = rd32(params, base);
        let val = match idx {
            0x00 => 2,                // BUS_TYPE = PCI_EXPRESS
            0x01 => specs.pcie_lanes, // PCIE_GPU_LINK_LINECAPS / width
            0x02 => specs.pcie_gen,   // PCIE_GEN
            0x03 => P2P_CAPS_UNLOCKED_MASK,
            0x0b => 0x01,        // COHERENT_DMA_FLAGS (supported)
            0x0c => 0x01,        // NONCOHERENT_DMA_FLAGS (supported)
            0x0d => 0x0001_0000, // GPU_GART_SIZE (64 GiB in MiB -> unlocks 64-bit WDDM sysmem pool)
            0x32 => 0,           // GPU_GART_SIZE_HI (MiB high 32 bits)
            _ => 0,
        };
        wr32(params, base + 4, val);
    }
    NvStatus::OK
}

#[inline(never)]
fn fill_gr_info_entries_specs(specs: &ChipSpecs, entries: &mut [u8]) {
    let count = entries.len() / 8;
    let warps_per_sm = (specs.max_threads_per_sm / 32).max(32);
    let sm_arch_id: u32 = match specs.cc_major {
        7 => 0x0700,
        8 => 0x0809,
        9 => 0x0900,
        _ => 0x0a04, // GB202 (stock 621.01 qai_ump_stock.bin +0x024F)
    };
    let gpc_count: u32 = if specs.sm_count >= 160 { 11 } else { 8 };
    let tpc_count: u32 = (specs.sm_count / 2).max(1);
    let total_lanes: u32 = specs.sm_count.saturating_mul(128);
    // Exact NV2080_CTRL_GR_INFO_INDEX_* values verified against stock nvlddmkm.sys (621.01) on RTX 5090 / GB202.
    for i in 0..count {
        let base = i * 8;
        let idx = rd32(entries, base);
        let val = match idx {
            0x00 => 0x0001,         // MAXCLIPS
            0x01 => 0x0000,         // MIN_ATTRS_BUG_261894
            0x02 => 0x0000,         // XBUF_MAX_SLICES_PER_GPC
            0x03 => 0x0200,         // BUFFER_ALIGNMENT
            0x04 => 0x0000,         // SWIZZLE_ALIGNMENT
            0x05 => 0x0010,         // VERTEX_CACHE_SIZE
            0x07 => gpc_count,      // SHADER_PIPE_COUNT (11 GPCs on GB202)
            0x08 => specs.sm_count, // SHADER_PIPE_SUB_COUNT (170 SMs on GB202)
            0x09 => tpc_count,      // THREAD_STACK_SCALING_FACTOR / TPC count (85)
            0x0c => sm_arch_id,     // SM_VERSION (0x0a04 on GB202)
            0x0d => warps_per_sm,   // MAX_WARPS_PER_SM (48 on GB202)
            0x0e => 0x0020,
            0x0f => 0x00a0,
            0x10 => 0x00a0,
            0x11 => 0x0020,
            0x12 => 0x0020,
            0x14 => 0x000c, // LITTER_NUM_GPCS (12)
            0x15 => 0x0008, // LITTER_NUM_TPC_PER_GPC (8)
            0x16 => 0x0004, // LITTER_NUM_ZCULL_BANKS_PER_GPC (4)
            0x17 => 0x0008,
            0x18 => 0x0001,
            0x19 => 0x0008,
            0x1a => 0x0001,
            0x1b => 0x0008,
            0x1c => 0x0004,
            0x1d => total_lanes, // TotalLaneCount (0x5500 = 21760 on GB202)
            0x1e => 0x0002,
            0x1f => 0x0002,
            0x20 => 0x0002, // LITTER_NUM_SM_PER_TPC (2)
            0x21 => 0x0004,
            0x22 => specs.sm_count, // SM_COUNT (170 on GB202)
            0x23 => specs.sm_count.saturating_mul(4), // 0x2a8 = 680 on GB202
            0x24 => 0x0004,
            0x25 => 0x0010,
            0x26 => 0x0008,
            0x27 => 0x0001,
            0x28 => 0x0002,
            0x29 => 0x0002,
            0x2a => 0x0008,
            0x2b => 0x0001,
            0x2c => 0x0040,
            0x2d => 0x0002,
            0x2e => 0x0040,
            0x2f => 0x0010,
            0x30 => 0x000c,
            0x31 => 0x0008,
            0x32 => 0x0004,
            0x33 => 0x0004,
            0x34 => 0x000f,
            0x35 => 0x0004,
            0x36 => 0x000c,
            0x37 => 0x0008,
            0x38 => 0x000c,
            0x39 => 0x0004,
            0x3a => 0x0001,
            _ => 0,
        };
        wr32(entries, base + 4, val);
    }
}

/// Fills an array of `NV2080_CTRL_GR_INFO` `(index: u32, data: u32)` pairs for
/// `NV2080_CTRL_CMD_GR_GET_INFO` (`0x2080_1201`) and `GR_GET_INFO_V2`.
#[inline(never)]
pub fn fill_gr_info_entries(identity: Option<ProbedIdentity>, entries: &mut [u8]) {
    let specs = chip_specs(identity);
    fill_gr_info_entries_specs(&specs, entries);
}

#[inline(never)]
fn handle_gr_info_v2(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    let max_items = (params.len() - 4) / 8;
    if count > max_items {
        return NvStatus::INVALID_ARGUMENT;
    }
    fill_gr_info_entries_specs(specs, &mut params[4..4 + count * 8]);
    NvStatus::OK
}

#[inline(never)]
fn handle_fifo_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    let max_items = (params.len() - 4) / 8;
    if count > max_items {
        return NvStatus::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let base = 4 + i * 8;
        let idx = rd32(params, base);
        let val = match idx {
            0x00 => 4096, // MAX_CHANNELS
            0x01 => 4,    // RUNLIST_COUNT
            _ => 0,
        };
        wr32(params, base + 4, val);
    }
    NvStatus::OK
}

#[inline(never)]
fn handle_thermal_temp(params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return NvStatus::INVALID_ARGUMENT;
    }
    // Baseline 38 C (unthrottled telemetry)
    wr32(params, 0x04, 38);
    NvStatus::OK
}

#[inline(never)]
fn handle_clk_info(
    identity: Option<ProbedIdentity>,
    specs: &ChipSpecs,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return NvStatus::INVALID_ARGUMENT;
    }
    // Register #10 (target/agent-notes/perf-statics.md A1): the no-session
    // fallback is per-board via the identity statics table. The `0x2b85`
    // arm is the live-verified 5090 entry [O] and is byte-identical to the
    // previous hardcoded values; GB202-class identities never reach the
    // else-branch (chip_specs gives them the 0x2b85 entry). V/H/A families
    // keep their status-quo conservative else figures [A] (out of #10's
    // named scope); everything else serves the identity table row — GB203
    // boards get their pinned GPC boost [E-pub] with serve-less 0 MCLK [A]
    // (no MHz pin exists), unpinned classes get 0/0 [A].
    let (sm_khz, mem_khz) = if specs.pci_device_id == 0x2b85 {
        (2_407_000, 14_000_000)
    } else {
        match identity.map(|id| id.arch_family) {
            Some(ArchFamily::Volta) | Some(ArchFamily::Hopper) | Some(ArchFamily::Ada) => {
                (1_530_000, 877_000)
            }
            _ => {
                let fb = identity_statics_for(identity).clk_fallback_khz;
                (fb.gpc_khz, fb.mem_khz)
            }
        }
    };
    // Preserve params[0x04..0x10] (clkInfoListSize + NvP64 clkInfoList) when called as
    // pointer-bearing NV2080_CTRL_CMD_CLK_GET_INFO (0x2080_1002); admin.rs marshals entries.
    if params.len() == 16 && rd32(params, 0x04) > 0 && rd32(params, 0x04) <= 32 {
        return NvStatus::OK;
    }
    wr32(params, 0x00, 0x0000_0003); // GPC + MCLK domains
    wr32(params, 0x04, sm_khz);
    wr32(params, 0x08, mem_khz);
    NvStatus::OK
}

/// CPU-side emulation of `NV2080_CTRL_CMD_CLK_GET_INFO_V2` (`0x2080_9004`, 1544 B).
///
/// The request carries an entry count at `+0x04` and per-entry domain selectors at
/// `+0x08 + i*48 + 0x04` (wire layout ported from Linux `nvdriver`
/// `hwmon_telemetry.rs`); the reply fills the current kHz at entry `+0x08`.
/// Frequencies come from the same per-arch table as `0x2080_9064` below.
#[inline(never)]
fn handle_clk_get_info_v2(identity: Option<ProbedIdentity>, params: &mut [u8]) -> NvStatus {
    use crate::gpu::gsp_clk_perf as clk;
    if params.len() < clk::LEN_CLK_GET_INFO_V2 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let (gr_khz, mem_khz) = match identity.map(|id| id.arch_family) {
        Some(ArchFamily::Volta) => (1_530_000u32, 877_000u32),
        Some(ArchFamily::Hopper) => (1_980_000u32, 2_619_000u32),
        Some(ArchFamily::Ada) => (2_520_000u32, 10_501_000u32),
        // Register #10 (perf-statics.md A2): the catch-all now serves the
        // per-board identity table row instead of GB202 figures for every
        // chip. None/GB202 stay byte-identical [O]; GB203 boards get their
        // pinned GPC boost [E-pub] with serve-less 0 MCLK [A]; unpinned
        // classes get 0/0 [A]. V/H/A arms above are untouched status quo.
        _ => {
            let fb = identity_statics_for(identity).clk_fallback_khz;
            (fb.gpc_khz, fb.mem_khz)
        }
    };
    let count = (rd32(params, 0x04) as usize).min(32);
    for i in 0..count {
        let base = 8 + i * 48;
        if base + 12 > params.len() {
            break;
        }
        let khz = match rd32(params, base + 4) {
            clk::CLK_DOMAIN_GPCCLK => gr_khz,
            clk::CLK_DOMAIN_MCLK => mem_khz,
            _ => continue,
        };
        wr32(params, base + 8, khz);
    }
    NvStatus::OK
}

/// Synthetic per-chip power figures for the CPU-side PMGR fallback:
/// `(board draw mW, active power cap mW)`.
///
/// Every value is a synthetic emulation placeholder [A] — the fallback runs
/// only when no live GSP session exists — but each stays inside the
/// plausibility windows of the live decoders in `gpu::gsp_telemetry` (board
/// draw `1..=2_000_000` mW, cap `1_000..=2_000_000` mW) so a range-checked
/// client decodes a plausible value instead of none. The figures mirror the
/// repo's existing synthetic telemetry table (NVML telemetry in
/// `rmapi/mod.rs`: 42_000/575_000 mW on GB202, else 38_000/300_000 mW); they
/// are NOT hardware measurements.
fn pmgr_synthetic_power_mw(specs: &ChipSpecs) -> (u32, u32) {
    if specs.pci_device_id == 0x2b85 {
        (42_000, 575_000) // GB202 / RTX 5090 class
    } else {
        (38_000, 300_000)
    }
}

/// CPU-side emulation of `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO`
/// (`0x2080_a612`, PMGR msg 0x12 legacy-non-privileged [E/O pinned]).
///
/// Pinned reply layout: 11680 B, `channelMask` u32 @ +0x08. The mask value is
/// synthetic [A] — a single present channel (bit 0) — which satisfies the live
/// decoder `parse_pwr_monitor_info` (nonzero mask at +0x08). Every other reply
/// field is unpinned [A] and is left exactly as the caller provided it: the
/// fallback never invents fields.
#[inline(never)]
fn handle_pmgr_pwr_monitor_get_info(params: &mut [u8]) -> NvStatus {
    if params.len() < crate::gpu::gsp_telemetry::LEN_PMGR_PWR_MONITOR_GET_INFO {
        return NvStatus::INVALID_ARGUMENT;
    }
    wr32(params, 0x08, 0x0000_0001); // synthetic channelMask [A]: channel 0 present
    NvStatus::OK
}

/// CPU-side emulation of `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS`
/// (`0x2080_a613`, PMGR msg 0x13 legacy-non-privileged [E pinned]).
///
/// Pinned reply field: board power mW u32 @ +0x08 (live decoder
/// `decode_pwr_monitor_status`, window `1..=2_000_000` mW). The total reply
/// size is NOT pinned on R620 — 16916 B on 580.x vs 79936 B on 615 [A]
/// (open register R-3) — so the fallback range-checks only the pinned field
/// extent (12 B) and accepts any larger client buffer. All other reply fields
/// are unpinned [A] and left untouched.
#[inline(never)]
fn handle_pmgr_pwr_monitor_get_status(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    // Minimal range check: the pinned board-mW field at +0x08..+0x0c [A] (R-3).
    if params.len() < 0x0c {
        return NvStatus::INVALID_ARGUMENT;
    }
    let (draw_mw, _) = pmgr_synthetic_power_mw(specs);
    wr32(params, 0x08, draw_mw);
    NvStatus::OK
}

/// CPU-side emulation of `NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`
/// (`0x2080_a618`, PMGR msg 0x18 legacy-non-privileged [E/O pinned]).
///
/// Pinned reply layout: 8620 B, TGP policy-index hint u8 @ +0x28
/// (`policyIdxs[0]` in the live decoder `parse_pwr_policy_info`; `0xff` =
/// absent). The hint value is synthetic [A]: semantic policy index 1 present,
/// which is the index libnvidia-ml prefers and the live `0x2080_a61f` probe
/// loop tries first. Every other reply field is unpinned [A] and left
/// untouched.
#[inline(never)]
fn handle_pmgr_pwr_policy_get_info(params: &mut [u8]) -> NvStatus {
    if params.len() < crate::gpu::gsp_telemetry::LEN_PMGR_PWR_POLICY_GET_INFO {
        return NvStatus::INVALID_ARGUMENT;
    }
    params[0x28] = 0x01; // synthetic policy-index hint [A]: index 1 present
    NvStatus::OK
}

/// CPU-side emulation of
/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET` (`0x2080_a61f`,
/// PMGR msg 0x1f legacy-non-privileged [E pinned]).
///
/// Pinned reply layout: 8 B, active power cap mW u32 @ +0x04 (live decoder
/// `decode_pwr_policy_limit`, window `1_000..=2_000_000` mW). The request
/// carries the policy index at `+0x00`; the reply word at `+0x00` is unpinned
/// [A] and left as the caller provided it. The cap value is synthetic [A]
/// (see `pmgr_synthetic_power_mw`).
#[inline(never)]
fn handle_pmgr_pwr_policy_limit_get(specs: &ChipSpecs, params: &mut [u8]) -> NvStatus {
    if params.len() < crate::gpu::gsp_telemetry::LEN_PMGR_PWR_POLICY_LIMIT_GET {
        return NvStatus::INVALID_ARGUMENT;
    }
    let (_, cap_mw) = pmgr_synthetic_power_mw(specs);
    wr32(params, 0x04, cap_mw);
    NvStatus::OK
}

#[inline(never)]
fn handle_nvlink_caps(identity: Option<ProbedIdentity>, params: &mut [u8]) -> NvStatus {
    let family = identity.map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    let profile = crate::gpu::nvlink::NvlinkProfile::for_family(family);
    let mask = if profile.max_links == 0 {
        0
    } else {
        (1u64 << profile.max_links) - 1
    };
    crate::gpu::nvlink::encode_caps(profile, mask, mask, params)
}

/// Restore only the guest PCI identity on a successful firmware BUS reply.
/// The PnP translated resource list supplies this bus via RmServer::set_gpu_id.
/// Never use a zero data word as a missing-value marker. In particular,
/// 0x14041ce9d..ced5 returns low and high halves independently in MiB.
#[inline(never)]
pub fn finish_bus_info(status: NvStatus, gpu_id: u32, params: &mut [u8]) -> NvStatus {
    if status != NvStatus::OK {
        return status;
    }
    if params.len() != 0x1a4 {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    if !(1..=52).contains(&count) {
        return NvStatus::INVALID_ARGUMENT;
    }
    for entry in params[4..4 + 8 * count].as_chunks_mut::<8>().0 {
        if rd32(entry, 0) == 0x0f {
            wr32(entry, 4, (gpu_id >> 8) & 0xff);
        }
    }
    status
}

// 621.01 CPU-side snapshot. Keep the pre-existing fallback for other chips.
// V2 descriptors are 0x1a4 (BUS) and 0x404 (FB). The respective RM wrappers
// at 0x14041d0a0 and 0x1404140bb reject zero and out-of-capacity counts.
#[inline(never)]
fn indexed_gb202(cmd_id: u32, gpu_id: u32, params: &mut [u8]) -> NvStatus {
    let bus = cmd_id == cmd::NV2080_CTRL_CMD_BUS_GET_INFO_V2;
    let capacity = if bus { 52 } else { 128 };
    if params.len() != 4 + 8 * capacity {
        return NvStatus::INVALID_ARGUMENT;
    }
    let count = rd32(params, 0) as usize;
    if !(1..=capacity).contains(&count) {
        return NvStatus::INVALID_ARGUMENT;
    }
    for entry in params[4..4 + 8 * count].as_chunks_mut::<8>().0 {
        let index = rd32(entry, 0);
        let value = if bus {
            if index >= 52 {
                // 0x14041cf5e updates only the offending value and stops.
                wr32(entry, 4, 0);
                return NvStatus::INVALID_ARGUMENT;
            }
            super::capabilities::bus_entry(index, gpu_id)
        } else {
            if index >= 69 {
                return NvStatus::NOT_SUPPORTED;
            }
            super::capabilities::fb_entry(index, super::capabilities::GB202_RAM_KIB)
        };
        wr32(entry, 4, value);
    }
    NvStatus::OK
}

/// Dispatches core `NV0000` / `NV0080` / `NV2080` RM controls on `params` in-place.
#[inline(never)]
pub fn dispatch_rm_control(
    identity: Option<ProbedIdentity>,
    control_cmd: u32,
    params: &mut [u8],
) -> NvStatus {
    dispatch_rm_control_with_gpu_id(identity, 0x0100, control_cmd, params)
}

#[inline(never)]
pub fn dispatch_rm_control_with_gpu_id(
    identity: Option<ProbedIdentity>,
    gpu_id: u32,
    control_cmd: u32,
    params: &mut [u8],
) -> NvStatus {
    dispatch_registered(
        identity,
        &super::identity::Registration::active(gpu_id),
        None,
        control_cmd,
        params,
    )
}

#[inline(never)]
pub(super) fn dispatch_registered(
    identity: Option<ProbedIdentity>,
    registration: &super::identity::Registration,
    storage: Option<super::ControlStorage>,
    control_cmd: u32,
    params: &mut [u8],
) -> NvStatus {
    if super::identity::Registration::size(control_cmd).is_some() {
        return registration.query(control_cmd, params, storage);
    }
    let gpu_id = registration.id;
    let specs = chip_specs(identity);
    match control_cmd {
        cmd::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION => handle_sys_build_version(params),
        cmd::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS | cmd::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_V2 => {
            handle_sys_p2p_caps(params)
        }
        cmd::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES => handle_sys_features(params),
        cmd::NV0000_CTRL_CMD_GPU_GET_VIDEO_LINKS => {
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 1);
            wr32(params, 4, 0);
            NvStatus::OK
        }
        // Stateless callers have no active adapter. The live RM server
        // provides its own captured instance after checking object ownership.
        cmd::NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO => {
            super::cpu::CpuInfo::EMPTY.write_control(params)
        }
        cmd::NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS => {
            if params.len() < 16 {
                return NvStatus::INVALID_ARGUMENT;
            }
            params[0..16].fill(0xff);
            NvStatus::OK
        }
        cmd::NV0000_CTRL_CMD_GPU_GET_SLI_CONFIG_INFO => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        cmd::NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 1);
            NvStatus::OK
        }
        cmd::NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE => {
            // 140EB2800 and 140402BB1. A missing GPU fails before
            // either caller-owned DWORD is touched (14042933B).
            if params.len() != 8 {
                return NvStatus(0x3a);
            }
            let Some(device) = registration.virtualization else {
                return NvStatus::INVALID_ARGUMENT;
            };
            wr32(params, 0, device.mode(None));
            NvStatus::OK
        }
        cmd::NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 => handle_dev_classlist(identity, params),
        cmd::NV0080_CTRL_CMD_FB_GET_CAPS_V2
        | cmd::NV0080_CTRL_CMD_FIFO_GET_CAPS_V2
        | cmd::NV0080_CTRL_CMD_HOST_GET_CAPS_V2
        | cmd::NV0080_CTRL_CMD_GR_GET_CAPS_V2
        | cmd::NV2080_CTRL_CMD_FB_GET_GPU_CACHE_INFO => {
            if super::capabilities::gb202(identity) {
                super::capabilities::control(control_cmd, params)
            } else {
                NvStatus::NOT_SUPPORTED
            }
        }
        cmd::NV0080_CTRL_CMD_DMA_ADV_SCHED_GET_VA_CAPS | cmd::NV0080_CTRL_CMD_DMA_GET_CAPS => {
            super::dma::control(identity, control_cmd, params, None)
        }
        cmd::NV2080_CTRL_CMD_GPU_GET_NAME_STRING => handle_gpu_name(&specs, false, params),
        cmd::NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING => handle_gpu_name(&specs, true, params),
        cmd::NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 0); // SILICON
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_GPU_GET_ID => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, gpu_id);
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO => {
            // `0x108` B: +0x00 source (u8), +0x01 sampleCount (u8), +0x08 + i*16 = (cpuTime, gpuTime).
            if params.len() < 0x18 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let count = (params[1] as usize).clamp(1, 16);
            for i in 0..count {
                let off = 8 + i * 16;
                if off + 16 > params.len() {
                    break;
                }
                let t = 1_000_000_000u64.wrapping_add((i as u64) * 1_000);
                params[off..off + 8].copy_from_slice(&t.to_le_bytes());
                params[off + 8..off + 16].copy_from_slice(&t.to_le_bytes());
            }
            NvStatus::OK
        }
        // No device inventory is available to the stateless helper.
        cmd::NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 => {
            super::engines::EngineInventory::EMPTY.write(params)
        }
        // The property provider is internal. The equivalent user-mode R620
        // request was denied before writing either attribute array.
        super::engines::ATTR_CMD if params.len() == super::engines::ATTR_SIZE => NvStatus(0x1b),
        cmd::NV2080_CTRL_CMD_GPU_GET_INFO_V2 => handle_gpu_info_v2(identity, params),
        cmd::NV2080_CTRL_CMD_THERMAL_GET_TEMPERATURE
        | cmd::NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2 => handle_thermal_temp(params),
        cmd::NV2080_CTRL_CMD_FIFO_GET_INFO => handle_fifo_info(params),
        cmd::NV2080_CTRL_CMD_GR_GET_INFO_V2 => handle_gr_info_v2(&specs, params),
        cmd::NV2080_CTRL_CMD_FB_GET_INFO_V2 | cmd::NV2080_CTRL_CMD_BUS_GET_INFO_V2
            if super::capabilities::gb202(identity) =>
        {
            indexed_gb202(control_cmd, gpu_id, params)
        }
        cmd::NV2080_CTRL_CMD_FB_GET_INFO_V2 => handle_fb_info_v2(&specs, params),
        cmd::NV2080_CTRL_CMD_MC_GET_ARCH_INFO => handle_mc_arch_info(identity, params),
        cmd::NV2080_CTRL_CMD_BUS_GET_PCI_INFO => handle_bus_pci_info(&specs, params),
        cmd::NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO => handle_bus_pci_bar_info(&specs, params),
        cmd::NV2080_CTRL_CMD_BUS_GET_INFO_V2 => handle_bus_info_v2(&specs, params),
        cmd::NV2080_CTRL_CMD_BUS_GET_C2C_INFO | 0x2080_012f | 0x2080_2a03 => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            params.fill(0);
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_GSP_GET_FEATURES => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, u32::from(specs.uses_gsp));
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            params.fill(0);
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION => NvStatus::OK,
        cmd::NV2080_CTRL_CMD_CLK_GET_DOMAINS => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 0x0000_0003); // GPC + MCLK
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_CLK_GET_INFO | cmd::NV2080_CTRL_CMD_CLK_GET_PSTATES2_INFO => {
            handle_clk_info(identity, &specs, params)
        }
        0x2080_9004 => {
            // NV2080_CTRL_CMD_CLK_GET_INFO_V2 (1544 B): current clock per domain.
            // Wire codec ported from Linux nvdriver hwmon_telemetry.rs; the CPU-side
            // emulation fills the requested domains from the same per-arch table
            // used by NV2080_CTRL_CMD_CLK_GET_PUBLIC_DOMAINS_INFO (0x2080_9064).
            handle_clk_get_info_v2(identity, params)
        }
        cmd::NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 0x07); // FETCHADD + SWAP + CAS unlocked
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            // Live-verified [O] on RTX 5090 621.01: P-state is a bitmask (1 << N; 0x01 = P0, 0x100 = P8).
            wr32(params, 0, 1 << 0); // P0
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_PERF_GET_UTILIZATION => {
            if params.len() < 16 {
                return NvStatus::INVALID_ARGUMENT;
            }
            params.fill(0);
            wr32(params, 0, 1); // 1% idle GPU util
            NvStatus::OK
        }
        // PMGR power telemetry, pinned legacy-non-privileged 0xa6xx IDs [E/O].
        // The unpinned current-encoding IDs 0x2080_2604 / 0x2080_2612
        // (msg 0x04 function-unknown [A] R-1; msg 0x12 = MONITOR_GET_INFO but
        // 0x26xx acceptance unpinned [A] R-2) deliberately fall through to
        // NOT_SUPPORTED below: answering unpinned IDs with synthetic
        // GV100-pattern values is the anti-pattern Linux gsp_route.rs:3172-3177
        // warns about, and no in-repo client sends them.
        cmd::NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO => handle_pmgr_pwr_monitor_get_info(params),
        cmd::NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS => {
            handle_pmgr_pwr_monitor_get_status(&specs, params)
        }
        cmd::NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO => handle_pmgr_pwr_policy_get_info(params),
        cmd::NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET => {
            handle_pmgr_pwr_policy_limit_get(&specs, params)
        }
        cmd::NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS => {
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 30); // 30% duty
            wr32(params, 4, 1200); // 1200 RPM
            NvStatus::OK
        }
        cmd::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS => handle_nvlink_caps(identity, params),
        cmd::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS
        | cmd::NV2080_CTRL_CMD_ECC_GET_AGGREGATE_ERROR_COUNTS => {
            params.fill(0);
            NvStatus::OK
        }
        cmd::NV90F1_CTRL_CMD_VASPACE_GET_GMMU_FORMAT => {
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let fmt = crate::mmu::Architecture::from_arch_family(
                identity.map_or(ArchFamily::Blackwell2, |id| id.arch_family),
            )
            .capability()
            .format;
            wr32(params, 0, u32::from(fmt));
            NvStatus::OK
        }
        cmd::NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO => NvStatus::OK,
        // NV0090 (KERNEL_GRAPHICS_CONTEXT) controls queried by nvoglv64.dll during vkCreateDevice
        // (e.g. 0x0090_010B = set/configure graphics context property, 4-byte param).
        0x0090_0100..=0x0090_01ff => NvStatus::OK,
        0x2080_1213 | 0x2080_122b | 0x2080_0138 => {
            // Wave 27 (Linux nvdriver PR #795): physical GPC ID -> TPC mask lookup.
            // Stock non-MIG path returns NV_OK with mask 0 for fused or out-of-range physical GPCs.
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let phys_gpc_id = rd32(params, 0);
            let active_gpc_mask: u32 = match identity.map(|id| id.arch_family) {
                Some(ArchFamily::Blackwell2) => 0x07ff, // GB202: 11 active GPCs (GPC11 floorswept)
                Some(ArchFamily::Ada | ArchFamily::Hopper) => 0x0fff,
                _ => 0x003f,
            };
            let tpc_mask: u32 = if phys_gpc_id < 32 && ((active_gpc_mask >> phys_gpc_id) & 1) != 0 {
                0x00ff
            } else {
                0
            };
            wr32(params, 4, tpc_mask);
            NvStatus::OK
        }
        0x2080_1206 => {
            // NV2080_CTRL_CMD_GR_GET_ZCULL_INFO (40 B = 10 dwords, verified live on GB202):
            // widthAlignPixels, heightAlignPixels, pixelSquaresByAliquots, aliquotTotal,
            // zcullRegionByteMultiplier, zcullRegionHeaderSize, zcullSubregionHeaderSize,
            // subregionCount, subregionWidthAlignPixels, subregionHeightAlignPixels.
            if params.len() < 40 {
                return NvStatus::INVALID_ARGUMENT;
            }
            const GB202_ZCULL_INFO: [u32; 10] = [
                0x550, 0x20, 0x2a80, 0x1400, 0x160, 0x180, 0x900, 0x10, 0x550, 0x40,
            ];
            for (i, &v) in GB202_ZCULL_INFO.iter().enumerate() {
                wr32(params, i * 4, v);
            }
            NvStatus::OK
        }
        0x2080_1207 => {
            // NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND (24 B): { hClient, hChannel, vMemPtr: u64, zcullMode, pad }.
            if params.len() < 24 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let zcull_mode = rd32(params, 0x10);
            if zcull_mode > 3 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x2080_1208 => {
            // NV2080_CTRL_CMD_GR_SET_CTXSW_ZCULL_MODE (12 B)
            if params.len() < 12 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x2080_9009 => {
            // NV2080_CTRL_CMD_CLK_GET_PUBLIC_DOMAINS (8 B, verified live on GB202: [0x0, 0xd])
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 0, 0);
            wr32(params, 4, 0x0d); // GPC | SYS | MCLK
            NvStatus::OK
        }
        0x2080_9064 => {
            // NV2080_CTRL_CMD_CLK_GET_PUBLIC_DOMAINS_INFO (0x208 B, used by nvml.dll)
            if params.len() < 0x18 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let count = rd32(params, 4).min(16) as usize;
            let (gr_khz, mem_khz, vid_khz) = match identity.map(|id| id.arch_family) {
                Some(ArchFamily::Volta) => (1_530_000u32, 877_000u32, 1_350_000u32),
                Some(ArchFamily::Hopper) => (1_980_000u32, 2_619_000u32, 1_650_000u32),
                Some(ArchFamily::Ada) => (2_520_000u32, 10_501_000u32, 1_950_000u32),
                // Register #10 (perf-statics.md A3): per-board identity
                // table row (see handle_clk_get_info_v2); None/GB202
                // byte-identical, GB203 pinned GPC + serve-less 0 MCLK/VID
                // [A], unpinned 0/0/0 [A].
                _ => {
                    let fb = identity_statics_for(identity).clk_fallback_khz;
                    (fb.gpc_khz, fb.mem_khz, fb.vid_khz)
                }
            };
            for i in 0..count {
                let base = 8 + i * 0x18;
                if base + 0x18 > params.len() {
                    break;
                }
                let dom = rd32(params, base);
                let freq = match dom {
                    0x01 | 0x04 => gr_khz,
                    0x08 => mem_khz,
                    _ => vid_khz,
                };
                wr32(params, base + 4, 1);
                wr32(params, base + 8, freq);
                wr32(params, base + 12, freq);
            }
            NvStatus::OK
        }
        0x2080_e0af | 0x2080_a0a4 => {
            // NV2080_CTRL_CMD_PERF_LIMITS_SET_STATUS (0x2080_e0af, nvidia-smi -lgc) &
            // NV2080_CTRL_CMD_PERF_BOOST (0x2080_a0a4): accept on pre-GSP, forwarded to GSP-RM on Turing+.
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x00fe_0101 => {
            // NV00FE_CTRL_CMD_SUBMIT_OPERATIONS (NV_MEMORY_MAPPER, Linux PR #838 / Vulkan sparse bind):
            // Enforce admission cap (<= 256 ops per batch) and return NV_OK.
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let op_count = rd32(params, 0);
            if op_count > 256 {
                return NvStatus::INVALID_ARGUMENT;
            }
            wr32(params, 4, op_count); // operationsProcessedCount
            NvStatus::OK
        }
        0x00fe_0102 => {
            // NV00FE_CTRL_CMD_RESIZE_QUEUE (NV_MEMORY_MAPPER, Linux PR #838): cap queue size <= 4096.
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let new_size = rd32(params, 0);
            if new_size == 0 || new_size > 4096 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x0000_0293 => {
            // NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX (Datacenter/Tesla 582.99 / 621.14):
            // Report full unlocked P2P read/write/atomics (0x7) across all queried GPU pairs.
            if params.len() < 16 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let a_cnt = rd32(params, 0).min(8) as usize;
            let b_cnt = rd32(params, 4).min(8) as usize;
            for i in 0..a_cnt {
                for j in 0..b_cnt {
                    let off = 0x48 + (i * 8 + j) * 4;
                    if off + 4 <= params.len() {
                        wr32(params, off, 0x0000_0007); // READ | WRITE | ATOMICS unlocked
                    }
                }
            }
            NvStatus::OK
        }
        0x0000_027c | 0x0080_028a => {
            // NV0000_CTRL_CMD_GPU_SET_PERSISTENT_MODE & TCC/compute mode query (582.99 / 621.14).
            NvStatus::OK
        }
        0x2080_2080 => {
            // NV2080_CTRL_CMD_PERF_GET_VIRTUAL_PSTATE_INFO (Linux nvdriver PR #797):
            // For virtual P-state 0x400 (TURBO_BOOST), return GB202/arch boost frequency in kHz.
            if params.len() < 16 {
                return NvStatus::INVALID_ARGUMENT;
            }
            let vpstate_id = rd32(params, 0);
            let boost_khz = match identity.map(|id| id.arch_family) {
                Some(ArchFamily::Volta) => 1_530_000u32,
                Some(ArchFamily::Hopper) => 1_980_000u32,
                Some(ArchFamily::Ada) => 2_520_000u32,
                // Register #10 (perf-statics.md A4): per-board identity
                // table row; None/GB202 byte-identical [O], GB203 boards
                // pinned [E-pub], unpinned 0 [A].
                _ => identity_statics_for(identity).clk_fallback_khz.gpc_khz,
            };
            let freq = if vpstate_id == 0x400 || vpstate_id == 0x100 {
                boost_khz
            } else {
                boost_khz / 2
            };
            wr32(params, 4, 0); // pstate index P0
            wr32(params, 8, freq);
            wr32(params, 12, freq);
            NvStatus::OK
        }
        0x2080_2081 | 0x2080_2082 => {
            // NV2080_CTRL_CMD_PERF_GET/SET_PSTATES20_DATA
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x2080_3003 | 0x2080_3004 | 0x2080_3006 => {
            // NVLink error info / counters / inband data (582.99 / 621.14 Datacenter)
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x2080_3402 => {
            // ECC detailed error counts & client-exposed counters (582.99 / 621.14 Datacenter)
            if params.len() < 8 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x2080_3701..=0x2080_3703 => {
            // MIG / GPU Instance partition query & capacity (582.99 / 621.14 Datacenter)
            if params.len() < 4 {
                return NvStatus::INVALID_ARGUMENT;
            }
            NvStatus::OK
        }
        0x2080_e61e => {
            // Wave 27 (Linux nvdriver PR #796): refuse local power-limit mutation on GSP-RM GPUs.
            if identity.is_none_or(|id| id.gsp_firmware.is_some()) {
                NvStatus::NOT_SUPPORTED
            } else {
                NvStatus::OK
            }
        }
        _ => NvStatus::NOT_SUPPORTED,
    }
}

#[cfg(test)]
mod identity_statics_tests {
    //! GB203 identity-statics audit [V] (target/agent-notes/identity-statics.md
    //! finding F9): `chip_specs` must key the Blackwell2 arm by the probed chip
    //! id so a GB203 (RTX 5070 Ti, DEV_2C05) is never served the GB202/RTX 5090
    //! representative specs (name, device id, 32 GB VRAM, 512-bit, 170 SMs).
    //! Pins: [D] repo product table / Linux reference device tables,
    //! [E-pub] NVIDIA public specifications. GB202 and `None` keep the
    //! verified 5090 entry [O] (regression guard + offline default-5090
    //! convention); other Blackwell2 chips stay on the representative entry
    //! [A] (open item, no pins exist).
    use super::*;
    use crate::gpu::chip_arch::{ArchFamily, BootId};
    use crate::gpu::gsp_rpc::GspAbiVersion;

    fn identity(chip_id: u32) -> ProbedIdentity {
        let boot42 = (chip_id << 20) | (0xa << 16) | (0x1 << 12);
        ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: None,
            pci_device_id: None,
            pci_subsystem_id: None,
        }
    }

    /// Identity with a probed PCI device id (F12): board variants sharing
    /// one chip are distinguished by the device id, not the chip id.
    fn board(chip_id: u32, device_id: u16) -> ProbedIdentity {
        ProbedIdentity {
            pci_device_id: Some(device_id),
            pci_subsystem_id: Some(0x10b0),
            ..identity(chip_id)
        }
    }

    #[test]
    fn device_id_takes_precedence_over_chip_id() {
        // F12: GB203 board variants are distinguished by the probed PCI
        // device id, not the shared chip id 0x1b3.
        let ti = chip_specs(Some(board(0x1b3, 0x2c05)));
        assert_eq!(ti.name, b"NVIDIA GeForce RTX 5070 Ti\0");
        assert_eq!(ti.pci_device_id, 0x2c05);
        assert_eq!(ti.sm_count, 70);

        // RTX 5080 (DEV_2C02) — the other pinned GB203 variant [D]/[E-pub].
        let rx5080 = chip_specs(Some(board(0x1b3, 0x2c02)));
        assert_eq!(rx5080.name, b"NVIDIA GeForce RTX 5080\0");
        assert_eq!(rx5080.short_name, b"GB203\0");
        assert_eq!(rx5080.pci_device_id, 0x2c02); // [D] DEV_2C02
        assert_eq!(rx5080.vram_mb, 16 * 1024); // [E-pub] 16 GB GDDR7
        assert_eq!(rx5080.bus_width_bits, 256); // [E-pub]
        assert_eq!(rx5080.sm_count, 84); // [E-pub derived] 10752 / 128
        assert_eq!(rx5080.cc_major, 12); // [E-pub]
        assert_eq!(rx5080.pcie_gen, 5); // [E-pub]
        assert_eq!(rx5080.pcie_lanes, 16); // [E-pub]
        assert!(rx5080.uses_gsp);

        // GB202 + DEV_2B85 keeps the verified 5090 entry [O].
        let g5090 = chip_specs(Some(board(0x1b2, 0x2b85)));
        assert_eq!(g5090.name, b"NVIDIA GeForce RTX 5090\0");
        assert_eq!(g5090.pci_device_id, 0x2b85);
        assert_eq!(g5090.vram_mb, 32 * 1024);
        assert_eq!(g5090.sm_count, 170);
    }

    #[test]
    fn present_but_unpinned_device_id_gets_the_conservative_generic_entry() {
        // Unknown device id on GB203: no pinned board's name or specs are
        // served [A].
        let specs = chip_specs(Some(board(0x1b3, 0x9999)));
        assert_eq!(specs.name, b"NVIDIA GPU\0");
        assert_eq!(specs.short_name, b"UNKNOWN\0");
        // The probed device id itself is a fact and is served.
        assert_eq!(specs.pci_device_id, 0x9999);
        // Serve-less capacity fields: claim nothing unverified [A].
        assert_eq!(specs.vram_mb, 0);
        assert_eq!(specs.bus_width_bits, 0);
        assert_eq!(specs.sm_count, 0);
        // A known PRODUCTS-table device whose (chip, device) pair is not
        // pinned for serving (RTX 5090 D DEV_2B87 on chip 0x1b2) is also
        // conservative [A] — it is NOT served the 5090's entry.
        let specs = chip_specs(Some(board(0x1b2, 0x2b87)));
        assert_eq!(specs.name, b"NVIDIA GPU\0");
        assert_eq!(specs.pci_device_id, 0x2b87);
        assert_eq!(specs.vram_mb, 0);
        // Device-id-less identities keep the chip-keyed behavior (offline
        // convention, unchanged): chip 0x1b3 without a device id still gets
        // the 5070 Ti entry, chip 0x1b2 the 5090 entry.
        assert_eq!(chip_specs(Some(identity(0x1b3))).pci_device_id, 0x2c05);
        assert_eq!(chip_specs(Some(identity(0x1b2))).pci_device_id, 0x2b85);
    }

    #[test]
    fn device_keyed_serving_paths_follow_the_board() {
        // handle_gpu_name per (chip, device): the 5080 gets its own name.
        let mut long = [0xAAu8; 68];
        assert_eq!(
            handle_gpu_name(&chip_specs(Some(board(0x1b3, 0x2c02))), false, &mut long),
            NvStatus::OK
        );
        assert_eq!(&long[4..4 + 24], b"NVIDIA GeForce RTX 5080\0");

        // Mission requirement: the 5070 Ti (DEV_2C05) gets the RTX 5070 Ti
        // name / 16 GB / DEV_2C05 everywhere.
        let mut long = [0xAAu8; 68];
        assert_eq!(
            handle_gpu_name(&chip_specs(Some(board(0x1b3, 0x2c05))), false, &mut long),
            NvStatus::OK
        );
        assert_eq!(&long[4..4 + 27], b"NVIDIA GeForce RTX 5070 Ti\0");

        // handle_fb_info_v2 RAM_SIZE / BUS_WIDTH per board.
        let mut params = [0u8; 4 + 2 * 8];
        params[0..4].copy_from_slice(&2u32.to_le_bytes());
        params[4..8].copy_from_slice(&0x07u32.to_le_bytes()); // RAM_SIZE
        params[12..16].copy_from_slice(&0x05u32.to_le_bytes()); // BUS_WIDTH
        for (dev, vram_kib, bus) in [
            (0x2c05u16, 16 * 1024 * 1024u32, 256u32),
            (0x2c02u16, 16 * 1024 * 1024u32, 256u32),
            (0x2b85u16, 32 * 1024 * 1024u32, 512u32),
        ] {
            let chip = if dev == 0x2b85 { 0x1b2 } else { 0x1b3 };
            let mut fx = params;
            assert_eq!(
                handle_fb_info_v2(&chip_specs(Some(board(chip, dev))), &mut fx),
                NvStatus::OK
            );
            assert_eq!(u32::from_le_bytes(fx[8..12].try_into().unwrap()), vram_kib);
            assert_eq!(u32::from_le_bytes(fx[16..20].try_into().unwrap()), bus);
        }

        // handle_bus_pci_info serves the probed ven_dev / pciExtDeviceId.
        for (chip, dev) in [(0x1b3u32, 0x2c05u16), (0x1b3, 0x2c02), (0x1b2, 0x2b85)] {
            let mut pci = [0u8; 16];
            assert_eq!(
                handle_bus_pci_info(&chip_specs(Some(board(chip, dev))), &mut pci),
                NvStatus::OK
            );
            assert_eq!(
                u32::from_le_bytes(pci[0..4].try_into().unwrap()),
                (u32::from(dev) << 16) | 0x10de
            );
            assert_eq!(
                u32::from_le_bytes(pci[0x0c..0x10].try_into().unwrap()),
                u32::from(dev)
            );
        }

        // Unknown device id: the == 0x2b85-keyed consumers take their
        // conservative else-branches [A] — register #10 (perf-statics.md
        // A1): the else-branch now serves the identity table row, so a
        // present-but-unpinned pair gets serve-less 0/0 [A] instead of
        // another board's figures.
        let mut clk = [0u8; 12];
        assert_eq!(
            handle_clk_info(
                Some(board(0x1b3, 0x9999)),
                &chip_specs(Some(board(0x1b3, 0x9999))),
                &mut clk
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(clk[4..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(clk[8..12].try_into().unwrap()), 0);
        // ...while the pinned 5090 keeps its verified clocks [O].
        let mut clk = [0u8; 12];
        assert_eq!(
            handle_clk_info(
                Some(board(0x1b2, 0x2b85)),
                &chip_specs(Some(board(0x1b2, 0x2b85))),
                &mut clk
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(clk[4..8].try_into().unwrap()), 2_407_000);
        assert_eq!(
            u32::from_le_bytes(clk[8..12].try_into().unwrap()),
            14_000_000
        );
        // GB203 boards get their pinned GPC boost [E-pub] with serve-less
        // 0 MCLK [A] (no MHz pin exists in any allowed source).
        for (dev, gpc_khz) in [(0x2c05u16, 2_450_000u32), (0x2c02, 2_620_000)] {
            let id = Some(board(0x1b3, dev));
            let mut clk = [0u8; 12];
            assert_eq!(handle_clk_info(id, &chip_specs(id), &mut clk), NvStatus::OK);
            assert_eq!(
                u32::from_le_bytes(clk[4..8].try_into().unwrap()),
                gpc_khz,
                "GPC fallback for DEV_{dev:04x}"
            );
            assert_eq!(u32::from_le_bytes(clk[8..12].try_into().unwrap()), 0);
        }
        // Offline None convention: byte-identical 5090 entry [O].
        let mut clk = [0u8; 12];
        assert_eq!(
            handle_clk_info(None, &chip_specs(None), &mut clk),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(clk[4..8].try_into().unwrap()), 2_407_000);
        assert_eq!(
            u32::from_le_bytes(clk[8..12].try_into().unwrap()),
            14_000_000
        );
    }

    #[test]
    fn gb203_gets_its_pinned_specs() {
        let specs = chip_specs(Some(identity(0x1b3)));
        assert_eq!(specs.name, b"NVIDIA GeForce RTX 5070 Ti\0");
        assert_eq!(specs.short_name, b"GB203\0");
        assert_eq!(specs.pci_device_id, 0x2c05); // [D] DEV_2C05
        assert_eq!(specs.vram_mb, 16 * 1024); // [E-pub] 16 GB GDDR7
        assert_eq!(specs.bus_width_bits, 256); // [E-pub]
        assert_eq!(specs.sm_count, 70); // [E-pub derived] 8960 / 128
        assert_eq!(specs.cc_major, 12); // [E-pub] compute capability 12.0
        assert_eq!(specs.pcie_gen, 5); // [E-pub]
        assert_eq!(specs.pcie_lanes, 16); // [E-pub]
        assert!(specs.uses_gsp); // [D]/[H] GSP-RM boot observed on GB203
    }

    #[test]
    fn gb202_and_none_keep_the_verified_5090_entry() {
        for id in [None, Some(identity(0x1b2))] {
            let specs = chip_specs(id);
            assert_eq!(specs.name, b"NVIDIA GeForce RTX 5090\0");
            assert_eq!(specs.short_name, b"GB202-A\0");
            assert_eq!(specs.pci_device_id, 0x2b85);
            assert_eq!(specs.vram_mb, 32 * 1024);
            assert_eq!(specs.bus_width_bits, 512);
            assert_eq!(specs.sm_count, 170);
        }
        // Unpinned Blackwell2 chips keep the representative entry [A]
        // (status quo; open item in identity-statics.md — no pins exist).
        let specs = chip_specs(Some(identity(0x1b7)));
        assert_eq!(specs.pci_device_id, 0x2b85);
        assert_eq!(specs.vram_mb, 32 * 1024);
    }

    #[test]
    fn fb_info_v2_serves_the_identity_vram_size() {
        // NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE (0x07) is physical VRAM KiB.
        let mut params = [0u8; 4 + 2 * 8];
        params[0..4].copy_from_slice(&2u32.to_le_bytes());
        params[4..8].copy_from_slice(&0x07u32.to_le_bytes()); // RAM_SIZE
        params[12..16].copy_from_slice(&0x05u32.to_le_bytes()); // BUS_WIDTH

        let mut gb203 = params;
        assert_eq!(
            handle_fb_info_v2(&chip_specs(Some(identity(0x1b3))), &mut gb203),
            NvStatus::OK
        );
        assert_eq!(
            u32::from_le_bytes(gb203[8..12].try_into().unwrap()),
            16 * 1024 * 1024,
            "GB203 RAM_SIZE must be 16 GiB in KiB [E-pub]"
        );
        assert_eq!(
            u32::from_le_bytes(gb203[16..20].try_into().unwrap()),
            256,
            "GB203 BUS_WIDTH must be 256-bit [E-pub]"
        );

        // GB202 regression guard: unchanged 32 GiB / 512-bit [O].
        let mut gb202 = params;
        assert_eq!(
            handle_fb_info_v2(&chip_specs(Some(identity(0x1b2))), &mut gb202),
            NvStatus::OK
        );
        assert_eq!(
            u32::from_le_bytes(gb202[8..12].try_into().unwrap()),
            32 * 1024 * 1024
        );
        assert_eq!(u32::from_le_bytes(gb202[16..20].try_into().unwrap()), 512);
    }

    #[test]
    fn gpu_name_serves_the_identity_name() {
        // Long name lands at +0x04 (4-byte flags prefix), short name at +0x00.
        let mut long = [0xAAu8; 68];
        assert_eq!(
            handle_gpu_name(&chip_specs(Some(identity(0x1b3))), false, &mut long),
            NvStatus::OK
        );
        assert_eq!(&long[4..4 + 27], b"NVIDIA GeForce RTX 5070 Ti\0");

        let mut short = [0xAAu8; 64];
        assert_eq!(
            handle_gpu_name(&chip_specs(Some(identity(0x1b3))), true, &mut short),
            NvStatus::OK
        );
        assert_eq!(&short[0..6], b"GB203\0");

        // GB202 regression guard [O].
        let mut long202 = [0xAAu8; 68];
        assert_eq!(
            handle_gpu_name(&chip_specs(Some(identity(0x1b2))), false, &mut long202),
            NvStatus::OK
        );
        assert_eq!(&long202[4..4 + 24], b"NVIDIA GeForce RTX 5090\0");
    }
}

#[cfg(test)]
mod perf_statics_clk_tests {
    //! Register #10 CPU-side clock fallback audit [V]
    //! (target/agent-notes/perf-statics.md A2-A4): the no-session
    //! `handle_clk_get_info_v2` / `0x2080_9064` / `0x2080_2080` catch-all
    //! arms must serve the per-board identity table row, not GB202 figures
    //! for every chip. GB202/`None` stay byte-identical [O] (regression
    //! guard + offline default-5090 convention); GB203 boards get their
    //! pinned GPC boost [E-pub] with serve-less 0 MCLK/VID [A] (no MHz pin
    //! exists in any allowed source); unpinned classes get 0 [A].
    use super::*;
    use crate::gpu::chip_arch::{ArchFamily, BootId};
    use crate::gpu::gsp_rpc::GspAbiVersion;

    fn identity(chip_id: u32) -> ProbedIdentity {
        let boot42 = (chip_id << 20) | (0xa << 16) | (0x1 << 12);
        ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: None,
            pci_device_id: None,
            pci_subsystem_id: None,
        }
    }

    fn board(chip_id: u32, device_id: u16) -> ProbedIdentity {
        ProbedIdentity {
            pci_device_id: Some(device_id),
            pci_subsystem_id: Some(0x10b0),
            ..identity(chip_id)
        }
    }

    /// `0x2080_9064` with one GPC (0x01) and one MCLK (0x08) domain entry.
    fn public_domains_info(identity: Option<ProbedIdentity>) -> (u32, u32, u32) {
        let mut params = [0u8; 0x208];
        params[4..8].copy_from_slice(&2u32.to_le_bytes()); // count
        params[8..12].copy_from_slice(&1u32.to_le_bytes()); // domain 0: GPC
        params[0x20..0x24].copy_from_slice(&8u32.to_le_bytes()); // domain 1: MCLK
        assert_eq!(
            dispatch_rm_control(identity, 0x2080_9064, &mut params),
            NvStatus::OK
        );
        (
            u32::from_le_bytes(params[16..20].try_into().unwrap()), // entry0 freq
            u32::from_le_bytes(params[40..44].try_into().unwrap()), // entry1 freq
            u32::from_le_bytes(params[20..24].try_into().unwrap()), // entry0 freq2
        )
    }

    #[test]
    fn clk_get_info_v2_serves_the_per_board_row() {
        use crate::gpu::gsp_clk_perf as clk;
        let mut params = [0u8; clk::LEN_CLK_GET_INFO_V2];
        params[4..8].copy_from_slice(&2u32.to_le_bytes()); // count
        params[8 + 4..8 + 8].copy_from_slice(&clk::CLK_DOMAIN_GPCCLK.to_le_bytes());
        params[8 + 48 + 4..8 + 48 + 8].copy_from_slice(&clk::CLK_DOMAIN_MCLK.to_le_bytes());

        // GB202 / None: byte-identical to the previous hardcoded catch-all [O].
        for id in [None, Some(identity(0x1b2)), Some(board(0x1b2, 0x2b85))] {
            let mut p = params;
            assert_eq!(dispatch_rm_control(id, 0x2080_9004, &mut p), NvStatus::OK);
            assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), 2_407_000);
            assert_eq!(
                u32::from_le_bytes(p[64..68].try_into().unwrap()),
                14_001_000
            );
        }
        // GB203 boards: pinned GPC [E-pub], serve-less 0 MCLK [A].
        for (dev, gpc) in [(0x2c05u16, 2_450_000u32), (0x2c02, 2_620_000)] {
            let mut p = params;
            assert_eq!(
                dispatch_rm_control(Some(board(0x1b3, dev)), 0x2080_9004, &mut p),
                NvStatus::OK
            );
            assert_eq!(
                u32::from_le_bytes(p[16..20].try_into().unwrap()),
                gpc,
                "GPC for DEV_{dev:04x}"
            );
            assert_eq!(u32::from_le_bytes(p[64..68].try_into().unwrap()), 0);
        }
        // Device-id-less GB203 keeps the chip-keyed 5070 Ti row.
        let mut p = params;
        assert_eq!(
            dispatch_rm_control(Some(identity(0x1b3)), 0x2080_9004, &mut p),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), 2_450_000);
        // Present-but-unpinned pair and other unpinned chips: 0/0 [A].
        for id in [Some(board(0x1b3, 0x9999)), Some(identity(0x1b7))] {
            let mut p = params;
            assert_eq!(dispatch_rm_control(id, 0x2080_9004, &mut p), NvStatus::OK);
            assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), 0);
            assert_eq!(u32::from_le_bytes(p[64..68].try_into().unwrap()), 0);
        }
    }

    #[test]
    fn public_domains_info_serves_the_per_board_row() {
        // GB202 / None: byte-identical [O].
        for id in [None, Some(identity(0x1b2)), Some(board(0x1b2, 0x2b85))] {
            let (gpc, mem, _) = public_domains_info(id);
            assert_eq!(gpc, 2_407_000);
            assert_eq!(mem, 14_001_000);
        }
        // GB203 boards: pinned GPC [E-pub], serve-less 0 MCLK [A].
        for (dev, gpc) in [(0x2c05u16, 2_450_000u32), (0x2c02, 2_620_000)] {
            let (g, m, _) = public_domains_info(Some(board(0x1b3, dev)));
            assert_eq!(g, gpc, "GPC for DEV_{dev:04x}");
            assert_eq!(m, 0);
        }
        // Unpinned: 0/0 [A].
        let (g, m, _) = public_domains_info(Some(board(0x1b3, 0x9999)));
        assert_eq!((g, m), (0, 0));
        let (g, m, _) = public_domains_info(Some(identity(0x1b7)));
        assert_eq!((g, m), (0, 0));
    }

    #[test]
    fn virtual_pstate_info_serves_the_per_board_boost() {
        // 0x2080_2080 with vpstate 0x400 (TURBO_BOOST): reply freq at +0x08.
        let boost = |id: Option<ProbedIdentity>| {
            let mut params = [0u8; 16];
            params[0..4].copy_from_slice(&0x400u32.to_le_bytes());
            assert_eq!(
                dispatch_rm_control(id, 0x2080_2080, &mut params),
                NvStatus::OK
            );
            u32::from_le_bytes(params[8..12].try_into().unwrap())
        };
        // GB202 / None: byte-identical [O].
        for id in [None, Some(identity(0x1b2)), Some(board(0x1b2, 0x2b85))] {
            assert_eq!(boost(id), 2_407_000);
        }
        // GB203 boards: pinned [E-pub].
        assert_eq!(boost(Some(board(0x1b3, 0x2c05))), 2_450_000);
        assert_eq!(boost(Some(board(0x1b3, 0x2c02))), 2_620_000);
        assert_eq!(boost(Some(identity(0x1b3))), 2_450_000); // chip-keyed
                                                             // Unpinned: 0 [A].
        assert_eq!(boost(Some(board(0x1b3, 0x9999))), 0);
        assert_eq!(boost(Some(identity(0x1b7))), 0);
    }
}
