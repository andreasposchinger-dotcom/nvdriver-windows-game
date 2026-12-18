//! Offline reproducer for the 2472 bugcheck (HANDOFF.md "2472 incident" /
//! "2472 postmortem", 2026-12-17): two 0x141 dumps (VidSchiSwitchFromSuspended-
//! Devices waiting for preemption; VidSchiCheckHwProgress then adapter
//! escalation) plus one 0x116 minidump (arg4 = 0xd, global TDR history limit).
//!
//! This test models the production scheduler data path of
//! `kernel-wddm/src/dxgk.rs` (adapter FIFO `d3d_q` + `d3d_q_head/tail`,
//! per-lane `SchedulerLane`, `scheduler::Tracking`) against the *public*
//! pure-Rust core in `nv-win-core` (`src/nvidia/src/scheduler*.rs`,
//! `paging.rs`, `wddm_state.rs`, `rmapi::recovery`). No hardware, no VM, no
//! driver code is executed.
//!
//! After the bug 2472 fixes (H1 queue-head consumption, H2 watchdog and
//! diagnostic visibility, H3 no artificial fence progress on reset, H4
//! paging private-size admission), these tests assert the FIXED behavior
//! with the same scenario inputs as the original reproducer (GPUVA
//! 0x400000, 84 bytes, fence 49, flags 1, node counters 1/0/0 and
//! 49/48/48); the pre-fix buggy outcomes are documented in
//! target/agent-notes/bug2472.md and fix-2472.md.
//!
//! Evidence tags: [V] these offline tests; [VFIO/D] dump findings quoted from
//! parity.md §8 (lines 2211-2223) and the HANDOFF.md 2472 entries.

use nv_win_core::paging::{self, Batches, Command, Identity};
use nv_win_core::rmapi::recovery::{self, begin_diagnostic_collection, diagnostic_header};
use nv_win_core::scheduler::reset;
use nv_win_core::scheduler::{
    self, Observation, Preemption, SubmissionRecord, Tracking, DISPATCH_SLOTS,
};
use nv_win_core::wddm_state::{gp_lane, preempt_ready, GP_LANES};

// ---- Exact 2472 WDLOG values (parity.md §8:2219) -------------------------
/// Paging submission accepted by DdiSubmitCommandVirtual: GPUVA 0x400000,
/// 84 bytes, fence 49, node 2, flags 1 (paging), nonnull private pointer
/// with private size 0, owner = the collector (h_system_context).
const GPUVA_400000: u64 = 0x400000;
const DMA_BYTES_84: u32 = 84;
const FENCE_49: u32 = 49;
const FLAGS_PAGING: u32 = 1;
const PRIVATE_SIZE_0: u32 = 0;
/// Fake nonnull handles; the collector owns the paging context.
const COLLECTOR_CTX: u32 = 0xC011EC7;
const COLLECTOR_PRIVATE: usize = 0xFFFF_8000_1000_0000;
/// DdiPreemptCommand record after the second reset log: status 0, flags 0, id 6.
const PREEMPT_ID_6: u32 = 6;
/// Render channel handle used by node 2 submissions.
const CH_HANDLE: u32 = 0xC4A11;
/// Host QPC frequency used by the watchdog math (10 MHz).
const HZ: i64 = 10_000_000;

// ---- Adapter simulation mirroring kernel-wddm/src/dxgk.rs -----------------

#[derive(Clone, Copy)]
struct Slot {
    kind: u8,
    ticket: u32,
    #[allow(dead_code)] // kept for parity with PendingD3dSub.fence_id
    fence: u32,
    node: u32,
    eng: u32,
    ch: u32,
    preempt_ticket: u64,
}

struct LaneSim {
    submitted: u32,
    completed: u32,
    queued: u32,
    preemption: Preemption,
    tracking: Tracking,
}

impl LaneSim {
    const fn new() -> Self {
        Self {
            submitted: 0,
            completed: 0,
            queued: 0,
            preemption: Preemption::new(0),
            tracking: Tracking::new(),
        }
    }
    /// dxgk.rs `SchedulerLane::drained`.
    fn drained(&self, completed: u32) -> bool {
        preempt_ready(
            self.submitted,
            completed,
            self.queued != 0 || self.tracking.outstanding() != 0,
        )
    }
}

struct AdapterSim {
    head: u32,
    tail: u32,
    q: [Option<Slot>; DISPATCH_SLOTS],
    // Merge note: heap-allocated. game/main made SCHEDULER_NODES dynamic
    // (rmapi::NODE_COUNT = 5 base + copy aliases), growing GP_LANES from 40
    // to 72 and SubmissionRecord by poll_count + the paging snapshot, so a
    // by-value [LaneSim; GP_LANES] (~764 KB) no longer fits the default 2 MB
    // test-thread stack. Vec keeps every lane access identical.
    lanes: std::vec::Vec<LaneSim>,
    /// Models `GspLockGuard::try_acquire(&ctx.gsp_lock)` failing inside
    /// `service_deferred_submissions` (dispatch attempt) and gating its
    /// retire loop, as in production.
    gsp_lock_available: bool,
    /// Models `ctx.hw_exec` being null (teardown): `Dispatch::Wait`.
    hw_present: bool,
    /// Models `hw.find_channel(item.ch)` finding no channel (D3dNoCh).
    channel_missing: bool,
    /// Models `hw.group_ready(...)` failing (ring storage not ready).
    group_not_ready: bool,
    /// R2: models `GspLockGuard::try_acquire(&ctx.gsp_lock)` failing in
    /// `dxgk_ddi_reset_from_timeout` (another owner holds the GSP lock).
    reset_gsp_held: bool,
    /// R2: models `pending_channel_dma(...)` true in the reset DDI.
    reset_dma_pending: bool,
    /// R2: models `ctx.dispatch_mutex.acquire()` failing in the reset DDI
    /// (no consumer exclusion available).
    reset_mutex_available: bool,
    /// R2: the deferred-reconcile flag (`d3d_q_reconcile_pending`): set
    /// when a reset attempt bailed at the dispatch-mutex gate, honored
    /// and cleared by the next pass holding the consumer exclusion.
    reconcile_pending: bool,
    /// R3: models the primary-path `issue_primary` credit stall — the
    /// dispatch attempt defers and the head is retained for retry.
    credit_stall: bool,
    /// R3: whether the modeled stall hits after `begin_issue` ran (the
    /// production stall-after-prefix-PUT shape: record owns a channel
    /// and an issue tick) or before it (record fully unissued).
    credit_stall_after_begin: bool,
    /// QPC sample stamped on deferred accepts (`RecordSource::record`).
    now_ticks: u64,
}

impl AdapterSim {
    fn new() -> Self {
        Self {
            head: 0,
            tail: 0,
            q: [const { None }; DISPATCH_SLOTS],
            lanes: (0..GP_LANES).map(|_| LaneSim::new()).collect(),
            gsp_lock_available: true,
            hw_present: true,
            channel_missing: false,
            group_not_ready: false,
            reset_gsp_held: false,
            reset_dma_pending: false,
            reset_mutex_available: true,
            reconcile_pending: false,
            credit_stall: false,
            credit_stall_after_begin: true,
            now_ticks: 0,
        }
    }

