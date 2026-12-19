//! GSP-RM thermal / power telemetry query codecs for Blackwell (`GB202`/`GB203`).
//!
//! Pure `#![no_std]`, `#![forbid(unsafe_code)]` wire codecs ported from the open-source
//! Linux `nvdriver` reference (`src/nvidia/src/gpu/hwmon_telemetry.rs` and
//! `src/nvidia/kernel/ga10x.rs::probe_hwmon_static`/`poll_hwmon`), which derived them
//! from live GSP-RM 580.x behavior; the Windows repo additionally pins
//! `NV2080_CTRL_CMD_THERM_POLICY_GET_STATUS` (`0x2080_852b`) from its own live
//! RTX 5090 (GB202, R620) captures (commit `0846653`).
//!
//! Evidence status of every control here:
//! - `0x2080_852b` (3324 B): pinned in this repo [O] (live RTX 5090 GSP-RM) and in the
//!   Linux reference R580/615 tables (captured userspace `paramsSize` 3324 [O],
//!   `abi_tests.rs` `CAPTURED_615`). The T.Limit decode at `+0x2e0` is this repo's own
//!   live-derived layout [O] (GB202); the TjMax constant is a GB202 pin — per-chip TjMax
//!   for other architectures is unverified [A].
//! - `0x2080_a612` / `0x2080_a618`: control IDs and reply layouts pinned by the Linux
//!   reference [D]; both IDs also appear in the Linux `CAPTURED_615` table [O]
//!   (RTX 4090, stock 615.71.09 userspace sent 54352 B / 20512 B and was answered).
//! - `0x2080_a613` / `0x2080_a61f`: IDs and decode layouts pinned only by the Linux
//!   reference (live 580.x derivation + libnvidia-ml 580.178.04 cross-references) [D].
//!   They are NOT live-verified on the Windows R620 target [A]; the kernel-wddm poll
//!   path therefore keeps them behind the opt-in `EnableLivePowerTelemetry` gate
//!   (default OFF), and every decode is plausibility-range-checked so an
//!   unexpected layout yields "no value" instead of a wrong number.
//!
//! Note: this repo's `rmapi/controls.rs` cmd table carries *different*, unverified
//! PMGR power IDs (`0x2080_2604`/`0x2080_2612`) for its CPU-side emulation; those do
//! not match any Linux reference pin and are treated as unresolved [A] (see
//! `target/agent-notes/clocks-live.md`).

/// `NV2080_CTRL_CMD_THERM_POLICY_GET_STATUS` (`0x2080_852b`, 3324 B).
pub const CMD_THERM_POLICY_GET_STATUS: u32 = 0x2080_852b;
pub const LEN_THERM_POLICY_GET_STATUS: usize = 0xcfc;

/// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO` (`0x2080_a612`, 11680 B).
pub const CMD_PMGR_PWR_MONITOR_GET_INFO: u32 = 0x2080_a612;
pub const LEN_PMGR_PWR_MONITOR_GET_INFO: usize = 11680;

/// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS` (`0x2080_a613`, 16916 B).
pub const CMD_PMGR_PWR_MONITOR_GET_STATUS: u32 = 0x2080_a613;
pub const LEN_PMGR_PWR_MONITOR_GET_STATUS: usize = 16916;

/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO` (`0x2080_a618`, 8620 B).
pub const CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
pub const LEN_PMGR_PWR_POLICY_GET_INFO: usize = 8620;

/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET` (`0x2080_a61f`, 8 B).
///
/// The Linux reference `rmapi/gpu.rs` labels the same ID `..._ARB_INPUT_GET`; the
/// hwmon use (reading the active power cap, matching libnvidia-ml
/// `nvmlDeviceGetPowerManagementLimit`) is the output/arbitrated read.
pub const CMD_PMGR_PWR_POLICY_LIMIT_GET: u32 = 0x2080_a61f;
pub const LEN_PMGR_PWR_POLICY_LIMIT_GET: usize = 8;

/// Discovery state for one static telemetry metadata query (all-zero = `PROBE_PENDING`).
pub const PROBE_PENDING: u8 = 0;
pub const PROBE_READY: u8 = 1;
pub const PROBE_UNSUPPORTED: u8 = 2;

