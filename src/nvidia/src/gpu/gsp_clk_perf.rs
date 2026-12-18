//! GSP-RM clock / perf-state (pstate) query codecs for Blackwell (`GB202`/`GB203`).
//!
//! Pure `#![no_std]`, `#![forbid(unsafe_code)]` wire codecs ported from the open-source
//! Linux `nvdriver` reference (`src/nvidia/src/gpu/hwmon_telemetry.rs`), which derived them
//! from live GSP-RM 580.x behavior. Read-only query side only; the gated set side lives in
//! the same module (added with the `EnableClockPerfControl` gate).
//!
//! Control IDs and layouts:
//! - `NV2080_CTRL_CMD_CLK_GET_INFO_V2` (`0x2080_9004`, 1544 B): current clock per domain.
//!   Request: `+0x04` entry count, entries at `+0x08 + i*48` with the domain selector at
//!   `+0x04` inside each entry. Reply fills the current kHz at entry `+0x08`.
//! - `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` (`0x2080_2068`, 4 B): reply is a bitmask
//!   (`1 << N`; `0x01` = P0, `0x100` = P8), live-verified [O] on RTX 5090 621.01.
//!
//! Gated set side (default OFF, see [`live_forward_allowed`]):
//! - `NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_INFO` (`0x2080_9029`, 904 B) /
//!   `..._GET_CONTROL` (`0x2080_9030`, 1544 B) / `..._SET_CONTROL` (`0x2080_d031`, 1544 B):
//!   the programmable clock-domain VF-offset sequence NVML uses for
//!   `nvmlDeviceSetGpcClkVfOffset` / `nvmlDeviceSetMemClkVfOffset`, ported from Linux
//!   `nvdriver` `src/nvidia/src/gpu/gsp_clk_offset.rs` (observed on AD107 GSP-RM 580.196.07).

/// `NV2080_CTRL_CMD_CLK_GET_INFO_V2` (`0x2080_9004`, 1544 B).
pub const CMD_CLK_GET_INFO_V2: u32 = 0x2080_9004;
pub const LEN_CLK_GET_INFO_V2: usize = 1544;
pub const CLK_DOMAIN_GPCCLK: u32 = 0x0000_0001;
pub const CLK_DOMAIN_MCLK: u32 = 0x0000_0010;

/// `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` (`0x2080_2068`, 4 B).
pub const CMD_PERF_GET_CURRENT_PSTATE: u32 = 0x2080_2068;
pub const LEN_PERF_GET_CURRENT_PSTATE: usize = 4;

/// Scratch bytes a caller must provide for [`ClockPerfSample`] queries
/// (the largest query request, `CLK_GET_INFO_V2`).
pub const QUERY_SCRATCH_BYTES: usize = LEN_CLK_GET_INFO_V2;

const CLK_ENTRY_BYTES: usize = 48;
const CLK_MAX_ENTRIES: usize = 32;

/// One read-only clock/perf snapshot decoded from live GSP-RM replies.
/// `None` fields mean the corresponding query failed or returned no data;
/// callers must fall back to their static values rather than publishing zeros.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockPerfSample {
    /// Current GPCCLK (graphics) in MHz.
    pub gpc_mhz: Option<u32>,
    /// Current MCLK (memory) in MHz.
    pub mem_mhz: Option<u32>,
    /// Current P-state index (`0..=15`; P0 = max performance).
    pub pstate: Option<u32>,
}

#[inline(always)]
fn rd32(buf: &[u8], off: usize) -> Option<u32> {
    let b = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline(always)]
fn wr32(buf: &mut [u8], off: usize, v: u32) {
    let b = v.to_le_bytes();
    buf[off] = b[0];
    buf[off + 1] = b[1];
    buf[off + 2] = b[2];
    buf[off + 3] = b[3];
}