    /// Mirrors the accept path of `dxgk_ddi_submit_command_virtual`: check
    /// FIFO slot availability first (NO_MEMORY reserves nothing), accept
    /// the record into per-lane `Tracking` (deferred accepts stamp the
    /// enqueue tick like `RecordSource::record`), bump `lane.submitted`,
    /// then either issue directly or enqueue a deferred FIFO slot
    /// (`queued += 1`, `tail += 1`).
    fn submit_virtual(
        &mut self,
        node: u32,
        eng: u32,
        fence: u32,
        flags: u32,
        context: u32,
        private_present: bool,
        ch: u32,
        defer: bool,
    ) -> Option<u32> {
        let i = gp_lane(node, eng)?;
        if defer {
            let tail = self.tail;
            if tail.wrapping_add(1) == self.head || !scheduler::slot_available(self.head, tail) {
                return None;
            }
        }
        let seq = self.lanes[i].tracking.cursors().submitted.wrapping_add(1);
        let mut rec = SubmissionRecord::new(seq, fence, context, private_present);
        rec.flags = flags;
        if defer {
            rec.enqueue_ticks = self.now_ticks;
        }
        let ticket = self.lanes[i].tracking.accept(rec)?;
        self.lanes[i].submitted = self.lanes[i].submitted.max(fence);
        if defer {
            let tail = self.tail;
            self.q[scheduler::dispatch_slot(tail)] = Some(Slot {
                kind: scheduler::SUBMIT,
                ticket,
                fence,
                node,
                eng,
                ch,
                preempt_ticket: 0,
            });
            self.lanes[i].queued += 1;
            self.tail = tail.wrapping_add(1);
        } else {
            let lane = &mut self.lanes[i];
            lane.tracking.begin_issue(ticket, ch, 1_000);
            lane.tracking.end_issue(ticket, true);
            lane.completed = lane.completed.max(fence);
            lane.tracking.retire(|_| true);
        }
        Some(ticket)
    }

