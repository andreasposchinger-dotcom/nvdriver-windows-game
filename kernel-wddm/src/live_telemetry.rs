//! Live GSP-RM telemetry TTL cache (roadmap P2 — dynamic clock rates).
//!
//! Serves the WDDM `QueryAdapterInfo` perf paths (NodePerfData / AdapterPerfData)
//! and the admin perf-counter IOCTL snapshot from short-TTL cached live GSP-RM
//! queries instead of issuing a ring round-trip per reader or publishing static
//! constants. Design (REA-first, evidence-tagged):
//!
//! - **What is polled** (all read-only RM controls, sent to the internal
//!   subdevice object over the live R620 ring):
//!   - GPCCLK/MCLK via `CLK_GET_INFO_V2` `0x2080_9004` and the P-state via
//!     `PERF_GET_CURRENT_PSTATE` `0x2080_2068` — pinned in both repos and
//!     live-verified [O] on RTX 5090 621.01 (commit `b1f0e31`); default ON.
//!   - Temperature via `THERM_POLICY_GET_STATUS` `0x2080_852b` — this repo's own
//!     live-derived [O] layout (commit `0846653`); default ON. The TjMax constant
//!     (90 C) is a GB202 pin; per-chip TjMax for other architectures is [A].
//!   - Board power / power cap via `0x2080_a612`/`0x2080_a613`/`0x2080_a618`/
//!     `0x2080_a61f` — pinned only by the Linux `nvdriver` reference (live 580.x
//!     derivation [D]; `a612`/`a618` also captured from stock 615.71.09 [O]),
//!     NOT live-verified on Windows R620 [A] — therefore gated behind the
//!     opt-in `EnableLivePowerTelemetry` driver setting (default OFF, commit
//!     `c5c9bfa`). Every decode is plausibility-range-checked.
//! - **Identity safety without an arch whitelist** [D-ported from Linux
//!   `HwmonDiscovery`]: any control that answers with a permanent-unsupported RM
//!   status (`0x24`/`0x54`/`0x56`/`0x57`) is latched off and never retried until
//!   driver reload (or an adapter-owner switch). This bounds the blast radius on
//!   silicon whose layouts are unverified (e.g. GB203 [A]) while keeping the
//!   verified read-only queries default-ON, matching the Linux reference, which
//!   gates these controls by runtime discovery probe rather than arch lists.
//! - **TTL**: at most one poll per [`TTL_TICKS`] (100 ms) per adapter, so the
//!   submit hot path is never blocked and readers never wait on the ring.
//!   Stamped on every attempt regardless of outcome (rate-limited retries,
//!   ported from Linux `hwmon_adapter.c`).
//! - **Fallback semantics**: a failed/absent field keeps its last good value;
//!   a field that never succeeded reads as `None` so callers apply their
//!   documented static fallback. No value is ever published from a failed
//!   exchange (reply copyback only happens on RM status OK).
//! - **IRQL**: the read side ([`read_for`]/[`read_published`]) is a handful of
//!   relaxed atomic loads — allocation-free, lock-free, safe at any IRQL up to
//!   DIRQL. The refresh side ([`refresh_if_due`]) runs only at PASSIVE_LEVEL
//!   (NonPagedPool scratch + ring round-trip under the GSP lock); its only
//!   callers are `DxgkDdiQueryAdapterInfo` and the admin device dispatch, both
//!   PASSIVE_LEVEL.
//! - **Multi-adapter**: the cache is owner-tagged by adapter context pointer.
//!   A refresh from a different adapter wipes the previous owner's values,
//!   latches and discovery state; readers of a non-owner adapter read `None`
//!   and keep their static fallbacks. Single-adapter (the gaming-rig target)
//!   is always exact; multi-adapter is best-effort [D].

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

use nv_win_abi::NvStatus;
use nv_win_core::gpu::gsp_clk_perf as clk;
use nv_win_core::gpu::gsp_telemetry as tele;

use crate::dxgk::{GspLockGuard, WddmAdapterContext};
use crate::gsp_session::GspRuntimeSession;
use crate::klog;
use crate::nt::{ExAllocatePool2, ExFreePoolWithTag, NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED};
use crate::pci::MappedBar0;

/// Poll TTL: 100 ms in `KeQueryUnbiasedInterruptTime` 100 ns units.
pub const TTL_TICKS: u64 = 1_000_000;

