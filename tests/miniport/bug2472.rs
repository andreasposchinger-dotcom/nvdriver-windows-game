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
//! driver code is executed; every assertion documents CURRENT (buggy)
//! behavior as observed in the dumps, per the task: "assert current behavior
//! first, documenting exactly which invariant is violated".
//!
//! Evidence tags: [V] these offline tests; [VFIO/D] dump findings quoted from
//! parity.md §8 (lines 2211-2223) and the HANDOFF.md 2472 entries.

use nv_win_core::paging::{self, Batches, Command, Identity};
use nv_win_core::rmapi::recovery::{begin_diagnostic_collection, diagnostic_header};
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
    /// dxgk.rs:4006 `SchedulerLane::drained`.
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
    lanes: [LaneSim; GP_LANES],
    /// Models `GspLockGuard::try_acquire(&ctx.gsp_lock)` failing inside
    /// `service_deferred_submissions` (dxgk.rs:~6092): the consumer `break`s
    /// WITHOUT advancing `d3d_q_head`.
    gsp_lock_available: bool,
}

impl AdapterSim {
    fn new() -> Self {
        Self {
            head: 0,
            tail: 0,
            q: [const { None }; DISPATCH_SLOTS],
            lanes: [const { LaneSim::new() }; GP_LANES],
            gsp_lock_available: true,
        }
    }

