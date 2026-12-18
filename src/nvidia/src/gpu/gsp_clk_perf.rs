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
}