/// Scratch bytes needed when the power gate is ON (largest query:
/// `PMGR_PWR_MONITOR_GET_STATUS`, 16916 B).
pub const REFRESH_SCRATCH_BYTES: usize = tele::LEN_PMGR_PWR_MONITOR_GET_STATUS;
/// Scratch bytes needed when the power gate is OFF (largest query:
/// `THERM_POLICY_GET_STATUS`, 3324 B > `CLK_GET_INFO_V2` 1544 B).
pub const REFRESH_SCRATCH_BYTES_NO_PWR: usize = tele::LEN_THERM_POLICY_GET_STATUS;

/// GB202 TjMax in S24.8 for the `0x2080_852b` T.Limit decode [A: per-chip pin open].
const TJMAX_24_8_GB202: i32 = 90 * 256;

// Valid-bit mask for published fields (also written into the IOCTL snapshot).
pub const VALID_GPC_MHZ: u32 = 1 << 0;
pub const VALID_MEM_MHZ: u32 = 1 << 1;
pub const VALID_PSTATE: u32 = 1 << 2;
pub const VALID_TEMP_DECI_C: u32 = 1 << 3;
pub const VALID_POWER_MW: u32 = 1 << 4;
pub const VALID_POWER_CAP_MW: u32 = 1 << 5;

// Permanent-unsupported latch bits (clk covers GPCCLK+MCLK of 0x2080_9004).
const LATCH_CLK: u32 = 1 << 0;
const LATCH_PSTATE: u32 = 1 << 1;
const LATCH_TEMP: u32 = 1 << 2;

static OWNER: AtomicU64 = AtomicU64::new(0);
static LAST_REFRESH: AtomicU64 = AtomicU64::new(0);
static ATTEMPTED: AtomicU8 = AtomicU8::new(0);
static VALID: AtomicU32 = AtomicU32::new(0);
static GPC_MHZ: AtomicU32 = AtomicU32::new(0);
static MEM_MHZ: AtomicU32 = AtomicU32::new(0);
static PSTATE: AtomicU32 = AtomicU32::new(0);
static TEMP_DECI_C: AtomicU32 = AtomicU32::new(0);
static POWER_MW: AtomicU32 = AtomicU32::new(0);
static POWER_CAP_MW: AtomicU32 = AtomicU32::new(0);
static REFRESH_FAILURES: AtomicU64 = AtomicU64::new(0);
static LATCHED: AtomicU32 = AtomicU32::new(0);
static REFRESH_BUSY: AtomicU8 = AtomicU8::new(0);

// Power discovery state (written only under REFRESH_BUSY; never read lock-free).
static PWR_MON_STATE: AtomicU8 = AtomicU8::new(tele::PROBE_PENDING);
static PWR_MON_MASK: AtomicU32 = AtomicU32::new(0);
static PWR_POL_INFO_STATE: AtomicU8 = AtomicU8::new(tele::PROBE_PENDING);
static PWR_POL_HINT: AtomicU8 = AtomicU8::new(0);
static PWR_POL_LIMIT_STATE: AtomicU8 = AtomicU8::new(tele::PROBE_PENDING);
static PWR_POL_IDX: AtomicU8 = AtomicU8::new(0);

/// One consistent read of the cached telemetry. `None` fields mean "no live
/// value ever published" — callers apply their documented static fallback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TelemetryReading {
    pub gpc_mhz: Option<u32>,
    pub mem_mhz: Option<u32>,
    pub pstate: Option<u32>,
    pub temp_deci_c: Option<u32>,
    pub power_mw: Option<u32>,
    pub power_cap_mw: Option<u32>,
    pub last_refresh_ticks: u64,
    pub refresh_failures: u64,
}

impl TelemetryReading {
    /// Valid-bit mask of the published fields (VALID_* constants), for the
    /// admin perf-counter snapshot extension.
    #[inline(never)]
    pub fn valid_mask(&self) -> u32 {
        (if self.gpc_mhz.is_some() {
            VALID_GPC_MHZ
        } else {
            0
        }) | (if self.mem_mhz.is_some() {
            VALID_MEM_MHZ
        } else {
            0
        }) | (if self.pstate.is_some() {
            VALID_PSTATE
        } else {
            0
        }) | (if self.temp_deci_c.is_some() {
            VALID_TEMP_DECI_C
        } else {
            0
        }) | (if self.power_mw.is_some() {
            VALID_POWER_MW
        } else {
            0
        }) | (if self.power_cap_mw.is_some() {
            VALID_POWER_CAP_MW
        } else {
            0
        })
    }
}