/// Encodes a `0x2080_9004` (`CLK_GET_INFO_V2`) request for GPCCLK and MCLK.
///
/// Ported from `nvdriver` `hwmon_telemetry.rs::encode_clk_get_info_v2_req`.
#[inline(never)]
pub fn encode_clk_get_info_v2_req(buf: &mut [u8]) -> bool {
    if buf.len() < LEN_CLK_GET_INFO_V2 {
        return false;
    }
    wr32(buf, 0x00, 0);
    wr32(buf, 0x04, 2);
    wr32(buf, 8 + 4, CLK_DOMAIN_GPCCLK);
    wr32(buf, 8 + CLK_ENTRY_BYTES + 4, CLK_DOMAIN_MCLK);
    true
}

/// Decodes `(gpc_mhz, mem_mhz)` from a `0x2080_9004` reply (`None` if a domain is
/// absent or reports zero kHz).
///
/// Ported from `nvdriver` `hwmon_telemetry.rs::decode_clk_get_info_v2`.
#[inline(never)]
pub fn decode_clk_get_info_v2(buf: &[u8]) -> (Option<u32>, Option<u32>) {
    let Some(count) = rd32(buf, 0x04) else {
        return (None, None);
    };
    let count = (count as usize).min(CLK_MAX_ENTRIES);
    let mut gpc = None;
    let mut mem = None;
    for i in 0..count {
        let base = 8 + i * CLK_ENTRY_BYTES;
        if base + 12 > buf.len() {
            break;
        }
        let dom = rd32(buf, base + 4).unwrap_or(0);
        let khz = rd32(buf, base + 8).unwrap_or(0);
        if khz == 0 {
            continue;
        }
        let mhz = khz / 1000;
        if dom == CLK_DOMAIN_GPCCLK && mhz > 0 {
            gpc = Some(mhz);
        } else if dom == CLK_DOMAIN_MCLK && mhz > 0 {
            mem = Some(mhz);
        }
    }
    (gpc, mem)
}

/// Decodes the current P-state index (`0..=15`) from a `0x2080_2068` bitmask reply.
///
/// Ported from `nvdriver` `hwmon_telemetry.rs::decode_current_pstate`.
#[inline(never)]
pub fn decode_current_pstate(buf: &[u8]) -> Option<u32> {
    let mask = rd32(buf, 0x00)?;
    if mask == 0 {
        return None;
    }
    let idx = mask.trailing_zeros();
    (idx <= 15).then_some(idx)
}

// ---------------------------------------------------------------------------
// Gated set side (default OFF)
// ---------------------------------------------------------------------------

/// `NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_INFO` (`0x2080_9029`, 904 B).
pub const CMD_CLK_DOMAINS_GET_INFO: u32 = 0x2080_9029;
pub const LEN_CLK_DOMAINS_GET_INFO: usize = 904;
/// `NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_CONTROL` (`0x2080_9030`, 1544 B).
pub const CMD_CLK_DOMAINS_GET_CONTROL: u32 = 0x2080_9030;
/// `NV2080_CTRL_CMD_CLK_CLK_DOMAINS_SET_CONTROL` (`0x2080_d031`, 1544 B).
pub const CMD_CLK_DOMAINS_SET_CONTROL: u32 = 0x2080_d031;
pub const LEN_CLK_DOMAINS_CONTROL: usize = 1544;