/// Returns `true` for RM status codes indicating a control command or sub-object is
/// permanently unsupported on this GPU/VBIOS (as opposed to a transient RPC/transport/
/// busy failure), so the caller can latch the query off instead of retrying forever.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::is_permanent_unsupported_rm_status`;
/// values verified there against NVIDIA 580.178.04 `common/inc/nvstatuscodes.h`.
#[inline(never)]
pub const fn is_permanent_unsupported_rm_status(status: u32) -> bool {
    matches!(
        status,
        0x24 // NV_ERR_INVALID_COMMAND
        | 0x54 // NV_ERR_NOT_COMPATIBLE
        | 0x56 // NV_ERR_NOT_SUPPORTED
        | 0x57 // NV_ERR_OBJECT_NOT_FOUND
    )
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

/// Encodes a `0x2080_852b` (`THERM_POLICY_GET_STATUS`) request.
///
/// Extracted from this repo's `gsp_session.rs::query_live_temp_deci_c` (live RTX 5090
/// GSP-RM, commit `0846653`): request word `+0x00` = 3.
#[inline(never)]
pub fn encode_therm_policy_status_req(buf: &mut [u8]) -> bool {
    if buf.len() < LEN_THERM_POLICY_GET_STATUS {
        return false;
    }
    wr32(buf, 0x00, 3);
    true
}

/// Decodes the live GPU temperature in deci-Celsius (`1 = 0.1 C`, matching
/// `DXGK_ADAPTER_PERFDATA`) from a `0x2080_852b` reply.
///
/// Extracted from this repo's `gsp_session.rs::query_live_temp_deci_c` [O] (live RTX
/// 5090 GB202): the reply carries a T.Limit margin in S24.8 fixed-point at `+0x2e0`;
/// the temperature is `tj_max_24_8 - margin`. `tj_max_24_8` is the chip's TjMax in
/// S24.8 (`90 * 256` = 90.0 C on GB202; other architectures are unverified [A]).
/// Returns `None` when the margin is outside `(0, 100 C]`, i.e. no plausible reading.
#[inline(never)]
pub fn decode_therm_policy_status_deci_c(buf: &[u8], tj_max_24_8: i32) -> Option<u32> {
    let t_limit_24_8 = rd32(buf, 0x2e0)? as i32;
    if t_limit_24_8 <= 0 || t_limit_24_8 > 100 * 256 {
        return None;
    }
    let temp_24_8 = tj_max_24_8.saturating_sub(t_limit_24_8);
    let deci_c = ((i64::from(temp_24_8) * 10 + 128) / 256).clamp(0, 1250) as u32;
    Some(deci_c)
}

/// Extracts the power monitor channel mask from a `0x2080_a612` reply.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::parse_pwr_monitor_info`:
/// `channelMask` is at `+0x08` (`super.objMask` after the 8-byte header), with the
/// `+0x04` word as fallback.
#[inline(never)]
pub fn parse_pwr_monitor_info(buf: &[u8]) -> Option<u32> {
    let mask8 = rd32(buf, 0x08).unwrap_or(0);
    if mask8 != 0 {
        return Some(mask8);
    }
    let mask4 = rd32(buf, 0x04).unwrap_or(0);
    (mask4 != 0).then_some(mask4)
}

/// Encodes a `0x2080_a613` (`PMGR_PWR_MONITOR_GET_STATUS`) request.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::encode_pwr_monitor_status_req`.
#[inline(never)]
pub fn encode_pwr_monitor_status_req(buf: &mut [u8], channel_mask: u32) -> bool {
    if buf.len() < LEN_PMGR_PWR_MONITOR_GET_STATUS || channel_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 0xff);
    wr32(buf, 0x04, channel_mask);
    true
}

/// Decodes total GPU board power in microwatts from a `0x2080_a613` reply.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::decode_pwr_monitor_status`:
/// mill watts (u32) at `+0x08`, plausibility window `1..=2_000_000` mW
/// (1 W..2 kW). The window is the whole contract for the value — an unexpected
/// layout yields `None` rather than a wrong number.
#[inline(never)]
pub fn decode_pwr_monitor_status(buf: &[u8]) -> Option<u64> {
    let mw = rd32(buf, 0x08)?;
    if (1..=2_000_000).contains(&mw) {
        Some(u64::from(mw) * 1000)
    } else {
        None
    }
}