/// Returns true when a poll is due: the first attempt is never gated, and later
/// attempts are rate-limited to one per [`TTL_TICKS`]. The wrapping subtraction
/// is wrap-safe across the full 100 ns counter width, so an ancient stamp can
/// never compare young (ported from Linux `hwmon_adapter.c`).
#[inline(never)]
pub fn refresh_due(now: u64, last: u64, attempted: bool) -> bool {
    !attempted || now.wrapping_sub(last) >= TTL_TICKS
}

#[inline(always)]
fn field(valid: u32, bit: u32, slot: &AtomicU32) -> Option<u32> {
    if valid & bit != 0 {
        Some(slot.load(Ordering::Relaxed))
    } else {
        None
    }
}

fn read_fields() -> TelemetryReading {
    let valid = VALID.load(Ordering::Acquire);
    TelemetryReading {
        gpc_mhz: field(valid, VALID_GPC_MHZ, &GPC_MHZ),
        mem_mhz: field(valid, VALID_MEM_MHZ, &MEM_MHZ),
        pstate: field(valid, VALID_PSTATE, &PSTATE),
        temp_deci_c: field(valid, VALID_TEMP_DECI_C, &TEMP_DECI_C),
        power_mw: field(valid, VALID_POWER_MW, &POWER_MW),
        power_cap_mw: field(valid, VALID_POWER_CAP_MW, &POWER_CAP_MW),
        last_refresh_ticks: LAST_REFRESH.load(Ordering::Relaxed),
        refresh_failures: REFRESH_FAILURES.load(Ordering::Relaxed),
    }
}

/// Reads the cache for `owner` (the adapter context pointer as u64). Returns
/// `None` when another adapter owns the cache (or none ever refreshed), so the
/// caller keeps its static fallback. Any IRQL, allocation-free. The owner
/// re-check after the field loads makes an concurrent owner switch read as
/// `None` instead of torn values (seqlock-lite; per-field release/acquire
/// ordering on publish makes each field individually consistent).
#[inline(never)]
pub fn read_for(owner: u64) -> Option<TelemetryReading> {
    if owner == 0 || OWNER.load(Ordering::Acquire) != owner {
        return None;
    }
    let reading = read_fields();
    if OWNER.load(Ordering::Acquire) != owner {
        return None;
    }
    Some(reading)
}

/// Reads whatever adapter last refreshed (the admin perf-counter snapshot has
/// no caller adapter context; single-adapter assumption, same as
/// `admin::ACTIVE_ADAPTER_CTX`). Any IRQL, allocation-free.
#[inline(never)]
pub fn read_published() -> Option<TelemetryReading> {
    let owner = OWNER.load(Ordering::Acquire);
    if owner == 0 {
        return None;
    }
    read_for(owner)
}

/// Publishes one field: value first, then the valid bit with Release so a
/// reader that observes the bit also observes the value.
#[inline(always)]
fn publish_field(bit: u32, slot: &AtomicU32, value: u32) {
    slot.store(value, Ordering::Relaxed);
    VALID.fetch_or(bit, Ordering::Release);
}

/// Latches a query group off when the RM status is permanent-unsupported.
#[inline(always)]
fn note_status(group_bit: u32, st: NvStatus) {
    if tele::is_permanent_unsupported_rm_status(st.0) {
        LATCHED.fetch_or(group_bit, Ordering::Relaxed);
    }
}

#[inline(never)]
fn zero_bytes(buf: &mut [u8]) {
    let mut i = 0usize;
    while i < buf.len() {
        buf[i] = 0;
        i += 1;
    }
}

/// Wipes all cached state (owner switch or test reset). Called only under
/// REFRESH_BUSY (or in tests holding TEST_LOCK).
fn reset_locked() {
    VALID.store(0, Ordering::Relaxed);
    GPC_MHZ.store(0, Ordering::Relaxed);
    MEM_MHZ.store(0, Ordering::Relaxed);
    PSTATE.store(0, Ordering::Relaxed);
    TEMP_DECI_C.store(0, Ordering::Relaxed);
    POWER_MW.store(0, Ordering::Relaxed);
    POWER_CAP_MW.store(0, Ordering::Relaxed);
    REFRESH_FAILURES.store(0, Ordering::Relaxed);
    LATCHED.store(0, Ordering::Relaxed);
    PWR_MON_STATE.store(tele::PROBE_PENDING, Ordering::Relaxed);
    PWR_MON_MASK.store(0, Ordering::Relaxed);
    PWR_POL_INFO_STATE.store(tele::PROBE_PENDING, Ordering::Relaxed);
    PWR_POL_HINT.store(0, Ordering::Relaxed);
    PWR_POL_LIMIT_STATE.store(tele::PROBE_PENDING, Ordering::Relaxed);
    PWR_POL_IDX.store(0, Ordering::Relaxed);
}