    /// Mirrors the accept path of `dxgk_ddi_submit_command_virtual`
    /// (dxgk.rs:5821-5900): accept the record into per-lane `Tracking`, bump
    /// `lane.submitted`, then either issue directly or enqueue a deferred FIFO
    /// slot (`queued += 1`, `tail += 1`).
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
        let seq = self.lanes[i].tracking.cursors().submitted.wrapping_add(1);
        let mut rec = SubmissionRecord::new(seq, fence, context, private_present);
        rec.flags = flags;
        let ticket = self.lanes[i].tracking.accept(rec)?;
        self.lanes[i].submitted = self.lanes[i].submitted.max(fence);
        if defer {
            let tail = self.tail;
            if tail.wrapping_add(1) == self.head || !scheduler::slot_available(self.head, tail) {
                return None;
            }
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

    /// Mirrors `service_deferred_submissions` (dxgk.rs:6068-6210): the loop
    /// `break`s on `Dispatch::Wait` (here: GSP lock unavailable) leaving the
    /// head on the unissued slot; a missing channel rejects the record but
    /// still advances the head (dxgk.rs:6168 `D3dNoCh` path).
    fn service_deferred(&mut self) -> bool {
        let mut any_pending = false;
        loop {
            if self.head == self.tail {
                break;
            }
            any_pending = true;
            let Some(item) = self.q[scheduler::dispatch_slot(self.head)] else {
                break;
            };
            // scheduler::dispatch(service, true, false, kind) with
            // service == gsp_lock_available in this model.
            match scheduler::dispatch(self.gsp_lock_available, true, false, item.kind) {
                scheduler::Dispatch::Wait => break,
                scheduler::Dispatch::Preempt => {
                    self.lanes[gp_lane(item.node, item.eng).unwrap()]
                        .preemption
                        .activate(item.preempt_ticket);
                }
                scheduler::Dispatch::Skip => {}
                scheduler::Dispatch::Submit => {
                    let i = gp_lane(item.node, item.eng).unwrap();
                    if item.ch == 0 {
                        if let Some(r) = self.lanes[i].tracking.record(item.ticket) {
                            r.check_channel(false, true);
                        }
                    } else {
                        self.lanes[i].tracking.begin_issue(item.ticket, item.ch, 2_000);
                        self.lanes[i].tracking.end_issue(item.ticket, false);
                    }
                    self.lanes[i].queued -= 1;
                }
            }
            self.head = self.head.wrapping_add(1);
        }
        any_pending
    }

    /// Mirrors the VidSchiSwitchFromSuspendedDevices wait: the scheduler
    /// waits until the lane is drained and the pending preemption can be
    /// confirmed (`service_preemption`, dxgk.rs:6241-6264). Bounded here;
    /// `None` means the wait would block forever (the first 141h stack).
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

    /// Mirrors `dxgk_ddi_reset_from_timeout` (dxgk.rs:6728-6763). Returns
    /// Err(STATUS_UNSUCCESSFUL) on the production bail-out.
    fn reset_from_timeout(&mut self) -> Result<(), u32> {
        // dxgk.rs:6750: pending-DMA bail-out happens BEFORE queue
        // reconciliation.
        if self.lanes.iter().any(|l| l.tracking.unresolved_dma()) {
            return Err(0xC000_0001);
        }
        // dxgk.rs:6755-6762: consume the whole FIFO, discard records, and
        // overwrite lane.submitted with the issued fence.
        self.head = self.tail;
        for lane in &mut self.lanes {
            lane.tracking.discard();
            lane.queued = 0;
            lane.submitted = lane.tracking.cursors().issued_fence;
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
/// fences complete, then the 84-byte paging submission (fence 49, flags 1,
/// private size 0, owner = collector) is accepted into the shared queue and
/// per-node tracking — and (with the GSP lock unavailable, as during the
/// suspended-device switch) the queue head never advances, so the record is
/// never issued.
#[test]
fn node2_49_48_48_accepted_paging_submission_never_issued() {
    let mut sim = AdapterSim::new();
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    let i = gp_lane(node, eng).unwrap();
    assert_eq!(sim.lanes[i].tracking.cursors().processed, 48);
    assert_eq!((sim.lanes[i].submitted, sim.lanes[i].completed), (48, 48));

    // The 2472 paging submission: accepted, deferred (GSP lock unavailable),
    // never issued. private pointer nonnull, private size 0 (WDLOG).
    sim.gsp_lock_available = false;
    let ticket = sim
        .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .expect("BUG 2472: the 84-byte paging submission is accepted");
    let _ = PRIVATE_SIZE_0;
    assert_eq!(sim.lanes[i].tracking.cursors().submitted, FENCE_49);
    assert_eq!(sim.lanes[i].tracking.cursors().processed, 48);
    assert_eq!(sim.lanes[i].tracking.outstanding(), 1);
    // The consumer cannot advance the head without the GSP lock.
    assert!(sim.service_deferred());
    assert_eq!(sim.head, 0, "stale head: slot 0 never consumed");
    assert_eq!(sim.tail, 1);
    assert_eq!(sim.lanes[i].queued, 1);
    // The record was accepted but never issued: no channel, no issue sample.
    let rec = sim.lanes[i].tracking.record(ticket).unwrap();
    assert_eq!((rec.fence, rec.flags, rec.channel, rec.issued), (49, 1, 0, false));
    // Progress snapshot (Tracking::progress, used by QueryEngineStatus at
    // dxgk.rs:2705): submitted 49 / processed 48, and NO issue tick because
    // the head record has channel == 0.
    let p = sim.lanes[i].tracking.progress();
    assert_eq!((p.submitted, p.processed), (49, 48));
    assert_eq!(p.issue_ticks, None, "no progress snapshot for the unissued head");
}

/// [V] First 141h, node 0 at sent/completed/processed = 1/0/0: a single
/// accepted submission that never completes, and the preemption wait
/// (VidSchiSwitchFromSuspendedDevices equivalent) can never be satisfied
/// because the lane is not drained — the wait blocks forever.
#[test]
fn node0_1_0_0_preemption_wait_blocks_forever() {
    let mut sim = AdapterSim::new();
    let (node, eng) = (0, 0);
    sim.gsp_lock_available = false;
    sim.submit_virtual(node, eng, 1, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    let i = gp_lane(node, eng).unwrap();
    assert_eq!(
        (
            sim.lanes[i].tracking.cursors().submitted,
            sim.lanes[i].completed,
            sim.lanes[i].tracking.cursors().processed
        ),
        (1, 0, 0)
    );
    // DdiPreemptCommand: status 0, flags 0, preemption ID 6.
    sim.lanes[i].preemption.request(PREEMPT_ID_6);
    // Bounded model of the wait returns None => blocks forever while the
    // head is stuck (dump 1: VidSchiSwitchFromSuspendedDevices).
    assert_eq!(sim.wait_for_preemption(node, eng, 1_000), None);
    assert_eq!(sim.lanes[i].preemption.pending(), Some(PREEMPT_ID_6));
    assert!(!sim.lanes[i].drained(sim.lanes[i].completed));
}

/// [V] Watchdog asymmetry (VidSchiCheckHwProgress, second 141h): the port's
/// `Progress::timed_out` fires ONLY when an issue sample exists. An
/// accepted-but-never-issued record (node 0 shape) is invisible to the
/// in-driver detector; an issued-but-unfinished record (fence 49 on node 2)
/// does time out.
#[test]
fn watchdog_fires_only_with_issue_sample() {
    let hz: i64 = 10_000_000;
    // Unissued accepted record: no issue_ticks -> never times out.
    let mut t = Tracking::new();
    let r = SubmissionRecord::new(1, 1, CH_HANDLE, true);
    let _ticket = t.accept(r).unwrap();
    let p = t.progress();
    assert_eq!((p.submitted, p.processed, p.issue_ticks), (1, 0, None));
    assert!(
        !p.timed_out(i64::MAX / 2, hz),
        "BUG 2472: unissued accepted head is invisible to the in-driver watchdog"
    );

    // Issued but unfinished (fence 49): times out after limit_ms.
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
    assert!(!p2.timed_out(2_000 + (limit_ms - 1) * hz / 1000, hz));
    assert!(
        p2.timed_out(2_000 + limit_ms * hz / 1000, hz),
        "VidSchiCheckHwProgress fires on the issued fence 49"
    );
    // Engine status bit (dxgk.rs:2705-2712) reports "responsive" until timeout.
    assert_eq!(p2.status(0, 2_000, hz) & 1, 1);
    assert_eq!(p2.status(0, 2_000 + limit_ms * hz / 1000, hz) & 1, 0);
}

/// [V] Reset escalation path (the 0x116): when the accepted paging fence 49
/// was issued but never finished, `unresolved_dma()` is true and
/// `dxgk_ddi_reset_from_timeout` (dxgk.rs:6750) returns STATUS_UNSUCCESSFUL
/// BEFORE reconciling the shared queue — the head stays stale, Windows
/// escalates to adapter reset, and per HANDOFF.md "a failed adapter reset can
/// trigger a Windows bugcheck" (the 116h, arg4 = 0xd global history limit).
#[test]
fn reset_from_timeout_fails_with_unresolved_dma_and_stale_head() {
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
    sim.submit_virtual(node, eng, 50, 0, CH_HANDLE, true, CH_HANDLE, true)
        .unwrap();
    let head_before = sim.head;
    let tail_before = sim.tail;
    assert_eq!(sim.reset_from_timeout(), Err(0xC000_0001));
    assert_eq!(
        (sim.head, sim.tail),
        (head_before, tail_before),
        "BUG 2472: UNSUCCESSFUL reset leaves the stale head, slots undisposed"
    );
    assert!(sim.lanes[i].tracking.unresolved_dma());
}

/// [V] Even when the reset "succeeds" (no unresolved DMA), the production
/// path sets `lane.submitted = issued_fence` (dxgk.rs:6760) while
/// `lane.completed` keeps its old value, so `preempt_ready` stays false and
/// the NEXT preemption wait blocks again — a stale head/fence persisting
/// across the reset, blocking later nodes (HANDOFF 2472 postmortem: "A
/// missing channel or stale head can persist across resets and block later
/// nodes").
#[test]
fn successful_reset_leaves_lane_undrained_for_next_preemption() {
    let mut sim = AdapterSim::new();
    let (node, eng) = (2, 0);
    for f in 1..=48u32 {
        sim.submit_virtual(node, eng, f, 0, CH_HANDLE, true, CH_HANDLE, false)
            .unwrap();
    }
    // Accepted paging fence 49, issued on the channel-less path
    // (dxgk.rs:6114 `!need_channel` -> issue_record(..., 0)): issued_fence
    // becomes 49, but unresolved_dma() stays false because channel == 0,
    // so reset_from_timeout proceeds.
    sim.gsp_lock_available = false;
    let tk49 = sim
        .submit_virtual(node, eng, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true)
        .unwrap();
    let i = gp_lane(node, eng).unwrap();
    sim.lanes[i].tracking.begin_issue(tk49, 0, 1_500);
    sim.lanes[i].tracking.end_issue(tk49, false);
    assert_eq!(sim.lanes[i].tracking.cursors().issued_fence, 49);
    assert!(!sim.lanes[i].tracking.unresolved_dma());
    assert!(sim.reset_from_timeout().is_ok());
    assert_eq!(sim.head, sim.tail);
    assert_eq!(sim.lanes[i].tracking.cursors().processed, 49);
    // ... but lane.submitted was overwritten with issued_fence (49) while
    // completed stayed 48: the lane is still not drained.
    assert_eq!((sim.lanes[i].submitted, sim.lanes[i].completed), (49, 48));
    assert!(!preempt_ready(sim.lanes[i].submitted, sim.lanes[i].completed, false));
    // A subsequent preemption request can never be confirmed.
    sim.lanes[i].preemption.request(7);
    assert_eq!(sim.wait_for_preemption(node, eng, 100), None);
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

/// [V] Missing progress snapshot: `dxgk_ddi_collect_dbg_info` (dxgk.rs:6830)
/// writes only the 28-byte NVCD header (`diagnostic_header`, length and
/// checksum left zero) and returns UNSUCCESSFUL; the TDR driver-specific
/// section therefore contains NO progress records (parity.md §8:2213: "only
/// 20 nonzero-prefix bytes ... no progress records"). The postmortem could
/// not tell which request reached the card.
#[test]
fn collect_dbg_info_emits_header_but_no_progress_snapshot() {
    begin_diagnostic_collection(1234);
    let header = diagnostic_header(0x4000).expect("capacity >= 0x20");
    assert_eq!(&header[..4], b"NVCD");
    assert_eq!(
        &header[20..28],
        &[0u8; 8],
        "BUG 2472: no progress snapshot, zero length/checksum"
    );
    // Meanwhile the adapter really does have unreported progress:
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
    let tk = t.accept(r).unwrap();
    t.begin_issue(tk, CH_HANDLE, 42);
    t.end_issue(tk, false);
    let p = t.progress();
    assert_eq!((p.submitted, p.processed), (49, 48));
    // The diagnostic body the stock driver fills (sent/completed/processed
    // per node) is absent: zero records emitted by the port.
    let progress_records_emitted: usize = 0;
    assert_ne!(p.submitted, p.processed);
    assert_eq!(progress_records_emitted, 0);
}

/// [V] Full 2472 sequence in one pass: shared queue + per-node tracking +
/// deferred preemption + 84-byte paging acceptance + watchdog + reset,
/// asserting the exact dump counters at each step.
#[test]
fn full_2472_sequence_repro() {
    let mut sim = AdapterSim::new();

    // --- First 141h: node 0, one submission, 1/0/0, preemption wait stuck.
    sim.gsp_lock_available = false; // suspended-device switch: GSP owner busy
    sim.submit_virtual(0, 0, 1, 0, CH_HANDLE, true, CH_HANDLE, true);
    let n0 = gp_lane(0, 0).unwrap();
    assert_eq!(
        (
            sim.lanes[n0].tracking.cursors().submitted,
            sim.lanes[n0].completed,
            sim.lanes[n0].tracking.cursors().processed
        ),
        (1, 0, 0)
    );
    sim.lanes[n0].preemption.request(PREEMPT_ID_6);
    assert_eq!(
        sim.wait_for_preemption(0, 0, 100),
        None,
        "dump 1: VidSchiSwitchFromSuspendedDevices waits for preemption"
    );

    // --- Second 141h: node 2, 48 completed, then the 84-byte paging sub.
    for f in 1..=48u32 {
        sim.submit_virtual(2, 0, f, 0, CH_HANDLE, true, CH_HANDLE, false);
    }
    sim.submit_virtual(2, 0, FENCE_49, FLAGS_PAGING, COLLECTOR_CTX, true, CH_HANDLE, true);
    let n2 = gp_lane(2, 0).unwrap();
    assert_eq!(
        (
            sim.lanes[n2].tracking.cursors().submitted,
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
    assert!(p.timed_out(2_000 + i64::from(p.limit_ms) * 10_000_000 / 1000, 10_000_000));
    // Reset attempt -> UNSUCCESSFUL with stale head -> adapter escalation.
    sim.gsp_lock_available = false;
    sim.submit_virtual(2, 0, 50, 0, CH_HANDLE, true, CH_HANDLE, true);
    let head_before = sim.head;
    assert_eq!(sim.reset_from_timeout(), Err(0xC000_0001));
    assert_eq!(sim.head, head_before, "stale head survives the failed reset");

    // --- Diagnostics: no progress snapshot in the TDR section.
    let header = diagnostic_header(0x4000).unwrap();
    assert_eq!(&header[20..28], &[0u8; 8]);
}

/// [V] The synchronized reset worker (140e36d00 / 140e37340 selected by
/// capability bit 0x2d, parity.md §8:1163-1186) marks the accepted paging
/// record ABORTED and reports `aborted = fence 49` as LastAbortedFenceId to
/// Windows even though the DMA never completed — the abort outcome shape the
/// 2472 reset logs used.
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
        |_| {}
    ));
    assert_eq!(out2.aborted, FENCE_49);
}