/// Selects the `0x2080_a61f` request index the way libnvidia-ml 580.178.04 does
/// (`nvmlDeviceGetPowerManagementLimit`): `1` when `policyIdxs[0]` (`+0x28`) is
/// present, else `8` when `policyIdxs[2]` (`+0x2a`) is present, else `3` when
/// `policyIdxMap[3]` (`+0x47`) is present (`0xff` = absent). All are literal
/// semantic indices.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::parse_pwr_policy_info`.
#[inline(never)]
pub fn parse_pwr_policy_info(buf: &[u8]) -> Option<u8> {
    if buf.len() < 0x30 {
        return None;
    }
    if buf[0x28] != 0xff {
        Some(0x01)
    } else if buf[0x2a] != 0xff {
        Some(0x08)
    } else if buf.len() > 0x47 && buf[0x47] != 0xff {
        Some(0x03)
    } else {
        None
    }
}

/// Encodes a `0x2080_a61f` (`PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`) request.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::encode_pwr_policy_limit_req`.
#[inline(never)]
pub fn encode_pwr_policy_limit_req(buf: &mut [u8], policy_idx: u8) -> bool {
    if buf.len() < LEN_PMGR_PWR_POLICY_LIMIT_GET || policy_idx >= 32 {
        return false;
    }
    buf[0] = policy_idx;
    true
}

/// Decodes the active GPU power cap in microwatts from a `0x2080_a61f` reply.
///
/// Ported from Linux `nvdriver` `hwmon_telemetry.rs::decode_pwr_policy_limit`:
/// milliwatts (u32) at `+0x04`, plausibility window `1_000..=2_000_000` mW.
#[inline(never)]
pub fn decode_pwr_policy_limit(buf: &[u8]) -> Option<u64> {
    let mw = rd32(buf, 0x04)?;
    if (1_000..=2_000_000).contains(&mw) {
        Some(u64::from(mw) * 1000)
    } else {
        None
    }
}

/// Outcome of one `0x2080_a61f` candidate probe inside
/// [`PwrDiscovery::verify_pol_limit_index`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitProbe {
    /// Reply OK and the cap decoded inside the plausibility window.
    Plausible,
    /// Reply OK but the decode was rejected (implausible value) — keep trying.
    Implausible,
    /// Transient RM status — remember it, keep trying other candidates.
    Transient,
    /// Permanent unsupported status — skip this candidate silently.
    Permanent,
    /// Transport-level failure — abort the whole poll.
    Transport,
}

/// Per-adapter power-telemetry discovery state (valid all-zero).
///
/// Minimal port of the Linux `nvdriver` `HwmonDiscovery` power rows
/// (`hwmon_telemetry.rs`) and the `ga10x.rs::probe_hwmon_static` power probes.
/// Permanent-unsupported responses latch `PROBE_UNSUPPORTED` and are never
/// retried; transient failures stay `PROBE_PENDING` and retry on a later poll.
/// The Linux exponential probe backoff is NOT ported: the Windows poll is
/// already rate-limited by the telemetry TTL [D] (documented in
/// `target/agent-notes/clocks-live.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PwrDiscovery {
    /// `0x2080_a612` monitor-info probe state.
    pub mon_state: u8,
    /// Discovered power monitor channel mask (valid when `mon_state == PROBE_READY`).
    pub mon_mask: u32,
    /// `0x2080_a618` policy-info probe state.
    pub pol_info_state: u8,
    /// Semantic policy index hint from `0x2080_a618` (literal `1`/`8`/`3`).
    pub pol_hint: u8,
    /// `0x2080_a61f` limit-index verification state.
    pub pol_limit_state: u8,
    /// Verified working `0x2080_a61f` index (valid when `pol_limit_state == PROBE_READY`).
    pub pol_idx: u8,
}

impl PwrDiscovery {
    /// Records the outcome of one `0x2080_a612` exchange.
    ///
    /// `rm_status` is `Some(status)` for an RM reply (`0` = OK) and `None` for a
    /// transport-level failure (state untouched; the caller aborts the poll).
    /// `mask` is the parsed channel mask when the reply was OK.
    #[inline(never)]
    pub fn observe_mon_info(&mut self, rm_status: Option<u32>, mask: Option<u32>) {
        if self.mon_state != PROBE_PENDING {
            return;
        }
        match rm_status {
            None => {}
            Some(0) => match mask {
                Some(m) if m != 0 => {
                    self.mon_mask = m;
                    self.mon_state = PROBE_READY;
                }
                _ => self.mon_state = PROBE_UNSUPPORTED,
            },
            Some(st) if is_permanent_unsupported_rm_status(st) => {
                self.mon_state = PROBE_UNSUPPORTED;
            }
            Some(_) => {}
        }
    }