fn load_discovery() -> tele::PwrDiscovery {
    tele::PwrDiscovery {
        mon_state: PWR_MON_STATE.load(Ordering::Relaxed),
        mon_mask: PWR_MON_MASK.load(Ordering::Relaxed),
        pol_info_state: PWR_POL_INFO_STATE.load(Ordering::Relaxed),
        pol_hint: PWR_POL_HINT.load(Ordering::Relaxed),
        pol_limit_state: PWR_POL_LIMIT_STATE.load(Ordering::Relaxed),
        pol_idx: PWR_POL_IDX.load(Ordering::Relaxed),
    }
}

fn store_discovery(d: &tele::PwrDiscovery) {
    PWR_MON_STATE.store(d.mon_state, Ordering::Relaxed);
    PWR_MON_MASK.store(d.mon_mask, Ordering::Relaxed);
    PWR_POL_INFO_STATE.store(d.pol_info_state, Ordering::Relaxed);
    PWR_POL_HINT.store(d.pol_hint, Ordering::Relaxed);
    PWR_POL_LIMIT_STATE.store(d.pol_limit_state, Ordering::Relaxed);
    PWR_POL_IDX.store(d.pol_idx, Ordering::Relaxed);
}

/// Stamps the attempt and counts whole-poll failures (a poll that published
/// not a single field). Rate-limits the next attempt regardless of outcome.
#[inline(never)]
fn finish_refresh(now: u64, published: bool) {
    if !published {
        REFRESH_FAILURES.fetch_add(1, Ordering::Relaxed);
    }
    LAST_REFRESH.store(now, Ordering::Release);
    ATTEMPTED.store(1, Ordering::Release);
}