    /// Mirrors `service_deferred_submissions` after the bug 2472 H1 fix:
    /// every dispatch failure CONSUMES the head (REA pin 140e39310) — the
    /// slot is retired, its never-issued record rejected, and the head
    /// advances — instead of breaking with the head pinned on the
    /// unserviced slot. Only teardown (`Dispatch::Wait`, hw_exec gone)
    /// still leaves the queue with its consumer. The production tail loop
    /// also services ready preemptions; this model leaves that to the
    /// explicit wait helpers for determinism.
    fn service_deferred(&mut self) -> bool {
        // R2: honor a deferred FIFO reconcile left by a reset attempt
        // that could not acquire the dispatch mutex — under the consumer
        // exclusion, before servicing any slot (mirrors production).
        if self.reconcile_pending {
            self.reconcile_fifo();
        }
        let mut any_pending = false;
        loop {
            if self.head == self.tail {
                break;
            }
            any_pending = true;
            let Some(item) = self.q[scheduler::dispatch_slot(self.head)] else {
                break;
            };
            let Some(i) = gp_lane(item.node, item.eng) else {
                // Corrupt slot: consumed like any other dispatch failure.
                self.head = self.head.wrapping_add(1);
                continue;
            };
            match scheduler::dispatch(self.hw_present, true, false, item.kind) {
                scheduler::Dispatch::Wait => break, // teardown only
                scheduler::Dispatch::Preempt => {
                    self.lanes[i].preemption.activate(item.preempt_ticket);
                }
                scheduler::Dispatch::Skip => {}
                scheduler::Dispatch::Submit => {
                    // The labeled 'attempt block mirrors production: every
                    // failure (GSP lock, missing channel, group not ready)
                    // falls out with None and the record is rejected.
                    let mut defer = false;
                    let done: Option<bool> = 'attempt: {
                        if !self.gsp_lock_available {
                            break 'attempt None;
                        }
                        if self.channel_missing || item.ch == 0 {
                            break 'attempt None;
                        }
                        if self.group_not_ready {
                            break 'attempt None;
                        }
                        if self.credit_stall {
                            // R3: primary-path credit stall (merge semantic
                            // conflict #3). After `credit_stall_after_begin`
                            // the stall hits once begin_issue has run — the
                            // record owns a channel and an issue tick, the
                            // production stall-after-prefix-PUT shape; before
                            // it the issue attempt fails before begin_issue
                            // and the record stays fully unissued (watchdog
                            // relies on the enqueue tick). Either way the
                            // head is retained for retry.
                            if self.credit_stall_after_begin {
                                self.lanes[i]
                                    .tracking
                                    .begin_issue(item.ticket, item.ch, 2_000);
                            }
                            defer = true;
                            break 'attempt None;
                        }
                        self.lanes[i].tracking.begin_issue(item.ticket, item.ch, 2_000);
                        break 'attempt Some(false);
                    };
                    if defer {
                        // Credit stall: keep the queue item and the producer
                        // phase; the head is retried next pass (mirrors the
                        // production defer path — no reject, no queued--).
                        break;
                    }
                    match done {
                        Some(finished) => {
                            self.lanes[i].tracking.end_issue(item.ticket, finished);
                        }
                        None => {
                            if let Some(r) = self.lanes[i].tracking.record(item.ticket) {
                                r.check_channel(false, true);
                            }
                        }
                    }
                    self.lanes[i].queued -= 1;
                }
            }
            self.head = self.head.wrapping_add(1);
        }
        // The poller's retire loop is gated on the GSP lifetime guard in
        // production; mirror that gate so a rejected record stays
        // outstanding (and visible to the watchdog) while the lock is held.
        if self.gsp_lock_available {
            for lane in &mut self.lanes {
                if lane.submitted != lane.completed || lane.tracking.outstanding() != 0 {
                    lane.tracking.retire(|_| false);
                }
            }
        }
        any_pending
    }

    /// Mirrors the VidSchiSwitchFromSuspendedDevices wait: the scheduler
    /// waits until the lane is drained and the pending preemption can be
    /// confirmed (`service_preemption`). Bounded here; `None` means the
    /// wait would block forever (the first 141h stack).
    fn wait_for_preemption(&mut self, node: u32, eng: u32, max_iters: u32) -> Option<u32> {
        let i = gp_lane(node, eng)?;
        for _ in 0..max_iters {
            self.service_deferred();
            let lane = &self.lanes[i];
            if let Some(fence) = lane.preemption.ready(Observation::Synchronized) {
                let completed = lane.completed;
                if lane.drained(completed) {
                    return lane
                        .preemption
                        .confirm(Observation::Synchronized, fence, true, completed, None)
                        .map(|p| p.preemption);
                }
            }
        }
        None
    }

    /// The shared-FIFO reconcile walk (mirrors `reconcile_d3d_fifo`):
    /// consume every slot in [head, tail), reconcile SUBMIT records,
    /// activate consumed PREEMPT tickets, queued--, then head = tail.
    /// Clears the R2 deferred-reconcile flag.
    fn reconcile_fifo(&mut self) {
        let tail = self.tail;
        let mut head = self.head;
        while head != tail {
            if let Some(item) = self.q[scheduler::dispatch_slot(head)] {
                if let Some(i) = gp_lane(item.node, item.eng) {
                    match item.kind {
                        scheduler::SUBMIT => {
                            self.lanes[i].tracking.reconcile(item.ticket);
                            self.lanes[i].queued -= 1;
                        }
                        scheduler::PREEMPT => {
                            self.lanes[i].preemption.activate(item.preempt_ticket);
                        }
                        _ => {}
                    }
                }
            }
            head = head.wrapping_add(1);
        }
        self.head = tail;
        self.reconcile_pending = false;
    }

    /// Mirrors `dxgk_ddi_reset_from_timeout` after the bug 2472 fixes
    /// INCLUDING R2: the shared FIFO is reconciled on EVERY bail path —
    /// inline before the GSP-lock and pending-channel-DMA bail-outs, and
    /// via the deferred-reconcile flag (honored by the next worker pass
    /// holding the consumer exclusion) when the dispatch-mutex
    /// acquisition fails. On success both lane counters come from the
    /// same post-reset observation (H3 — `submitted` is not overwritten
    /// with `issued_fence`).
    fn reset_from_timeout(&mut self) -> Result<(), u32> {
        if !self.reset_mutex_available {
            // No consumer exclusion: the walk is unsafe here, so the
            // reconcile is deferred via the flag — not skipped.
            self.reconcile_pending = true;
            return Err(0xC000_0001);
        }
        if self.reset_gsp_held {
            self.reconcile_fifo();
            return Err(0xC000_0001);
        }
        if self.reset_dma_pending {
            self.reconcile_fifo();
            return Err(0xC000_0001);
        }
        self.reconcile_fifo();
        // The unresolved-DMA bail-out happens AFTER the reconciliation.
        if self.lanes.iter().any(|l| l.tracking.unresolved_dma()) {
            return Err(0xC000_0001);
        }
        for lane in &mut self.lanes {
            lane.tracking.discard();
            lane.queued = 0;
            // H3: both counters from the same post-reset observation.
            lane.submitted = lane.completed;
            lane.preemption.reset_engine();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// [V] Paging layer, bug 2472 H4 FIXED: the 84-byte submission at GPUVA
/// 0x400000 with private size 0 — the exact accepted submission from the
/// second 141h WDLOG record (parity.md §8:2219) — is now REJECTED by
/// `paging::Batches::take`. A KMD-built paging buffer always carries its
/// full private block (DxgkDdiBuildPagingBuffer requires
/// dma_buffer_private_data_size >= PRIVATE_SIZE; stock publishes 1190h
/// on the VA path at 14190a225), so the anomalous zero-size shape can no
/// longer enter the shared queue.
#[test]
fn paging_84_byte_gpuva_400000_zero_private_size_is_rejected() {
    // The driver zero-initializes the NonPagedPool adapter context (all-zero
    // Batch denotes no outstanding builds); mirror that here.
    let mut batches: Batches<4> = unsafe { core::mem::zeroed() };
    let id = Identity {
        context: COLLECTOR_CTX as usize,
        private: COLLECTOR_PRIVATE,
        base: GPUVA_400000,
    };
    let mut dma = [0u32; (paging::DMA_SIZE / 4) as usize];
    let mut private = [0u8; paging::PRIVATE_SIZE];
    // Three 28-byte CE semaphore releases fill exactly 84 bytes of the DMA
    // buffer at GPUVA 0x400000 (the 2472 submission size).
    let mut cursor = 0usize;
    for k in 0..3u64 {
        let cmd = Command::Signal {
            dst: GPUVA_400000 + 8 * k,
            value: 0x4000_0000 + k,
        };
        let n = batches
            .append(id, cursor as u32, cmd, cursor, &mut dma, &mut private)
            .expect("append must succeed");
        cursor += n;
    }
    assert_eq!(cursor as u32, DMA_BYTES_84);
    let mut out = [0u64; paging::DESCRIPTORS];
    // The 2472 submit shape: dma_buffer_size = 84, private size 0 → rejected.
    assert_eq!(
        batches.take(id, DMA_BYTES_84, PRIVATE_SIZE_0, &mut out),
        Err(paging::Error::Invalid)
    );
    // A nonzero private size that is not PRIVATE_SIZE is still refused ...
    assert_eq!(
        batches.take(id, DMA_BYTES_84, 0x40, &mut out),
        Err(paging::Error::Invalid)
    );
    // ... and the healthy shape (full private block) is accepted once.
    assert_eq!(
        batches.take(id, DMA_BYTES_84, paging::PRIVATE_SIZE as u32, &mut out),
        Ok(3)
    );
    // A second take of the same range is refused (already submitted).
    assert_eq!(
        batches.take(id, DMA_BYTES_84, paging::PRIVATE_SIZE as u32, &mut out),
        Err(paging::Error::Invalid)
    );
}

/// [V] Second 141h, node 2 at sent/completed/processed = 49/48/48: 48 render
/// fences complete, then the 84-byte paging submission (fence 49, flags 1)
/// is accepted into the shared queue while the GSP lock is unavailable (the
/// suspended-device switch). H1 FIXED: the consumer now consumes the head
/// on the dispatch failure instead of pinning it forever, and H2 FIXED: the
/// accepted-but-unissued head stays visible to the watchdog through its
/// enqueue tick.
#[test]
fn node2_49_48_48_accepted_head_is_consumed_and_visible() {
    let mut sim = AdapterSim::new();
    sim.now_ticks = 7_000;
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    let i = gp_lane(node, eng).unwrap();
    assert_eq!(sim.lanes[i].tracking.cursors().processed, 48);
    assert_eq!((sim.lanes[i].submitted, sim.lanes[i].completed), (48, 48));

    // The 2472 paging submission: accepted, deferred (GSP lock unavailable).
    sim.gsp_lock_available = false;
    let ticket = sim
        .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .expect("accepted into the shared queue");
    // Dump counters: sent/completed/processed = 49/48/48.
    assert_eq!(
        (
            sim.lanes[i].submitted,
            sim.lanes[i].completed,
            sim.lanes[i].tracking.cursors().processed
        ),
        (49, 48, 48)
    );

    // H1 FIXED: the consumer no longer pins the head on the GSP-lock
    // failure — the slot is consumed, the record rejected, queued drops.
    assert!(sim.service_deferred());
    assert_eq!((sim.head, sim.tail), (1, 1), "head advanced past the unserviced slot");
    assert_eq!(sim.lanes[i].queued, 0);
    let rec = sim.lanes[i].tracking.record(ticket).unwrap();
    assert_eq!(rec.flags & scheduler::REJECTED, scheduler::REJECTED);
    assert_eq!(
        (rec.fence, rec.flags & FLAGS_PAGING, rec.issued, rec.channel),
        (49, 1, false, 0)
    );
    // The retire loop is gated on the GSP guard like production, so the
    // rejected record is still outstanding ...
    assert_eq!(sim.lanes[i].tracking.outstanding(), 1);
    // ... and H2 FIXED: the progress snapshot sees the accepted-but-unissued
    // head through its enqueue tick, so the watchdog can fire for it.
    let p = sim.lanes[i].tracking.progress();
    assert_eq!((p.submitted, p.processed), (49, 48));
    assert_eq!(
        p.issue_ticks,
        Some(7_000),
        "unissued head visible via its enqueue tick"
    );
    let limit_ms = i64::from(p.limit_ms);
    assert!(!p.timed_out(7_000 + (limit_ms - 1) * HZ / 1000, HZ));
    assert!(p.timed_out(7_000 + limit_ms * HZ / 1000, HZ));
}

/// [V] First 141h, node 0 at sent/completed/processed = 1/0/0: a single
/// accepted submission that never completes, and the preemption wait
/// (VidSchiSwitchFromSuspendedDevices equivalent). H1 FIXED: the unserviced
/// head is consumed instead of pinning the lane; the fence gap (submitted
/// 1 != completed 0) still blocks the preemption until the OS escalation,
/// but H2 FIXED makes the stuck head visible to the in-driver watchdog and
/// H3 FIXED lets the post-reset wait confirm the pending request instead of
/// blocking forever.
#[test]
fn node0_1_0_0_preemption_wait_recovers_after_reset() {
    let mut sim = AdapterSim::new();
    let (node, eng) = (0, 0);
    sim.now_ticks = 5_000;
    sim.gsp_lock_available = false;
    sim.submit_virtual(node, eng, 1, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    let i = gp_lane(node, eng).unwrap();
    // Dump 1 counters: sent/completed/processed = 1/0/0.
    assert_eq!(
        (
            sim.lanes[i].submitted,
            sim.lanes[i].completed,
            sim.lanes[i].tracking.cursors().processed
        ),
        (1, 0, 0)
    );
    // DdiPreemptCommand: status 0, flags 0, preemption ID 6.
    sim.lanes[i].preemption.request(PREEMPT_ID_6);
    // H1 FIXED: the unserviced head is consumed (record rejected) instead of
    // pinning the lane ...
    assert!(sim.service_deferred());
    assert_eq!((sim.head, sim.tail), (1, 1));
    assert_eq!(sim.lanes[i].queued, 0);
    // ... but the fence gap (submitted 1 != completed 0) is by design until
    // a reset, so the preemption still cannot confirm yet ...
    assert_eq!(sim.wait_for_preemption(node, eng, 100), None);
    assert!(!sim.lanes[i].drained(sim.lanes[i].completed));
    // ... and H2 FIXED: the in-driver watchdog now sees the stuck head.
    let p = sim.lanes[i].tracking.progress();
    assert_eq!(p.issue_ticks, Some(5_000));
    assert!(p.timed_out(5_000 + 2_000 * HZ / 1000, HZ));
    // Reset (the OS escalation): the counters reconcile from the same
    // observation (H3) and the pending preemption — kept visible by H3 —
    // now confirms instead of blocking forever.
    assert_eq!(sim.reset_from_timeout(), Ok(()));
    assert_eq!((sim.lanes[i].submitted, sim.lanes[i].completed), (0, 0));
    assert!(sim.lanes[i].drained(sim.lanes[i].completed));
    assert_eq!(sim.wait_for_preemption(node, eng, 100), Some(PREEMPT_ID_6));
    assert_eq!(sim.lanes[i].preemption.acknowledged(), PREEMPT_ID_6);
}

/// [V] Watchdog (VidSchiCheckHwProgress, second 141h). H2 FIXED:
/// `Progress::timed_out` now fires for an accepted-but-never-issued head
/// (visible through its enqueue tick) as well as for an issued-but-
/// unfinished record (fence 49 on node 2); previously only the latter
/// could time out and the former was invisible to the in-driver detector.
#[test]
fn watchdog_sees_unissued_head_and_issued_head() {
    // Unissued accepted head: visible via the enqueue tick stamped on
    // deferred accepts (RecordSource::record).
    let mut t = Tracking::new();
    let mut r = SubmissionRecord::new(1, 1, CH_HANDLE, true);
    r.enqueue_ticks = 1_000;
    let _ticket = t.accept(r).unwrap();
    let p = t.progress();
    assert_eq!((p.submitted, p.processed), (1, 0));
    assert_eq!(
        p.issue_ticks,
        Some(1_000),
        "H2: accepted-but-unissued head is visible"
    );
    let limit_ms = i64::from(p.limit_ms);
    assert!(!p.timed_out(1_000 + (limit_ms - 1) * HZ / 1000, HZ));
    assert!(
        p.timed_out(1_000 + limit_ms * HZ / 1000, HZ),
        "H2: watchdog fires for the unissued head"
    );

    // Issued but unfinished (fence 49): still times out after limit_ms.
    let mut t2 = Tracking::new();
    for f in 1..=48u32 {
        let mut r = SubmissionRecord::new(f, f, CH_HANDLE, true);
        r.issued = true;
        r.finished = true;
        let tk = t2.accept(r).unwrap();
        t2.begin_issue(tk, CH_HANDLE, 1_000);
    }
    t2.retire(|_| true);
    let mut r49 = SubmissionRecord::new(49, FENCE_49, COLLECTOR_CTX, true);
    r49.flags = FLAGS_PAGING;
    let tk49 = t2.accept(r49).unwrap();
    t2.begin_issue(tk49, CH_HANDLE, 2_000);
    t2.end_issue(tk49, false); // issued, not finished
    assert!(t2.unresolved_dma());
    let p2 = t2.progress();
    assert_eq!((p2.submitted, p2.processed), (49, 48));
    assert_eq!(p2.issue_ticks, Some(2_000));
    let limit_ms = i64::from(p2.limit_ms);
    assert!(!p2.timed_out(2_000 + (limit_ms - 1) * HZ / 1000, HZ));
    assert!(
        p2.timed_out(2_000 + limit_ms * HZ / 1000, HZ),
        "VidSchiCheckHwProgress fires on the issued fence 49"
    );
    // Engine status bit reports "responsive" until timeout.
    assert_eq!(p2.status(0, 2_000, HZ) & 1, 1);
    assert_eq!(p2.status(0, 2_000 + limit_ms * HZ / 1000, HZ) & 1, 0);
}

/// [V] H2 regression: a rejected head retires without advancing the
/// processed cursor (a fence gap by design), so the old sequence-indexed
/// progress lookup would keep reading the stale slot. The front-based
/// snapshot must follow the live head behind it.
#[test]
fn progress_snapshots_the_live_front_not_a_retired_slot() {
    let mut t = Tracking::new();
    let mut r1 = SubmissionRecord::new(1, 48, CH_HANDLE, true);
    r1.enqueue_ticks = 100;
    let tk1 = t.accept(r1).unwrap();
    t.record(tk1).unwrap().check_channel(false, true);
    t.retire(|_| false);
    assert_eq!(t.cursors().processed, 0, "rejected head leaves a fence gap");
    // The live head behind the retired slot is what the watchdog must see.
    let mut r2 = SubmissionRecord::new(2, 49, CH_HANDLE, true);
    r2.enqueue_ticks = 200;
    let tk2 = t.accept(r2).unwrap();
    assert!(t.begin_issue(tk2, CH_HANDLE, 300));
    t.end_issue(tk2, false);
    let p = t.progress();
    assert_eq!((p.submitted, p.processed), (2, 0));
    assert_eq!(
        p.issue_ticks,
        Some(300),
        "live front record, not the retired sequence slot"
    );
}

/// [V] Reset escalation path (the 0x116): when the accepted paging fence 49
/// was issued but never finished, `unresolved_dma()` is true and the reset
/// still reports UNSUCCESSFUL — but H1 FIXED: the shared FIFO is reconciled
/// BEFORE that bail-out, so the head no longer stays stale and the slots
/// behind the stuck work are disposed (their never-issued records
/// reconciled) even though the reset fails.
#[test]
fn reset_reconciles_fifo_before_unresolved_dma_bail() {
    let mut sim = AdapterSim::new();
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    // 84-byte paging submission accepted and deferred, then issued to a
    // channel that never reports completion (fence 49 outstanding).
    sim.gsp_lock_available = false;
    sim.submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .unwrap();
    sim.gsp_lock_available = true;
    sim.service_deferred(); // issues fence 49 with finished=false
    assert_eq!(sim.head, sim.tail);
    let i = gp_lane(node, eng).unwrap();
    assert!(sim.lanes[i].tracking.unresolved_dma());
    assert_eq!(sim.lanes[i].tracking.cursors().processed, 48);

    // Later node traffic queued behind the stuck work, then the reset.
    sim.gsp_lock_available = false;
    let tk50 = sim
        .submit_virtual(node, eng, 50, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    assert_eq!((sim.head, sim.tail), (1, 2));
    // H1 FIXED: the reset reconciles the FIFO BEFORE the unresolved-DMA
    // bail-out — the stale head and the undisposed slot are gone even
    // though the reset still reports UNSUCCESSFUL for the live DMA.
    assert_eq!(sim.reset_from_timeout(), Err(0xC000_0001));
    assert_eq!(sim.head, sim.tail, "FIFO reconciled before the bail-out");
    assert_eq!(sim.lanes[i].queued, 0);
    let r50 = sim.lanes[i].tracking.record(tk50).unwrap();
    assert_eq!(r50.flags & scheduler::REJECTED, scheduler::REJECTED);
    assert!(r50.withdrawn, "never-issued record reconciled away");
    // The issued-but-unfinished fence 49 record is left for the DMA path.
    assert!(sim.lanes[i].tracking.unresolved_dma());
}

/// [V] R2 regression at the 2472 scenario level (fix-2472.md deviation 2
/// closed): the FIFO reconcile now runs on EVERY ResetFromTimeout bail
/// path — GSP lock held, channel DMA pending, and (via the deferred
/// flag honored by the next worker pass) dispatch-mutex unavailable —
/// so the accepted-but-unserviced fence-49 head cannot survive any
/// reset attempt. Same scenario constants as the dump (node 2, 48
/// completed fences, 84-byte paging submission fence 49 flags 1).
#[test]
fn reset_reconciles_fifo_on_every_bail_path() {
    for shape in 0..3u8 {
        let mut sim = AdapterSim::new();
        sim.now_ticks = 7_000;
        let (node, eng) = (2, 0);
        for f in 1..=48u32 {
            sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
                .unwrap();
        }
        // The 2472 paging submission accepted while the consumer cannot
        // service it (GSP lock unavailable at accept time).
        sim.gsp_lock_available = false;
        let ticket = sim
            .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
            .expect("accepted into the shared queue");
        let i = gp_lane(node, eng).unwrap();
        assert_eq!((sim.head, sim.tail), (0, 1), "shape {shape}");
        assert_eq!(sim.lanes[i].queued, 1, "shape {shape}");
        match shape {
            0 => sim.reset_gsp_held = true,          // GSP lock held
            1 => sim.reset_dma_pending = true,       // channel DMA pending
            _ => sim.reset_mutex_available = false,  // dispatch mutex unavailable
        }
        assert_eq!(
            sim.reset_from_timeout(),
            Err(0xC000_0001),
            "shape {shape}: reset still bails"
        );
        if shape == 2 {
            // Mutex unavailable: the reconcile is DEFERRED, not skipped.
            assert_eq!((sim.head, sim.tail), (0, 1), "shape {shape}: head unmoved");
            assert_eq!(sim.lanes[i].queued, 1, "shape {shape}: queued retained");
            assert!(sim.reconcile_pending, "shape {shape}: flag set");
            // The next worker pass (holding the consumer exclusion) runs
            // the deferred reconcile before servicing any slot. (The pass
            // reports no pending work afterwards: the queue is drained.)
            sim.service_deferred();
            assert!(!sim.reconcile_pending, "shape {shape}: flag cleared");
        }
        assert_eq!(
            (sim.head, sim.tail),
            (1, 1),
            "shape {shape}: FIFO reconciled before/after the bail-out"
        );
        assert_eq!(sim.lanes[i].queued, 0, "shape {shape}: queued dropped");
        let rec = sim.lanes[i].tracking.record(ticket).unwrap();
        assert_eq!(
            rec.flags & scheduler::REJECTED,
            scheduler::REJECTED,
            "shape {shape}: never-issued record rejected"
        );
        assert!(
            rec.withdrawn,
            "shape {shape}: never-issued record reconciled away"
        );
        assert!(!rec.issued, "shape {shape}: record never reached a channel");
    }
}

/// [V] R3 (merge semantic conflict #3), stall-after-begin shape: a
/// PERMANENT primary-path credit stall retains the queue head for retry
/// — prove the retention is bounded. The stall hits after begin_issue
/// ran (the production stall-after-prefix-PUT shape: the record owns a
/// channel and an issue tick but never finishes), so the H2 watchdog
/// sees the front record through its issue tick and `Progress::timed_out`
/// fires within the record's limit_ms — a bounded number of ticks, not
/// never. The subsequent reset reconciles the FIFO (R2: on every bail
/// path) even though it still bails UNSUCCESSFUL for the live DMA; the
/// channel-owning record stays outstanding for the DMA/recovery path and
/// is never reported as complete. No in-driver unbounded path exists, so
/// no stall timeout was introduced.
#[test]
fn permanent_credit_stall_after_begin_is_bounded_by_watchdog_and_reset() {
    let mut sim = AdapterSim::new();
    sim.now_ticks = 7_000;
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    let ticket = sim
        .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .expect("accepted into the shared queue");
    let i = gp_lane(node, eng).unwrap();
    // Permanent stall: every worker pass defers at the head.
    sim.credit_stall = true;
    sim.credit_stall_after_begin = true;
    for _ in 0..64 {
        sim.service_deferred();
        assert_eq!((sim.head, sim.tail), (0, 1), "head retained while stalled");
        assert_eq!(sim.lanes[i].queued, 1, "queued retained while stalled");
    }
    // The stalled record: begin_issue ran (channel + issue tick), never
    // issued/finished — unresolved DMA for the recovery provider.
    let rec = sim.lanes[i].tracking.record(ticket).unwrap();
    assert_eq!(
        (rec.issued, rec.finished, rec.channel),
        (false, false, CH_HANDLE),
        "stall-after-prefix-PUT shape"
    );
    assert!(sim.lanes[i].tracking.unresolved_dma());
    // H2 watchdog: the front record is visible via its issue tick and
    // times out within the record's limit — bounded, not never.
    let p = sim.lanes[i].tracking.progress();
    assert_eq!((p.submitted, p.processed), (49, 48));
    let issue = i64::try_from(p.issue_ticks.expect("stalled head visible to the watchdog")).unwrap();
    assert_eq!(issue, 2_000, "issue tick stamped by begin_issue");
    let limit_ms = i64::from(p.limit_ms);
    assert!(!p.timed_out(issue + (limit_ms - 1) * HZ / 1000, HZ));
    assert!(
        p.timed_out(issue + limit_ms * HZ / 1000, HZ),
        "watchdog fires within limit_ms of the issue tick"
    );
    // The subsequent reset reconciles the FIFO (R2) even though it still
    // bails UNSUCCESSFUL for the live, never-completing DMA.
    assert_eq!(sim.reset_from_timeout(), Err(0xC000_0001));
    assert_eq!((sim.head, sim.tail), (1, 1), "FIFO reconciled by the reset");
    assert_eq!(sim.lanes[i].queued, 0);
    let rec = sim.lanes[i].tracking.record(ticket).unwrap();
    assert_eq!(rec.flags & scheduler::REJECTED, scheduler::REJECTED);
    assert!(rec.withdrawn, "stalled record reconciled away from the FIFO");
    // The channel-owning record stays outstanding for the DMA/recovery
    // path — an aborted fence is never reported as GPU completion.
    assert!(sim.lanes[i].tracking.unresolved_dma());
}

/// [V] R3, stall-before-begin shape: the issue attempt fails before
/// begin_issue (e.g. a wedged primary channel that never becomes ready),
/// so the record stays fully unissued and the H2 watchdog relies on the
/// ENQUEUE tick. Bounded the same way: timed_out fires within limit_ms
/// of the enqueue tick, and the reset reconciles the FIFO — here it even
/// succeeds (no channel owns DMA), discards the record and reconciles
/// the lane counters (H3), so the lane drains and a pending preemption
/// confirms instead of blocking forever.
#[test]
fn permanent_credit_stall_before_begin_is_bounded_by_enqueue_tick_watchdog() {
    let mut sim = AdapterSim::new();
    sim.now_ticks = 7_000;
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    let ticket = sim
        .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .expect("accepted into the shared queue");
    let i = gp_lane(node, eng).unwrap();
    sim.credit_stall = true;
    sim.credit_stall_after_begin = false;
    for _ in 0..64 {
        sim.service_deferred();
        assert_eq!((sim.head, sim.tail), (0, 1), "head retained while stalled");
    }
    // Fully unissued: no channel, no issue tick — only the enqueue tick.
    let rec = sim.lanes[i].tracking.record(ticket).unwrap();
    assert_eq!(
        (rec.issued, rec.channel, rec.issue_ticks),
        (false, 0, 0),
        "stall before begin_issue"
    );
    assert!(!sim.lanes[i].tracking.unresolved_dma());
    // H2 watchdog via the enqueue tick (7_000 stamped at accept).
    let p = sim.lanes[i].tracking.progress();
    assert_eq!(
        p.issue_ticks,
        Some(7_000),
        "unissued stalled head visible via its enqueue tick"
    );
    let limit_ms = i64::from(p.limit_ms);
    assert!(!p.timed_out(7_000 + (limit_ms - 1) * HZ / 1000, HZ));
    assert!(
        p.timed_out(7_000 + limit_ms * HZ / 1000, HZ),
        "watchdog fires within limit_ms of the enqueue tick"
    );
    // The reset reconciles the FIFO and — no channel owns DMA — succeeds:
    // the record is discarded and both counters come from the same
    // post-reset observation (H3), so the lane drains.
    assert_eq!(sim.reset_from_timeout(), Ok(()));
    assert_eq!((sim.head, sim.tail), (1, 1));
    assert_eq!(sim.lanes[i].queued, 0);
    assert_eq!(
        (sim.lanes[i].submitted, sim.lanes[i].completed),
        (48, 48),
        "no artificial progress from the reset"
    );
    assert!(sim.lanes[i].drained(sim.lanes[i].completed));
    // A pending preemption now confirms instead of blocking forever.
    sim.lanes[i].preemption.request(PREEMPT_ID_6);
    assert_eq!(sim.wait_for_preemption(node, eng, 100), Some(PREEMPT_ID_6));
}

/// [V] Even when the reset succeeds (no unresolved DMA), H3 FIXED: both
/// lane counters now come from the same post-reset observation —
/// `lane.submitted` is no longer overwritten with `issued_fence` (49)
/// while `completed` keeps its old value (48) — so the lane is drained and
/// the NEXT preemption wait confirms instead of blocking forever (HANDOFF
/// 2472 postmortem: "A missing channel or stale head can persist across
/// resets and block later nodes").
#[test]
fn successful_reset_reconciles_lane_counters() {
    let mut sim = AdapterSim::new();
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    // Accepted paging fence 49, issued on the channel-less path
    // (`!need_channel` -> issue_record(..., 0)): issued_fence becomes 49,
    // but unresolved_dma() stays false because channel == 0, so the reset
    // proceeds.
    sim.gsp_lock_available = false;
    let tk49 = sim
        .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .unwrap();
    let i = gp_lane(node, eng).unwrap();
    sim.lanes[i].tracking.begin_issue(tk49, 0, 1_500);
    sim.lanes[i].tracking.end_issue(tk49, false);
    assert_eq!(sim.lanes[i].tracking.cursors().issued_fence, 49);
    assert!(!sim.lanes[i].tracking.unresolved_dma());
    // H1+H3 FIXED: the reset consumes the FIFO slot first, then reconciles
    // both counters from the same post-reset observation.
    assert_eq!(sim.reset_from_timeout(), Ok(()));
    assert_eq!(sim.head, sim.tail);
    assert_eq!(
        (sim.lanes[i].submitted, sim.lanes[i].completed),
        (48, 48),
        "no artificial progress to issued_fence 49"
    );
    assert!(preempt_ready(
        sim.lanes[i].submitted,
        sim.lanes[i].completed,
        false
    ));
    // The tracking cursor records the software abort, not a GPU completion.
    assert_eq!(sim.lanes[i].tracking.cursors().processed, 49);
    // The next preemption confirms instead of blocking forever.
    sim.lanes[i].preemption.request(7);
    assert_eq!(sim.wait_for_preemption(node, eng, 100), Some(7));
}

/// [V] Bug 2472 H3 FIXED: `Preemption::reset_engine`
/// (src/nvidia/src/scheduler.rs, used by dxgk.rs reset paths) no longer
/// copies the pending request ID into `acknowledged`. The request stays
/// visible (only the DEFERRED bit is cleared — the reset reconciled the
/// FIFO slot that would have activated it) and the acknowledged baseline
/// is untouched, so an aborted preemption is never recorded as GPU
/// progress ("under no circumstances treat an aborted fence as GPU
/// completion", parity.md §8:2219) and a later genuine request confirms
/// against the real baseline.
///
/// R4 accepted open item (Option B — this test is the designated pin):
/// stock DOES acknowledge the preemption *request* on a successful
/// reset (parity.md:2217, :2379) and that acknowledge is separate from
/// DMA completion (:2221, :2375), so :2219 does not by itself justify
/// the deviation. The decisive unknown — whether stock's reset-time
/// acknowledge emits the type-2 DxgkCbNotifyInterrupt — is unpinned,
/// and a silent acknowledge risks recreating the dump1
/// VidSchiSwitchFromSuspendedDevices hang. The no-ack behavior stays
/// until a stock TDR capture (captures/golden/) exists; re-base this
/// test only then.
#[test]
fn reset_engine_keeps_request_visible_without_artificial_acknowledgement() {
    let p = Preemption::new(0);
    p.request(PREEMPT_ID_6);
    assert_eq!(p.acknowledged(), 0);
    p.reset_engine();
    assert_eq!(
        p.pending(),
        Some(PREEMPT_ID_6),
        "the request stays visible across the reset"
    );
    assert_eq!(
        p.acknowledged(),
        0,
        "no artificial acknowledged progress from the reset"
    );
    // A later genuine request confirms against the real baseline.
    p.request(7);
    assert_eq!(
        p.confirm(Observation::Synchronized, 7, true, 48, None),
        Some(scheduler::Preempted {
            preemption: 7,
            completed: 48
        })
    );
    assert_eq!(p.acknowledged(), 7);
}

/// [V] H3 regression for the deferred-request shape: a request deferred on
/// the adapter FIFO is invisible until its slot is consumed; the reset
/// reconciles that slot away, so `reset_engine` makes the request
/// observable WITHOUT acknowledging it, and the stale queue ticket can no
/// longer activate it.
#[test]
fn reset_makes_deferred_request_observable_without_acknowledging() {
    let p = Preemption::new(0);
    let ticket = p.defer(PREEMPT_ID_6);
    assert_eq!(
        p.ready(Observation::Synchronized),
        None,
        "deferred request is not yet observable"
    );
    p.reset_engine();
    assert!(
        !p.activate(ticket),
        "stale queue ticket cannot activate after the reset"
    );
    assert_eq!(
        p.ready(Observation::Synchronized),
        Some(PREEMPT_ID_6),
        "request observable once its queue slot was reconciled away"
    );
    assert_eq!(p.acknowledged(), 0, "reset records no artificial progress");
    assert_eq!(
        p.confirm(Observation::Synchronized, PREEMPT_ID_6, true, 0, None),
        Some(scheduler::Preempted {
            preemption: PREEMPT_ID_6,
            completed: 0
        })
    );
}

/// [V] H1 regression: every dispatch-failure shape consumes the head and
/// rejects the never-issued record (GSP lock unavailable, missing channel,
/// group not ready); only teardown (Dispatch::Wait) may still leave the
/// queue with its consumer. The healthy path still issues normally.
#[test]
fn every_dispatch_failure_consumes_the_head() {
    for (lock, chan_missing, group_bad) in
        [(false, false, false), (true, true, false), (true, false, true)]
    {
        let mut sim = AdapterSim::new();
        sim.gsp_lock_available = lock;
        sim.channel_missing = chan_missing;
        sim.group_not_ready = group_bad;
        let ticket = sim
            .submit_virtual(0, 0, 1, 0, CH_HANDLE, true, CH_HANDLE, true)
            .unwrap();
        assert!(sim.service_deferred());
        assert_eq!(
            (sim.head, sim.tail),
            (1, 1),
            "head consumed (lock={lock} chan_missing={chan_missing} group_bad={group_bad})"
        );
        let i = gp_lane(0, 0).unwrap();
        assert_eq!(sim.lanes[i].queued, 0);
        match sim.lanes[i].tracking.record(ticket) {
            Some(r) => assert_eq!(
                r.flags & scheduler::REJECTED,
                scheduler::REJECTED,
                "record rejected (lock={lock} chan_missing={chan_missing} group_bad={group_bad})"
            ),
            // Already retired by the GSP-gated retire loop (lock available).
            None => assert!(lock),
        }
    }
    // Teardown (hw_exec gone) is the only path that still waits.
    let mut sim = AdapterSim::new();
    sim.hw_present = false;
    let ticket = sim
        .submit_virtual(0, 0, 1, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    assert!(sim.service_deferred());
    assert_eq!(
        (sim.head, sim.tail),
        (0, 1),
        "teardown leaves the queue with its consumer"
    );
    let i = gp_lane(0, 0).unwrap();
    assert_eq!(sim.lanes[i].queued, 1);
    assert_eq!(
        sim.lanes[i].tracking.record(ticket).unwrap().flags & scheduler::REJECTED,
        0,
        "teardown does not reject the record"
    );
    // Healthy control: the submission is issued, not rejected.
    let mut sim = AdapterSim::new();
    let ticket = sim
        .submit_virtual(0, 0, 1, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    assert!(sim.service_deferred());
    assert_eq!((sim.head, sim.tail), (1, 1));
    let i = gp_lane(0, 0).unwrap();
    let r = sim.lanes[i].tracking.record(ticket).unwrap();
    assert!(r.issued);
    assert_eq!(r.flags & scheduler::REJECTED, 0);
}

/// [V] Diagnostics, bug 2472 H2 FIXED: the TDR driver-specific section now
/// carries real per-node progress records after the 28-byte NVCD header —
/// sent/completed/processed plus the head state and its issue (or enqueue)
/// tick — with the header length and checksum finalized. Previously the
/// port wrote only the header with zero length/checksum and returned
/// UNSUCCESSFUL (parity.md §8:2213: "only 20 nonzero-prefix bytes ... no
/// progress records"), so the postmortem could not tell which request
/// reached the card. The record layout is the clean-room port format; the
/// stock body is still under REA. R5: the block now also carries the
/// staged-envelope terminator and is finalized through
/// recovery::finalize_diagnostic (length + additive checksum published
/// only on full success).
#[test]
fn collect_dbg_info_emits_progress_records() {
    begin_diagnostic_collection(1234);
    // The adapter really has unreported progress (49/48/48 shape) ...
    let mut t = Tracking::new();
    for f in 1..=48u32 {
        let mut r = SubmissionRecord::new(f, f, CH_HANDLE, true);
        r.issued = true;
        r.finished = true;
        let tk = t.accept(r).unwrap();
        t.begin_issue(tk, CH_HANDLE, 1_000);
    }
    t.retire(|_| true);
    let mut r = SubmissionRecord::new(49, FENCE_49, COLLECTOR_CTX, true);
    r.flags = FLAGS_PAGING;
    r.enqueue_ticks = 42;
    let tk = t.accept(r).unwrap();
    t.begin_issue(tk, CH_HANDLE, 42);
    t.end_issue(tk, false);
    let p = t.progress();
    assert_eq!((p.submitted, p.processed), (49, 48));
    // ... and the port now serializes it into the TDR section.
    let mut block = [0u8; 28 + recovery::PROGRESS_RECORD_SIZE + recovery::TERMINATOR_SIZE];
    let header = diagnostic_header(block.len()).expect("capacity >= 0x20");
    block[..28].copy_from_slice(&header);
    let front = t.front().unwrap();
    let rec = recovery::NodeProgress {
        node: 2,
        engine: 0,
        submitted: 49,
        completed: 48,
        processed: p.processed,
        head_state: recovery::HEAD_PRESENT | recovery::HEAD_ISSUED | recovery::HEAD_CHANNEL,
        head_ticks: front.issue_ticks,
    };
    assert!(recovery::write_progress_record(&mut block[28..], &rec));
    // A truncated record is refused rather than partially written.
    let mut short = [0u8; recovery::PROGRESS_RECORD_SIZE - 1];
    assert!(!recovery::write_progress_record(&mut short, &rec));
    assert_eq!(short, [0u8; recovery::PROGRESS_RECORD_SIZE - 1]);
    // R5 staged envelope: the terminator follows the body records ...
    let body_end = 28 + recovery::PROGRESS_RECORD_SIZE;
    block[body_end..].copy_from_slice(&recovery::DIAGNOSTIC_TERMINATOR);
    // ... and finalization publishes the total length and the additive
    // body checksum ONLY on full success (both were zero in the 2472
    // dumps; a stage failure would leave them zero and return
    // UNSUCCESSFUL instead — see contracts.rs
    // diagnostics_stage_failure_returns_unsuccessful_with_partial_writes).
    let total = block.len();
    let checksum = recovery::finalize_diagnostic(&mut block, total);
    assert_eq!(&block[..4], b"NVCD");
    assert_ne!(&block[20..28], &[0u8; 8], "length/checksum finalized");
    assert_eq!(
        u32::from_le_bytes(block[recovery::LENGTH_OFFSET..recovery::LENGTH_OFFSET + 4]
            .try_into()
            .unwrap()),
        total as u32
    );
    assert_eq!(checksum, recovery::diagnostic_checksum(&block[28..total]));
    assert_ne!(checksum, 0);
    assert_eq!(&block[body_end..total], &recovery::DIAGNOSTIC_TERMINATOR);
    // The record round-trips: node, sent/completed/processed, head state.
    let body = &block[28..body_end];
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 2, "node");
    assert_eq!(u32::from_le_bytes(body[8..12].try_into().unwrap()), 49, "sent");
    assert_eq!(
        u32::from_le_bytes(body[12..16].try_into().unwrap()),
        48,
        "completed"
    );
    assert_eq!(
        u32::from_le_bytes(body[16..20].try_into().unwrap()),
        48,
        "processed"
    );
    assert_ne!(
        u32::from_le_bytes(body[20..24].try_into().unwrap()) & recovery::HEAD_PRESENT,
        0,
        "head state present"
    );
    assert_eq!(
        u64::from_le_bytes(body[24..32].try_into().unwrap()),
        42,
        "head issue tick"
    );
}

/// [V] Full 2472 sequence in one pass with the fixes landed: shared queue +
/// per-node tracking + deferred preemption + 84-byte paging acceptance +
/// watchdog + reset + diagnostics, asserting the exact dump counters at
/// each step and the fixed outcome of every previously-buggy step.
#[test]
fn full_2472_sequence_fixed() {
    let mut sim = AdapterSim::new();
    sim.now_ticks = 1_000;

    // --- First 141h shape: node 0, one submission, 1/0/0, preemption wait.
    sim.gsp_lock_available = false; // suspended-device switch: GSP owner busy
    sim.submit_virtual(0, 0, 1, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    let n0 = gp_lane(0, 0).unwrap();
    assert_eq!(
        (
            sim.lanes[n0].submitted,
            sim.lanes[n0].completed,
            sim.lanes[n0].tracking.cursors().processed
        ),
        (1, 0, 0)
    );
    sim.lanes[n0].preemption.request(PREEMPT_ID_6);
    // H1: the head is consumed; the wait is still bounded by the fence gap ...
    assert!(sim.service_deferred());
    assert_eq!((sim.head, sim.tail), (1, 1));
    assert_eq!(sim.wait_for_preemption(0, 0, 100), None);
    // H2: ... and the watchdog sees the accepted-but-unissued head.
    let p0 = sim.lanes[n0].tracking.progress();
    assert_eq!(p0.issue_ticks, Some(1_000));
    assert!(p0.timed_out(1_000 + 2_000 * HZ / 1000, HZ));

    // --- Second 141h shape: node 2, 48 completed, then fence 49 paging.
    for f in 1..=48u32 {
        sim.submit_virtual(2, 0, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    sim.submit_virtual(2, 0, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .unwrap();
    let n2 = gp_lane(2, 0).unwrap();
    assert_eq!(
        (
            sim.lanes[n2].submitted,
            sim.lanes[n2].completed,
            sim.lanes[n2].tracking.cursors().processed
        ),
        (49, 48, 48),
        "dump 2: node 2 sent/completed/processed = 49/48/48"
    );
    // DdiPreemptCommand id 6 after the second reset log.
    sim.lanes[n2].preemption.request(PREEMPT_ID_6);
    // Fence 49 reaches a channel but never completes.
    sim.gsp_lock_available = true;
    sim.service_deferred();
    assert!(sim.lanes[n2].tracking.unresolved_dma());
    let p = sim.lanes[n2].tracking.progress();
    assert!(p.timed_out(2_000 + i64::from(p.limit_ms) * HZ / 1000, HZ));

    // --- Diagnostics: the TDR section now carries the progress record.
    let mut block = [0u8; 28 + recovery::PROGRESS_RECORD_SIZE + recovery::TERMINATOR_SIZE];
    let header = diagnostic_header(block.len()).unwrap();
    block[..28].copy_from_slice(&header);
    let front = sim.lanes[n2].tracking.front().unwrap();
    let rec = recovery::NodeProgress {
        node: 2,
        engine: 0,
        submitted: sim.lanes[n2].submitted,
        completed: sim.lanes[n2].completed,
        processed: sim.lanes[n2].tracking.cursors().processed,
        head_state: recovery::HEAD_PRESENT | recovery::HEAD_ISSUED | recovery::HEAD_CHANNEL,
        head_ticks: front.issue_ticks,
    };
    assert!(recovery::write_progress_record(&mut block[28..], &rec));
    // R5 staged envelope: terminator after the body, then finalize.
    let body_end = 28 + recovery::PROGRESS_RECORD_SIZE;
    block[body_end..].copy_from_slice(&recovery::DIAGNOSTIC_TERMINATOR);
    let total = block.len();
    let checksum = recovery::finalize_diagnostic(&mut block, total);
    assert_eq!(&block[..4], b"NVCD");
    assert_ne!(&block[20..28], &[0u8; 8], "length/checksum finalized");
    assert_eq!(checksum, recovery::diagnostic_checksum(&block[28..total]));
    assert_eq!(u32::from_le_bytes(block[36..40].try_into().unwrap()), 49, "sent");
    assert_eq!(
        u32::from_le_bytes(block[40..44].try_into().unwrap()),
        48,
        "completed"
    );

    // --- Reset attempt with more traffic behind: H1 reconciles the FIFO
    // before the unresolved-DMA bail-out.
    sim.gsp_lock_available = false;
    sim.submit_virtual(2, 0, 50, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    assert_eq!(sim.reset_from_timeout(), Err(0xC000_0001));
    assert_eq!(sim.head, sim.tail, "FIFO reconciled before the bail-out");
    assert!(sim.lanes[n2].tracking.unresolved_dma());
}

/// [V] PRESERVED stock shape (not changed by the 2472 fixes): the
/// synchronized reset worker (140e36d00 / 140e37340 selected by capability
/// bit 0x2d, parity.md §8:1163-1186) marks the accepted paging record
/// ABORTED and reports `aborted = fence 49` as LastAbortedFenceId to
/// Windows even though the DMA never completed — the abort outcome shape
/// the 2472 reset logs used. LastAbortedFenceId is an abort report, not a
/// completion; the H3 fix keeps it out of the acknowledged/progress path.
#[test]
fn synchronized_reset_marks_paging_record_aborted() {
    let mut t = Tracking::new();
    for f in 1..=48u32 {
        let mut r = SubmissionRecord::new(f, f, CH_HANDLE, true);
        r.issued = true;
        r.finished = true;
        let tk = t.accept(r).unwrap();
        t.begin_issue(tk, CH_HANDLE, 1_000);
    }
    t.retire(|_| true);
    let mut r49 = SubmissionRecord::new(49, FENCE_49, COLLECTOR_CTX, true);
    r49.flags = FLAGS_PAGING;
    let tk49 = t.accept(r49).unwrap();
    t.begin_issue(tk49, CH_HANDLE, 2_000);
    t.end_issue(tk49, false);

    let mut out = reset::Outcome::default();
    let ok = t.reset(
        reset::Worker::Sequence,
        reset::Policy {
            adapter_flags: 0x80,
            enable_kernel_reset: 1,
            descriptor_flags: 0,
        },
        &mut out,
        |_| {},
    );
    assert!(ok);
    assert_eq!(out.aborted, FENCE_49, "LastAbortedFenceId = 49 (accepted paging fence)");
    assert_eq!(t.cursors().processed, 49);
    // Sequence worker (140e36d00) does not append ordinary-channel records
    // to the abort list (append only for Worker::Fence); the ABORTED flag is
    // still set on the record and fence 49 is reported as the aborted fence.
    assert_eq!(out.count, 0);
    let mut out2 = reset::Outcome::default();
    let mut t2 = Tracking::new();
    let mut r = SubmissionRecord::new(1, FENCE_49, COLLECTOR_CTX, true);
    r.flags = FLAGS_PAGING;
    let tk = t2.accept(r).unwrap();
    // Non-ordinary channel flags select the record as the aborted fence in
    // the Fence worker (140e37340 `seq == first` selection branch).
    t2.record(tk).unwrap().channel_flags = 4;
    t2.begin_issue(tk, CH_HANDLE, 2_000);
    t2.end_issue(tk, false);
    assert!(t2.reset(
        reset::Worker::Fence,
        reset::Policy {
            adapter_flags: 0x80,
            enable_kernel_reset: 1,
            descriptor_flags: 0,
        },
        &mut out2,
        |_| {},
    ));
    assert_eq!(out2.aborted, FENCE_49);
}