    /// Records the outcome of one `0x2080_a618` exchange (same contract as
    /// [`PwrDiscovery::observe_mon_info`]; `idx` is the parsed semantic hint).
    #[inline(never)]
    pub fn observe_pol_info(&mut self, rm_status: Option<u32>, idx: Option<u8>) {
        if self.pol_info_state != PROBE_PENDING {
            return;
        }
        match rm_status {
            None => {}
            Some(0) => match idx {
                Some(i) => {
                    self.pol_hint = i;
                    self.pol_info_state = PROBE_READY;
                }
                None => self.pol_info_state = PROBE_UNSUPPORTED,
            },
            Some(st) if is_permanent_unsupported_rm_status(st) => {
                self.pol_info_state = PROBE_UNSUPPORTED;
            }
            Some(_) => {}
        }
    }

    /// Verifies which semantic policy index answers `0x2080_a61f`, porting the
    /// Linux `ga10x.rs::probe_hwmon_static` candidate loop: the `0x2080_a618` hint
    /// first, then the literal indices `1`, `8`, `0`, `2`, `3`.
    ///
    /// The Linux loop also tries a boot-discovered TGP policy index between the
    /// hint and the literals; that source control is not ported to the Windows
    /// driver yet [D], so the candidate list starts at the hint.
    ///
    /// Returns `false` when a candidate probe hit a transport failure (the caller
    /// must abort the whole poll); the state is left `PROBE_PENDING` in that case.
    #[inline(never)]
    pub fn verify_pol_limit_index(&mut self, mut probe: impl FnMut(u8) -> LimitProbe) -> bool {
        if self.pol_info_state == PROBE_PENDING || self.pol_limit_state != PROBE_PENDING {
            return true;
        }
        let hint = if self.pol_info_state == PROBE_READY {
            self.pol_hint
        } else {
            0xff
        };
        let candidates = [hint, 0x01, 0x08, 0x00, 0x02, 0x03];
        let mut saw_transient = false;
        for cand in candidates {
            if cand >= 32 {
                continue;
            }
            match probe(cand) {
                LimitProbe::Plausible => {
                    self.pol_idx = cand;
                    self.pol_limit_state = PROBE_READY;
                    return true;
                }
                LimitProbe::Implausible | LimitProbe::Permanent => {}
                LimitProbe::Transient => saw_transient = true,
                LimitProbe::Transport => return false,
            }
        }
        if !saw_transient {
            self.pol_limit_state = PROBE_UNSUPPORTED;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors the Linux `hwmon_telemetry.rs` `pwr_policy_limit_decode_bounds` vector.
    #[test]
    fn pwr_policy_limit_decode_bounds() {
        let mut cap = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_GET];
        assert!(!encode_pwr_policy_limit_req(&mut cap, 32));
        assert!(!encode_pwr_policy_limit_req(&mut cap[..7], 1));
        for (mw, uw) in [
            (999, None),
            (1_000, Some(1_000_000)),
            (60_000, Some(60_000_000)),
            (2_000_000, Some(2_000_000_000)),
            (2_000_001, None),
        ] {
            wr32(&mut cap, 0x04, mw);
            assert_eq!(decode_pwr_policy_limit(&cap), uw, "{mw} mW");
        }
        assert_eq!(decode_pwr_policy_limit(&cap[..7]), None);
    }

    /// Mirrors the Linux `power_clocks_util_pstate_and_mirror_reply` power vectors.
    #[test]
    fn pwr_monitor_and_policy_info_vectors() {
        let mut mon_info = [0u8; 0x20];
        wr32(&mut mon_info, 0x08, 0x83);
        assert_eq!(parse_pwr_monitor_info(&mon_info), Some(0x83));
        // Zero masks parse as absent.
        let zero = [0u8; 0x20];
        assert_eq!(parse_pwr_monitor_info(&zero), None);
        // +0x04 fallback when +0x08 is zero.
        let mut fallback = [0u8; 0x20];
        wr32(&mut fallback, 0x04, 0x5);
        assert_eq!(parse_pwr_monitor_info(&fallback), Some(0x5));

        let mut pol_info = [0xffu8; 0x58];
        assert_eq!(parse_pwr_policy_info(&pol_info), None);
        pol_info[0x47] = 2; // policyIdxMap[3] present -> semantic fallback 3
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(3));
        pol_info[0x2a] = 4; // policyIdxs[2] present -> stock sends literal 8
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(8));
        pol_info[0x28] = 7; // policyIdxs[0] present -> stock sends literal 1
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(1));
        // Short buffers never panic and yield nothing.
        assert_eq!(parse_pwr_policy_info(&[0u8; 0x10]), None);

        let mut pwr = [0u8; LEN_PMGR_PWR_MONITOR_GET_STATUS];
        assert!(encode_pwr_monitor_status_req(&mut pwr, 0x83));
        assert_eq!(rd32(&pwr, 0x00), Some(0xff));
        assert_eq!(rd32(&pwr, 0x04), Some(0x83));
        assert!(!encode_pwr_monitor_status_req(&mut pwr, 0));
        wr32(&mut pwr, 0x08, 45_250); // 45.25 W
        assert_eq!(decode_pwr_monitor_status(&pwr), Some(45_250_000));
        // Plausibility window edges.
        wr32(&mut pwr, 0x08, 0);
        assert_eq!(decode_pwr_monitor_status(&pwr), None);
        wr32(&mut pwr, 0x08, 2_000_001);
        assert_eq!(decode_pwr_monitor_status(&pwr), None);
        assert_eq!(decode_pwr_monitor_status(&pwr[..8]), None);
    }

    /// The `0x2080_852b` decode extracted from `query_live_temp_deci_c` must keep
    /// its exact live-derived semantics (GB202 TjMax 90 C).
    #[test]
    fn therm_policy_status_decode_matches_live_derived_semantics() {
        let mut buf = [0u8; LEN_THERM_POLICY_GET_STATUS];
        assert!(encode_therm_policy_status_req(&mut buf));
        assert_eq!(rd32(&buf, 0x00), Some(3));
        assert!(!encode_therm_policy_status_req(&mut buf[..0x100]));

        let tj_max_24_8: i32 = 90 * 256;
        // Margin 3 C -> 87.0 C -> 870 deci-C.
        wr32(&mut buf, 0x2e0, 3 * 256);
        assert_eq!(
            decode_therm_policy_status_deci_c(&buf, tj_max_24_8),
            Some(870)
        );
        // Margin 0 or negative is not a plausible reading.
        wr32(&mut buf, 0x2e0, 0);
        assert_eq!(decode_therm_policy_status_deci_c(&buf, tj_max_24_8), None);
        wr32(&mut buf, 0x2e0, (-256i32) as u32);
        assert_eq!(decode_therm_policy_status_deci_c(&buf, tj_max_24_8), None);
        // Margin above 100 C is rejected.
        wr32(&mut buf, 0x2e0, 101 * 256);
        assert_eq!(decode_therm_policy_status_deci_c(&buf, tj_max_24_8), None);
        // Truncated buffers never panic.
        assert_eq!(
            decode_therm_policy_status_deci_c(&buf[..0x100], tj_max_24_8),
            None
        );
        // Rounding: margin 2.5 C -> 87.5 C -> 875 deci-C.
        wr32(&mut buf, 0x2e0, (5 * 256) / 2);
        assert_eq!(
            decode_therm_policy_status_deci_c(&buf, tj_max_24_8),
            Some(875)
        );
    }

    #[test]
    fn permanent_unsupported_statuses_are_exact() {
        for st in [0x24u32, 0x54, 0x56, 0x57] {
            assert!(is_permanent_unsupported_rm_status(st), "{st:#x}");
        }
        for st in [0u32, 0x1f, 0x0a, 0x65, 0x58, 0x12] {
            assert!(!is_permanent_unsupported_rm_status(st), "{st:#x}");
        }
    }

    #[test]
    fn mon_discovery_latches_and_retries() {
        let mut d = PwrDiscovery::default();
        assert_eq!(d.mon_state, PROBE_PENDING);
        // Transient status: stays pending (retry later).
        d.observe_mon_info(Some(0x0a), None);
        assert_eq!(d.mon_state, PROBE_PENDING);
        // Transport failure: untouched.
        d.observe_mon_info(None, None);
        assert_eq!(d.mon_state, PROBE_PENDING);
        // OK with a mask: ready.
        d.observe_mon_info(Some(0), Some(0x83));
        assert_eq!(d.mon_state, PROBE_READY);
        assert_eq!(d.mon_mask, 0x83);
        // Latched: further outcomes are ignored.
        d.observe_mon_info(Some(0x56), None);
        assert_eq!(d.mon_state, PROBE_READY);

        // OK with no parseable mask: unsupported, never retried.
        let mut d2 = PwrDiscovery::default();
        d2.observe_mon_info(Some(0), None);
        assert_eq!(d2.mon_state, PROBE_UNSUPPORTED);
        d2.observe_mon_info(Some(0), Some(0x83));
        assert_eq!(d2.mon_state, PROBE_UNSUPPORTED);

        // Permanent unsupported: latched off.
        let mut d3 = PwrDiscovery::default();
        d3.observe_mon_info(Some(0x56), None);
        assert_eq!(d3.mon_state, PROBE_UNSUPPORTED);
    }

    #[test]
    fn pol_discovery_and_candidate_loop_match_linux() {
        // Hint present -> tried first and chosen when plausible.
        let mut d = PwrDiscovery::default();
        d.observe_pol_info(Some(0), Some(0x08));
        assert_eq!(d.pol_info_state, PROBE_READY);
        assert_eq!(d.pol_hint, 0x08);
        let mut tried = [0u8; 8];
        let mut n = 0usize;
        let ok = d.verify_pol_limit_index(|cand| {
            tried[n] = cand;
            n += 1;
            if cand == 0x08 {
                LimitProbe::Plausible
            } else {
                LimitProbe::Implausible
            }
        });
        assert!(ok);
        assert_eq!(d.pol_limit_state, PROBE_READY);
        assert_eq!(d.pol_idx, 0x08);
        assert_eq!(&tried[..n], &[0x08]);

        // No hint (policy info unsupported) -> literal candidates in Linux order.
        let mut d2 = PwrDiscovery::default();
        d2.observe_pol_info(Some(0x56), None);
        assert_eq!(d2.pol_info_state, PROBE_UNSUPPORTED);
        let mut order = [0u8; 8];
        let mut m = 0usize;
        let ok2 = d2.verify_pol_limit_index(|cand| {
            order[m] = cand;
            m += 1;
            if cand == 0x03 {
                LimitProbe::Plausible
            } else {
                LimitProbe::Permanent
            }
        });
        assert!(ok2);
        assert_eq!(d2.pol_idx, 0x03);
        assert_eq!(&order[..m], &[0x01, 0x08, 0x00, 0x02, 0x03]);

        // All candidates implausible/permanent with no transient -> unsupported.
        let mut d3 = PwrDiscovery::default();
        d3.observe_pol_info(Some(0), None); // OK but unparseable -> unsupported
        let ok3 = d3.verify_pol_limit_index(|_| LimitProbe::Implausible);
        assert!(ok3);
        assert_eq!(d3.pol_limit_state, PROBE_UNSUPPORTED);

        // A transient keeps the state pending for a later retry.
        let mut d4 = PwrDiscovery::default();
        d4.observe_pol_info(Some(0), Some(0x01));
        let ok4 = d4.verify_pol_limit_index(|_| LimitProbe::Transient);
        assert!(ok4);
        assert_eq!(d4.pol_limit_state, PROBE_PENDING);

        // Transport aborts and leaves the state pending.
        let mut d5 = PwrDiscovery::default();
        d5.observe_pol_info(Some(0), Some(0x01));
        let ok5 = d5.verify_pol_limit_index(|_| LimitProbe::Transport);
        assert!(!ok5);
        assert_eq!(d5.pol_limit_state, PROBE_PENDING);

        // Verification never runs while the policy info is still pending.
        let mut d6 = PwrDiscovery::default();
        let ok6 = d6.verify_pol_limit_index(|_| panic!("must not probe"));
        assert!(ok6);
        assert_eq!(d6.pol_limit_state, PROBE_PENDING);
    }
}