/// The power sub-sequence, ported from Linux `ga10x.rs::probe_hwmon_static` +
/// `poll_hwmon`: discovery probes (`a612`/`a618`/candidate loop) run only while
/// pending, then the steady-state polls (`a613` board power, `a61f` cap).
/// Returns false on a transport-level failure (the caller aborts the whole
/// poll so already-decoded fields are still published without serializing
/// further timeouts under the RM lock).
#[inline(never)]
fn poll_power_locked(
    gsp: &mut GspRuntimeSession,
    bar0: &mut MappedBar0,
    scratch: &mut [u8],
    published: &mut bool,
) -> bool {
    let mut disc = load_discovery();

    // 1. Monitor info probe (0x2080_a612).
    if disc.mon_state == tele::PROBE_PENDING && scratch.len() >= tele::LEN_PMGR_PWR_MONITOR_GET_INFO
    {
        let buf = &mut scratch[..tele::LEN_PMGR_PWR_MONITOR_GET_INFO];
        zero_bytes(buf);
        match gsp.forward_rm_control_live(bar0, tele::CMD_PMGR_PWR_MONITOR_GET_INFO, buf) {
            Ok(NvStatus::OK) => {
                let mask = tele::parse_pwr_monitor_info(buf);
                disc.observe_mon_info(Some(0), mask);
            }
            Ok(st) => disc.observe_mon_info(Some(st.0), None),
            Err(_) => {
                store_discovery(&disc);
                return false;
            }
        }
    }

    // 2. Policy info probe (0x2080_a618).
    if disc.pol_info_state == tele::PROBE_PENDING
        && scratch.len() >= tele::LEN_PMGR_PWR_POLICY_GET_INFO
    {
        let buf = &mut scratch[..tele::LEN_PMGR_PWR_POLICY_GET_INFO];
        zero_bytes(buf);
        match gsp.forward_rm_control_live(bar0, tele::CMD_PMGR_PWR_POLICY_GET_INFO, buf) {
            Ok(NvStatus::OK) => {
                let idx = tele::parse_pwr_policy_info(buf);
                disc.observe_pol_info(Some(0), idx);
            }
            Ok(st) => disc.observe_pol_info(Some(st.0), None),
            Err(_) => {
                store_discovery(&disc);
                return false;
            }
        }
    }

    // 3. Limit-index verification (0x2080_a61f candidate loop).
    if disc.pol_info_state != tele::PROBE_PENDING
        && disc.pol_limit_state == tele::PROBE_PENDING
        && scratch.len() >= tele::LEN_PMGR_PWR_POLICY_LIMIT_GET
    {
        let ok = disc.verify_pol_limit_index(|cand| {
            let buf = &mut scratch[..tele::LEN_PMGR_PWR_POLICY_LIMIT_GET];
            zero_bytes(buf);
            if !tele::encode_pwr_policy_limit_req(buf, cand) {
                return tele::LimitProbe::Transient;
            }
            match gsp.forward_rm_control_live(bar0, tele::CMD_PMGR_PWR_POLICY_LIMIT_GET, buf) {
                Ok(NvStatus::OK) => {
                    if tele::decode_pwr_policy_limit(buf).is_some() {
                        tele::LimitProbe::Plausible
                    } else {
                        tele::LimitProbe::Implausible
                    }
                }
                Ok(st) if tele::is_permanent_unsupported_rm_status(st.0) => {
                    tele::LimitProbe::Permanent
                }
                Ok(_) => tele::LimitProbe::Transient,
                Err(_) => tele::LimitProbe::Transport,
            }
        });
        if !ok {
            store_discovery(&disc);
            return false;
        }
    }

    // 4. Steady-state board power (0x2080_a613).
    if disc.mon_state == tele::PROBE_READY
        && disc.mon_mask != 0
        && scratch.len() >= tele::LEN_PMGR_PWR_MONITOR_GET_STATUS
    {
        let buf = &mut scratch[..tele::LEN_PMGR_PWR_MONITOR_GET_STATUS];
        zero_bytes(buf);
        if tele::encode_pwr_monitor_status_req(buf, disc.mon_mask) {
            match gsp.forward_rm_control_live(bar0, tele::CMD_PMGR_PWR_MONITOR_GET_STATUS, buf) {
                Ok(NvStatus::OK) => {
                    if let Some(uw) = tele::decode_pwr_monitor_status(buf) {
                        publish_field(VALID_POWER_MW, &POWER_MW, (uw / 1000) as u32);
                        *published = true;
                    }
                }
                Ok(st) => {
                    if tele::is_permanent_unsupported_rm_status(st.0) {
                        disc.mon_state = tele::PROBE_UNSUPPORTED;
                    }
                }
                Err(_) => {
                    store_discovery(&disc);
                    return false;
                }
            }
        }
    }

    // 5. Steady-state power cap (0x2080_a61f with the verified index).
    if disc.pol_limit_state == tele::PROBE_READY
        && scratch.len() >= tele::LEN_PMGR_PWR_POLICY_LIMIT_GET
    {
        let buf = &mut scratch[..tele::LEN_PMGR_PWR_POLICY_LIMIT_GET];
        zero_bytes(buf);
        if tele::encode_pwr_policy_limit_req(buf, disc.pol_idx) {
            match gsp.forward_rm_control_live(bar0, tele::CMD_PMGR_PWR_POLICY_LIMIT_GET, buf) {
                Ok(NvStatus::OK) => {
                    if let Some(uw) = tele::decode_pwr_policy_limit(buf) {
                        publish_field(VALID_POWER_CAP_MW, &POWER_CAP_MW, (uw / 1000) as u32);
                        *published = true;
                    }
                }
                Ok(st) => {
                    if tele::is_permanent_unsupported_rm_status(st.0) {
                        disc.pol_limit_state = tele::PROBE_UNSUPPORTED;
                    }
                }
                Err(_) => {
                    store_discovery(&disc);
                    return false;
                }
            }
        }
    }

    store_discovery(&disc);
    true
}