/// `NV2080_CTRL_CMD_PERF_LIMITS_SET_STATUS(V2)` (`0x2080_e0af`): the
/// `nvidia-smi -lgc` locked-clocks perf-limits mutation (80,904 B wire size).
pub const CMD_PERF_LIMITS_SET_STATUS: u32 = 0x2080_e0af;
/// `NV2080_CTRL_CMD_PERF_BOOST` (`0x2080_200a`, Linux `nvdriver` `gpu.rs`).
pub const CMD_PERF_BOOST: u32 = 0x2080_200a;
/// `NV2080_CTRL_CMD_PERF_SET_PSTATES20_DATA` (`0x2080_2082`).
pub const CMD_PERF_SET_PSTATES20_DATA: u32 = 0x2080_2082;
/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET` (`0x2080_e61e`).
pub const CMD_PMGR_PWR_POLICY_LIMIT_SET: u32 = 0x2080_e61e;

const DOMAIN_HEADER_BYTES: usize = 8;
const MAX_DOMAINS: usize = 32;
const INFO_STRIDE: usize = 28;
const CTRL_STRIDE: usize = 48;

/// Classification of a clock/perf RM control for the live-forward gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockPerfClass {
    /// Read-only query: always allowed to reach live GSP-RM (default ON).
    Query,
    /// Mutating control: only reaches live GSP-RM when the driver setting
    /// gate (`EnableClockPerfControl`, default OFF) is explicitly enabled.
    Set,
    /// Not a clock/perf control: the gate has no opinion.
    Other,
}

/// Classifies clock/perf RM control IDs.
///
/// Sources: Linux `nvdriver` `src/nvidia/src/rmapi/gpu.rs` /
/// `src/nvidia/src/gpu/hwmon_telemetry.rs` / `gsp_clk_offset.rs` control tables,
/// cross-checked against this repo's `rmapi/controls.rs` REA pins. Note:
/// `0x2080_a0a4` is classified Query because the Linux reference pins it as
/// `NV2080_CTRL_CMD_PERF_VPSTATES_GET_INFO` (a 67,396 B reply-filling query);
/// the older comment in `rmapi/controls.rs` labeling it `PERF_BOOST` is
/// inaccurate and needs REA confirmation before any live use.
#[inline(never)]
pub const fn classify_clock_perf_control(cmd: u32) -> ClockPerfClass {
    match cmd {
        CMD_CLK_GET_INFO_V2
        | CMD_PERF_GET_CURRENT_PSTATE
        | CMD_CLK_DOMAINS_GET_INFO
        | CMD_CLK_DOMAINS_GET_CONTROL
        | 0x2080_1001 // CLK_GET_DOMAINS
        | 0x2080_1002 // CLK_GET_INFO
        | 0x2080_1005 // CLK_GET_PSTATES2_INFO
        | 0x2080_1008 // CLK_GET_EXTENDED_INFO
        | 0x2080_9009 // CLK_GET_PUBLIC_DOMAINS
        | 0x2080_9064 // CLK_GET_PUBLIC_DOMAINS_INFO
        | 0x2080_2080 // PERF_GET_VIRTUAL_PSTATE_INFO
        | 0x2080_2081 // PERF_GET_PSTATES20_DATA
        | 0x2080_2083 // PERF_GET_UTILIZATION
        | 0x2080_a009 // PERF_GET_CURRENT_PSTATE_INDEX
        | 0x2080_a060 // PERF_GET_PSTATES20_BOOST
        | 0x2080_a097 // PERF_GET_UTILIZATION_V2
        | 0x2080_a0a4 // PERF_VPSTATES_GET_INFO (Linux gpu.rs:295)
        | 0x2080_a0a6 // PERF_VPSTATES_GET_CONTROL
        | 0x2080_a0a7 // PERF_PSTATES_GET_INFO
        | 0x2080_a0a8 // PERF_PSTATES_GET_STATUS
        => ClockPerfClass::Query,
        CMD_CLK_DOMAINS_SET_CONTROL
        | CMD_PERF_LIMITS_SET_STATUS
        | CMD_PERF_BOOST
        | CMD_PERF_SET_PSTATES20_DATA
        | CMD_PMGR_PWR_POLICY_LIMIT_SET
        => ClockPerfClass::Set,
        _ => ClockPerfClass::Other,
    }
}

/// Returns true if `cmd` may be forwarded flat to live GSP-RM given the
/// driver-wide clock/perf set gate `set_enabled` (default OFF).
///
/// Read-only queries are always allowed; mutating clock/perf controls are
/// only forwarded when the gate is explicitly enabled; all other controls
/// are left to the transport-level pointer checks (`gsp_pointer_controls`).
#[inline(never)]
pub const fn live_forward_allowed(cmd: u32, set_enabled: bool) -> bool {
    match classify_clock_perf_control(cmd) {
        ClockPerfClass::Query => true,
        ClockPerfClass::Set => set_enabled,
        ClockPerfClass::Other => true,
    }
}

/// One programmable clock domain entry extracted from `0x2080_9029`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainRange {
    pub index: u8,
    pub min_khz: i32,
    pub max_khz: i32,
}

impl DomainRange {
    /// Clamps `target_khz` to the VBIOS-advertised `[min_khz, max_khz]` range.
    #[inline]
    pub fn clamp_khz(self, target_khz: i64) -> i32 {
        let lo = i64::from(self.min_khz);
        let hi = i64::from(self.max_khz);
        if lo > hi {
            return 0;
        }
        target_khz.clamp(lo, hi) as i32
    }
}

/// Discovered programmable `GPCCLK` and `MCLK` slots from `0x2080_9029`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProgDomains {
    pub prog_mask: u32,
    pub gpc: Option<DomainRange>,
    pub mclk: Option<DomainRange>,
}

/// Result of patching a `0x2080_9030` control buffer for `0x2080_d031`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppliedOffsets {
    pub gpc_khz: i32,
    pub mclk_khz: i32,
    /// Bit 0 = GPCCLK patched, bit 1 = MCLK patched.
    pub patched_mask: u32,
}

/// Bounds-checked little-endian write: stores nothing when the value does
/// not lie wholly inside `buf` (mirrors Linux `nvdriver` `le::set::u32`).
#[inline(always)]
fn set32(buf: &mut [u8], off: usize, v: u32) {
    if let Some(b) = buf.get_mut(off..off + 4) {
        b.copy_from_slice(&v.to_le_bytes());
    }
}

/// Parses `0x2080_9029` (`GET_INFO`, 904 B) and returns programmable GPCCLK/MCLK ranges.
///
/// Ported from `nvdriver` `gsp_clk_offset.rs::parse_prog_domains`.
/// Layout: `+0x00` objMask, `+0x04` progMask, per-domain descriptor at
/// `+0x08 + i*28` with domain at `+0x04`, `freq_delta_max_khz` (i32) at `+0x10`
/// and `freq_delta_min_khz` (i32) at `+0x14`.
#[inline(never)]
pub fn parse_prog_domains(info: &[u8]) -> Option<ProgDomains> {
    if info.len() < LEN_CLK_DOMAINS_GET_INFO {
        return None;
    }
    let obj_mask = rd32(info, 0)?;
    let prog_mask = rd32(info, 4)? & obj_mask;
    let mut out = ProgDomains {
        prog_mask,
        gpc: None,
        mclk: None,
    };
    let mut i = 0usize;
    while i < MAX_DOMAINS {
        if (prog_mask & (1u32 << i)) != 0 {
            let base = DOMAIN_HEADER_BYTES + i * INFO_STRIDE;
            let domain = rd32(info, base + 0x04)?;
            let max_khz = rd32(info, base + 0x10)? as i32;
            let min_khz = rd32(info, base + 0x14)? as i32;
            if min_khz <= max_khz {
                let range = DomainRange {
                    index: i as u8,
                    min_khz,
                    max_khz,
                };
                if domain == CLK_DOMAIN_GPCCLK && out.gpc.is_none() {
                    out.gpc = Some(range);
                } else if domain == CLK_DOMAIN_MCLK && out.mclk.is_none() {
                    out.mclk = Some(range);
                }
            }
        }
        i += 1;
    }
    Some(out)
}

/// Prepares a `0x2080_9030` (`GET_CONTROL`, 1544 B) request buffer with the
/// `progMask` from `0x2080_9029` at offset `+0x04` (required input for GSP-RM).
///
/// Ported from `nvdriver` `gsp_clk_offset.rs::prepare_get_control`.
#[inline(never)]
pub fn prepare_get_control(domains: &ProgDomains, control: &mut [u8]) {
    control.fill(0);
    set32(control, 4, domains.prog_mask);
}

/// Patches a `0x2080_9030` (`GET_CONTROL`, 1544 B) reply buffer in place for
/// `0x2080_d031` (`SET_CONTROL`).
///
/// Ported from `nvdriver` `gsp_clk_offset.rs::patch_control_offsets`:
/// - `gpc_offset_mhz`: core offset in MHz (`1 MHz = 1000 kHz`).
/// - `mem_offset_mhz`: effective memory offset in MHz matching NVML
///   `nvmlDeviceSetMemClkVfOffset` (`1 MHz effective = 500 kHz` real MCLK).
///
/// A zero offset leaves that domain untouched. Non-zero offsets are clamped to
/// the VBIOS `[min_khz, max_khz]` range discovered from `0x2080_9029`.
/// Per-domain control record at `+0x08 + i*48` takes the signed `delta_khz`
/// at `+0x08` inside the record.
#[inline(never)]
pub fn patch_control_offsets(
    domains: &ProgDomains,
    control: &mut [u8],
    gpc_offset_mhz: i32,
    mem_offset_mhz: i32,
) -> AppliedOffsets {
    let mut out = AppliedOffsets::default();
    if control.len() < LEN_CLK_DOMAINS_CONTROL {
        return out;
    }
    let obj_mask = rd32(control, 0).unwrap_or(0);
    let prog_mask = rd32(control, 4).unwrap_or(0) & obj_mask;
    if gpc_offset_mhz != 0 {
        if let Some(gpc) = domains.gpc {
            let idx = usize::from(gpc.index);
            if idx < MAX_DOMAINS && (prog_mask & (1u32 << idx)) != 0 {
                let khz = gpc.clamp_khz(i64::from(gpc_offset_mhz).saturating_mul(1000));
                if khz != 0 {
                    set32(
                        control,
                        DOMAIN_HEADER_BYTES + idx * CTRL_STRIDE + 0x08,
                        khz as u32,
                    );
                    out.gpc_khz = khz;
                    out.patched_mask |= 1;
                }
            }
        }
    }
    if mem_offset_mhz != 0 {
        if let Some(mclk) = domains.mclk {
            let idx = usize::from(mclk.index);
            if idx < MAX_DOMAINS && (prog_mask & (1u32 << idx)) != 0 {
                let khz = mclk.clamp_khz(i64::from(mem_offset_mhz).saturating_mul(500));
                if khz != 0 {
                    set32(
                        control,
                        DOMAIN_HEADER_BYTES + idx * CTRL_STRIDE + 0x08,
                        khz as u32,
                    );
                    out.mclk_khz = khz;
                    out.patched_mask |= 2;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors the `nvdriver` hwmon test vector: 1500 MHz GPC / 6001 MHz MCLK reply.
    #[test]
    fn clk_get_info_v2_request_encoding_matches_linux_reference() {
        let mut buf = [0u8; LEN_CLK_GET_INFO_V2];
        assert!(encode_clk_get_info_v2_req(&mut buf));
        assert_eq!(rd32(&buf, 0x00), Some(0));
        assert_eq!(rd32(&buf, 0x04), Some(2));
        assert_eq!(rd32(&buf, 8 + 4), Some(CLK_DOMAIN_GPCCLK));
        assert_eq!(rd32(&buf, 8 + CLK_ENTRY_BYTES + 4), Some(CLK_DOMAIN_MCLK));
        // Short buffers are rejected without writes.
        let mut short = [0u8; 64];
        assert!(!encode_clk_get_info_v2_req(&mut short));
        assert_eq!(short, [0u8; 64]);
    }

    #[test]
    fn clk_get_info_v2_reply_decoding_matches_linux_reference() {
        let mut buf = [0u8; LEN_CLK_GET_INFO_V2];
        assert!(encode_clk_get_info_v2_req(&mut buf));
        wr32(&mut buf, 8 + 8, 1_500_000); // 1500 MHz GPC
        wr32(&mut buf, 8 + CLK_ENTRY_BYTES + 8, 6_001_000); // 6001 MHz MCLK
        assert_eq!(decode_clk_get_info_v2(&buf), (Some(1500), Some(6001)));

        // Zero kHz and unknown domains are reported as absent, never as 0 MHz.
        let mut zero = [0u8; LEN_CLK_GET_INFO_V2];
        assert!(encode_clk_get_info_v2_req(&mut zero));
        assert_eq!(decode_clk_get_info_v2(&zero), (None, None));
        let mut unknown = [0u8; LEN_CLK_GET_INFO_V2];
        assert!(encode_clk_get_info_v2_req(&mut unknown));
        wr32(&mut unknown, 8 + 4, 0x0000_0020);
        wr32(&mut unknown, 8 + 8, 500_000);
        assert_eq!(decode_clk_get_info_v2(&unknown), (None, None));

        // A truncated buffer never panics and yields no data.
        assert_eq!(decode_clk_get_info_v2(&[0u8; 8]), (None, None));
    }

    #[test]
    fn current_pstate_decodes_bitmask_to_index() {
        // Live-verified [O] on RTX 5090 621.01: bitmask, 1 << N.
        let mut buf = [0u8; LEN_PERF_GET_CURRENT_PSTATE];
        wr32(&mut buf, 0, 1 << 0);
        assert_eq!(decode_current_pstate(&buf), Some(0)); // P0
        wr32(&mut buf, 0, 1 << 8);
        assert_eq!(decode_current_pstate(&buf), Some(8)); // P8
        wr32(&mut buf, 0, 0);
        assert_eq!(decode_current_pstate(&buf), None);
        wr32(&mut buf, 0, 1 << 16);
        assert_eq!(decode_current_pstate(&buf), None); // out of range
        assert_eq!(decode_current_pstate(&[0u8; 2]), None); // truncated
    }

    #[test]
    fn sample_default_has_no_valid_fields() {
        let s = ClockPerfSample::default();
        assert_eq!(s.gpc_mhz, None);
        assert_eq!(s.mem_mhz, None);
        assert_eq!(s.pstate, None);
    }

    // ---- Gated set side (ported from Linux gsp_clk_offset.rs tests) ----

    /// Observed RTX 4060 (AD107) `0x2080_9029` reply fixture (Linux reference).
    fn rtx4060_info_fixture() -> [u8; LEN_CLK_DOMAINS_GET_INFO] {
        let mut buf = [0u8; LEN_CLK_DOMAINS_GET_INFO];
        set32(&mut buf, 0x00, 0x0000_00ff);
        set32(&mut buf, 0x04, 0x0000_0003);
        // Domain 0: GPCCLK [-1000 MHz, +1000 MHz]
        set32(&mut buf, 0x08, 0x0000_0101);
        set32(&mut buf, 0x0c, CLK_DOMAIN_GPCCLK);
        set32(&mut buf, 0x10, 0x0000_0001);
        set32(&mut buf, 0x18, 1_000_000u32);
        set32(&mut buf, 0x1c, (-1_000_000i32) as u32);
        // Domain 1: MCLK [-1000 MHz real, +3000 MHz real] ([-2000, +6000] effective)
        set32(&mut buf, 0x24, 0x0000_0101);
        set32(&mut buf, 0x28, CLK_DOMAIN_MCLK);
        set32(&mut buf, 0x2c, 0x0000_0004);
        set32(&mut buf, 0x34, 3_000_000u32);
        set32(&mut buf, 0x38, (-1_000_000i32) as u32);
        buf
    }

    fn rtx4060_ctrl_fixture() -> [u8; LEN_CLK_DOMAINS_CONTROL] {
        let mut buf = [0u8; LEN_CLK_DOMAINS_CONTROL];
        set32(&mut buf, 0x00, 0x0000_00ff);
        set32(&mut buf, 0x04, 0x0000_0003);
        set32(&mut buf, 0x08, 0x0000_0101);
        set32(&mut buf, 0x38, 0x0000_0101);
        buf
    }

    #[test]
    fn parses_rtx4060_domains_and_patches_exact_nvml_offsets() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).expect("valid 904-byte info");
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: -1_000_000,
                max_khz: 1_000_000,
            })
        );
        assert_eq!(
            domains.mclk,
            Some(DomainRange {
                index: 1,
                min_khz: -1_000_000,
                max_khz: 3_000_000,
            })
        );
        assert_eq!(domains.prog_mask, 0x0000_0003);

        let mut req = [0xffu8; LEN_CLK_DOMAINS_CONTROL];
        prepare_get_control(&domains, &mut req);
        assert_eq!(rd32(&req, 0), Some(0));
        assert_eq!(rd32(&req, 4), Some(0x0000_0003));
        assert_eq!(rd32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 150, 500);
        assert_eq!(applied.gpc_khz, 150_000);
        assert_eq!(applied.mclk_khz, 250_000);
        assert_eq!(applied.patched_mask, 3);
        // Must match exact observed NVML diff offsets: 0x0010 and 0x0040.
        assert_eq!(rd32(&ctrl, 0x0010), Some(150_000));
        assert_eq!(rd32(&ctrl, 0x0040), Some(250_000));
    }

    #[test]
    fn clamps_extreme_and_negative_offsets_to_vbios_bounds() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 5000, -9000);
        assert_eq!(applied.gpc_khz, 1_000_000);
        assert_eq!(applied.mclk_khz, -1_000_000);
        assert_eq!(applied.patched_mask, 3);
        assert_eq!(rd32(&ctrl, 0x0010), Some(1_000_000));
        assert_eq!(rd32(&ctrl, 0x0040), Some((-1_000_000i32) as u32));
    }

    #[test]
    fn rejects_short_buffers_and_noop_zero_offsets() {
        assert!(parse_prog_domains(&[0u8; 64]).is_none());
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 0, 0);
        assert_eq!(applied, AppliedOffsets::default());
        assert_eq!(rd32(&ctrl, 0x0010), Some(0));
        assert_eq!(rd32(&ctrl, 0x0040), Some(0));
        // Short control buffers are never written out of bounds.
        let mut short = [0xaau8; 64];
        let applied = patch_control_offsets(&domains, &mut short, 150, 500);
        assert_eq!(applied, AppliedOffsets::default());
        assert_eq!(short, [0xaau8; 64]);
    }

    #[test]
    fn classification_gates_sets_and_allows_queries() {
        // Read-only queries: always allowed, gate or not.
        for cmd in [
            CMD_CLK_GET_INFO_V2,
            CMD_PERF_GET_CURRENT_PSTATE,
            CMD_CLK_DOMAINS_GET_INFO,
            CMD_CLK_DOMAINS_GET_CONTROL,
            0x2080_9009,
            0x2080_9064,
            0x2080_a0a4,
        ] {
            assert_eq!(classify_clock_perf_control(cmd), ClockPerfClass::Query);
            assert!(live_forward_allowed(cmd, false));
            assert!(live_forward_allowed(cmd, true));
        }
        // Mutating controls: blocked while the gate is off.
        for cmd in [
            CMD_CLK_DOMAINS_SET_CONTROL,
            CMD_PERF_LIMITS_SET_STATUS,
            CMD_PERF_BOOST,
            CMD_PERF_SET_PSTATES20_DATA,
            CMD_PMGR_PWR_POLICY_LIMIT_SET,
        ] {
            assert_eq!(classify_clock_perf_control(cmd), ClockPerfClass::Set);
            assert!(!live_forward_allowed(cmd, false));
            assert!(live_forward_allowed(cmd, true));
        }
        // Unrelated controls are left to the transport-level checks.
        assert_eq!(
            classify_clock_perf_control(0x2080_0110),
            ClockPerfClass::Other
        );
        assert!(live_forward_allowed(0x2080_0110, false));
    }
}