/// Runs one full telemetry poll against the live session and publishes the
/// results into the cache statics. Caller must hold the GSP lock and the
/// REFRESH_BUSY single-flight guard, and pass a scratch buffer of at least
/// [`REFRESH_SCRATCH_BYTES_NO_PWR`] (or [`REFRESH_SCRATCH_BYTES`] when
/// `power_gate` is on). `now` is the current 100 ns tick; `owner` is the
/// adapter context pointer as u64.
#[inline(never)]
pub(crate) fn poll_locked(
    gsp: &mut GspRuntimeSession,
    bar0: &mut MappedBar0,
    scratch: &mut [u8],
    power_gate: bool,
    now: u64,
    owner: u64,
) {
    // Owner switch: a different adapter refreshes, so nothing cached belongs
    // to it — wipe values, latches and discovery state before publishing.
    if OWNER.load(Ordering::Acquire) != owner {
        reset_locked();
        OWNER.store(owner, Ordering::Release);
    }
    let latched = LATCHED.load(Ordering::Relaxed);
    let mut published = false;
    let mut aborted = false;

    // GPCCLK/MCLK (0x2080_9004).
    if !aborted && latched & LATCH_CLK == 0 && scratch.len() >= clk::LEN_CLK_GET_INFO_V2 {
        let buf = &mut scratch[..clk::LEN_CLK_GET_INFO_V2];
        zero_bytes(buf);
        if clk::encode_clk_get_info_v2_req(buf) {
            match gsp.forward_rm_control_live(bar0, clk::CMD_CLK_GET_INFO_V2, buf) {
                Ok(NvStatus::OK) => {
                    let (gpc, mem) = clk::decode_clk_get_info_v2(buf);
                    if let Some(m) = gpc {
                        publish_field(VALID_GPC_MHZ, &GPC_MHZ, m);
                        published = true;
                    }
                    if let Some(m) = mem {
                        publish_field(VALID_MEM_MHZ, &MEM_MHZ, m);
                        published = true;
                    }
                }
                Ok(st) => note_status(LATCH_CLK, st),
                Err(_) => aborted = true,
            }
        }
    }

    // P-state (0x2080_2068).
    if !aborted && latched & LATCH_PSTATE == 0 && scratch.len() >= clk::LEN_PERF_GET_CURRENT_PSTATE
    {
        let buf = &mut scratch[..clk::LEN_PERF_GET_CURRENT_PSTATE];
        zero_bytes(buf);
        match gsp.forward_rm_control_live(bar0, clk::CMD_PERF_GET_CURRENT_PSTATE, buf) {
            Ok(NvStatus::OK) => {
                if let Some(ps) = clk::decode_current_pstate(buf) {
                    publish_field(VALID_PSTATE, &PSTATE, ps);
                    published = true;
                }
            }
            Ok(st) => note_status(LATCH_PSTATE, st),
            Err(_) => aborted = true,
        }
    }

    // Temperature (0x2080_852b, GB202 TjMax pin [A: per-chip]).
    if !aborted && latched & LATCH_TEMP == 0 && scratch.len() >= tele::LEN_THERM_POLICY_GET_STATUS {
        let buf = &mut scratch[..tele::LEN_THERM_POLICY_GET_STATUS];
        zero_bytes(buf);
        if tele::encode_therm_policy_status_req(buf) {
            match gsp.forward_rm_control_live(bar0, tele::CMD_THERM_POLICY_GET_STATUS, buf) {
                Ok(NvStatus::OK) => {
                    if let Some(t) = tele::decode_therm_policy_status_deci_c(buf, TJMAX_24_8_GB202)
                    {
                        publish_field(VALID_TEMP_DECI_C, &TEMP_DECI_C, t);
                        published = true;
                    }
                }
                Ok(st) => note_status(LATCH_TEMP, st),
                Err(_) => aborted = true,
            }
        }
    }

    // Board power / cap (opt-in gate; Linux-pinned layouts, R620-unverified [A]).
    // Last group: a transport failure here aborts nothing further, so the
    // return value only matters inside poll_power_locked's own sequencing.
    if !aborted && power_gate {
        let _ = poll_power_locked(gsp, bar0, scratch, &mut published);
    }

    finish_refresh(now, published);
}

/// Best-effort live refresh from a PASSIVE_LEVEL reader. Returns immediately
/// when no poll is due, when another refresh is in flight (readers then serve
/// the stale cache), or when no live GSP session exists. Never blocks the
/// caller on the ring beyond one poll per [`TTL_TICKS`].
///
/// # Safety / IRQL
/// PASSIVE_LEVEL only: allocates NonPagedPool scratch and waits on the GSP-RM
/// ring under the GSP lock. Callers are `DxgkDdiQueryAdapterInfo` and the
/// admin device dispatch, both PASSIVE_LEVEL. `ctx` must be a live
/// `WddmAdapterContext` (the caller holds the adapter reference).
#[inline(never)]
pub unsafe fn refresh_if_due(ctx: *mut WddmAdapterContext) {
    if ctx.is_null() {
        return;
    }
    let owner = ctx as u64;
    let now = klog::perf::now_ticks();
    let due = || {
        OWNER.load(Ordering::Acquire) != owner
            || refresh_due(
                now,
                LAST_REFRESH.load(Ordering::Relaxed),
                ATTEMPTED.load(Ordering::Relaxed) != 0,
            )
    };
    if !due() {
        return;
    }
    // No live session: nothing to poll; readers keep their static fallbacks.
    if unsafe { (*ctx).gsp_session.is_null() } {
        return;
    }
    // Single-flight across adapters: a concurrent refresh serves stale.
    if REFRESH_BUSY
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    if !due() {
        REFRESH_BUSY.store(0, Ordering::Release);
        return;
    }
    let power_gate = crate::dxgk::live_power_telemetry_enabled();
    let scratch_bytes = if power_gate {
        REFRESH_SCRATCH_BYTES
    } else {
        REFRESH_SCRATCH_BYTES_NO_PWR
    };
    let raw = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, scratch_bytes, NVWIN_POOL_TAG) };
    if raw.is_null() {
        // Rate-limit retries even on allocation failure.
        LAST_REFRESH.store(now, Ordering::Release);
        ATTEMPTED.store(1, Ordering::Release);
        REFRESH_BUSY.store(0, Ordering::Release);
        return;
    }
    let ctx_mut = unsafe { &mut *ctx };
    let scratch = unsafe { core::slice::from_raw_parts_mut(raw.cast::<u8>(), scratch_bytes) };
    let _gsp_guard = GspLockGuard::acquire(&ctx_mut.gsp_lock);
    if !ctx_mut.gsp_session.is_null() {
        let gsp = unsafe { &mut *ctx_mut.gsp_session };
        poll_locked(gsp, &mut ctx_mut.bar0_map, scratch, power_gate, now, owner);
    }
    drop(_gsp_guard);
    unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
    REFRESH_BUSY.store(0, Ordering::Release);
}

#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn reset_for_tests() {
    OWNER.store(0, Ordering::Relaxed);
    LAST_REFRESH.store(0, Ordering::Relaxed);
    ATTEMPTED.store(0, Ordering::Relaxed);
    REFRESH_BUSY.store(0, Ordering::Relaxed);
    reset_locked();
}

/// Test-only publisher: publishes every `Some` field of `reading` for `owner`
/// (wiping prior state on an owner switch, like poll_locked does) and stamps
/// the refresh at `now`. Lets other modules' host tests drive the cache
/// without a GSP fixture.
#[cfg(test)]
pub(crate) fn test_publish(owner: u64, reading: &TelemetryReading, now: u64) {
    if OWNER.load(Ordering::Acquire) != owner {
        reset_locked();
        OWNER.store(owner, Ordering::Release);
    }
    let mut published = false;
    if let Some(v) = reading.gpc_mhz {
        publish_field(VALID_GPC_MHZ, &GPC_MHZ, v);
        published = true;
    }
    if let Some(v) = reading.mem_mhz {
        publish_field(VALID_MEM_MHZ, &MEM_MHZ, v);
        published = true;
    }
    if let Some(v) = reading.pstate {
        publish_field(VALID_PSTATE, &PSTATE, v);
        published = true;
    }
    if let Some(v) = reading.temp_deci_c {
        publish_field(VALID_TEMP_DECI_C, &TEMP_DECI_C, v);
        published = true;
    }
    if let Some(v) = reading.power_mw {
        publish_field(VALID_POWER_MW, &POWER_MW, v);
        published = true;
    }
    if let Some(v) = reading.power_cap_mw {
        publish_field(VALID_POWER_CAP_MW, &POWER_CAP_MW, v);
        published = true;
    }
    finish_refresh(now, published);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;

    fn lock() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            reset_for_tests();
        }
    }

    #[test]
    fn ttl_due_logic_first_attempt_boundary_and_wrap() {
        assert!(refresh_due(0, 0, false), "first attempt is never gated");
        assert!(!refresh_due(100, 0, true), "within TTL");
        assert!(!refresh_due(TTL_TICKS - 1, 0, true), "one tick before TTL");
        assert!(refresh_due(TTL_TICKS, 0, true), "exactly at TTL");
        assert!(refresh_due(TTL_TICKS + 5, 0, true), "past TTL");
        // Wrap-around: a stamp near u64::MAX must not compare young forever.
        let last = u64::MAX - 100;
        let now = last.wrapping_add(TTL_TICKS / 2);
        assert!(!refresh_due(now, last, true), "half TTL after wrap");
        let now2 = last.wrapping_add(TTL_TICKS);
        assert!(refresh_due(now2, last, true), "full TTL after wrap");
    }

    #[test]
    fn read_for_requires_owner_match() {
        let _g = lock();
        let _r = Reset;
        assert_eq!(read_for(0xAAAA), None, "never refreshed");
        assert_eq!(read_published(), None);
        publish_field(VALID_GPC_MHZ, &GPC_MHZ, 1500);
        OWNER.store(0xAAAA, Ordering::Release);
        assert_eq!(read_for(0xBBBB), None, "different adapter reads None");
        assert_eq!(read_for(0), None, "null owner reads None");
        let t = read_for(0xAAAA).expect("owner reads its cache");
        assert_eq!(t.gpc_mhz, Some(1500));
        assert_eq!(t.mem_mhz, None, "never-published field reads None");
        assert_eq!(read_published().expect("published").gpc_mhz, Some(1500));
    }

    #[test]
    fn last_good_survives_failed_polls_and_failures_count() {
        let _g = lock();
        let _r = Reset;
        OWNER.store(0xAAAA, Ordering::Release);
        publish_field(VALID_GPC_MHZ, &GPC_MHZ, 1500);
        publish_field(VALID_TEMP_DECI_C, &TEMP_DECI_C, 870);
        finish_refresh(1_000, true);
        // A later poll that publishes nothing (all exchanges failed) keeps the
        // last good values and counts one failure.
        finish_refresh(2_000, false);
        finish_refresh(3_000, false);
        let t = read_for(0xAAAA).expect("owner reads its cache");
        assert_eq!(t.gpc_mhz, Some(1500), "last good kept");
        assert_eq!(t.temp_deci_c, Some(870), "last good kept");
        assert_eq!(t.refresh_failures, 2);
        assert_eq!(t.last_refresh_ticks, 3_000);
        // A successful poll does not increment the failure count.
        publish_field(VALID_GPC_MHZ, &GPC_MHZ, 2400);
        finish_refresh(4_000, true);
        let t2 = read_for(0xAAAA).expect("owner reads its cache");
        assert_eq!(t2.gpc_mhz, Some(2400), "new value published");
        assert_eq!(t2.refresh_failures, 2);
    }

    #[test]
    fn permanent_unsupported_latches_only_that_group() {
        let _g = lock();
        let _r = Reset;
        note_status(LATCH_CLK, NvStatus(0x56));
        note_status(LATCH_PSTATE, NvStatus(0x0a)); // transient: no latch
        note_status(LATCH_TEMP, NvStatus(0x57));
        let latched = LATCHED.load(Ordering::Relaxed);
        assert_eq!(latched & LATCH_CLK, LATCH_CLK);
        assert_eq!(latched & LATCH_PSTATE, 0, "transient status must not latch");
        assert_eq!(latched & LATCH_TEMP, LATCH_TEMP);
        // Non-permanent statuses never latch.
        note_status(LATCH_PSTATE, NvStatus(0x65));
        assert_eq!(LATCHED.load(Ordering::Relaxed) & LATCH_PSTATE, 0);
    }

    #[test]
    fn owner_switch_wipes_values_latches_and_discovery() {
        let _g = lock();
        let _r = Reset;
        OWNER.store(0xAAAA, Ordering::Release);
        publish_field(VALID_GPC_MHZ, &GPC_MHZ, 1500);
        publish_field(VALID_POWER_MW, &POWER_MW, 45_250);
        LATCHED.store(LATCH_CLK, Ordering::Relaxed);
        PWR_MON_STATE.store(tele::PROBE_READY, Ordering::Relaxed);
        PWR_MON_MASK.store(0x83, Ordering::Relaxed);
        REFRESH_FAILURES.store(7, Ordering::Relaxed);
        // Simulate the owner-switch branch of poll_locked.
        let new_owner = 0xBBBB;
        if OWNER.load(Ordering::Acquire) != new_owner {
            reset_locked();
            OWNER.store(new_owner, Ordering::Release);
        }
        assert_eq!(read_for(0xAAAA), None, "old owner locked out");
        let t = read_for(0xBBBB).expect("new owner reads empty cache");
        assert_eq!(t.gpc_mhz, None, "values wiped");
        assert_eq!(t.power_mw, None, "values wiped");
        assert_eq!(t.refresh_failures, 0, "failure count wiped");
        assert_eq!(LATCHED.load(Ordering::Relaxed), 0, "latches wiped");
        assert_eq!(
            PWR_MON_STATE.load(Ordering::Relaxed),
            tele::PROBE_PENDING,
            "discovery wiped"
        );
    }
}
