//! P6 factor 2 — doorbell batching / submission coalescing planner
//! (roadmap `GAMING_PERF_ROADMAP_MISTRAL_VIBE.md` §P6.4).
//!
//! Pure logic (no `unsafe`, no allocation): the kernel-wddm deferred
//! worker (`service_deferred_submissions`) wires this behind the
//! compile-time feature `p6-doorbell-batching` (default OFF — the shipped
//! default `.sys` behavior is byte-identical to the unbatched reference).
//! Safety model, wire protocol and the live evidence still required are
//! documented in `target/agent-notes/perf-p6.md` (factor 2).
//!
//! Batching coalesces only the **primary-channel doorbell MMIO write**:
//! every item still writes its own GPFIFO entries, WFI semaphore release,
//! USERD GP_PUT publish and `submitted_fence` store, so the method stream
//! is identical to the unbatched reference; only the doorbell write count
//! drops (one ring per same-channel run instead of one per item).

/// Slot metadata the planner needs (mirror of the `d3d_q` slot fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchSlotInfo {
    /// Slot kind (`scheduler::SUBMIT` / `scheduler::PREEMPT`).
    pub kind: u8,
    /// WDDM context handle of the target channel.
    pub ch: u32,
    /// GP lane index (node/engine class) of the slot.
    pub lane: u8,
    /// Legacy (non-virtual) submit flag.
    pub legacy: bool,
}

impl BatchSlotInfo {
    /// A slot joins a doorbell batch only as a virtual (non-legacy)
    /// SUBMIT. PREEMPT slots, legacy submits and every other kind are
    /// hard batch boundaries: preemption points and legacy semantics
    /// keep their exact position in the stream.
    #[inline]
    pub fn batchable(&self) -> bool {
        self.kind == super::SUBMIT && !self.legacy
    }
}

/// True when `next` continues the same-channel doorbell batch started by
/// `cur`: both batchable and identical `(ch, lane)`. The deferred worker
/// uses this single predicate for both arming (suppress `cur`'s doorbell
/// when `next` continues the batch) and flushing (ring all suppressed
/// doorbells before any slot that does not continue the previous one).
#[inline]
pub fn continues_batch(cur: &BatchSlotInfo, next: &BatchSlotInfo) -> bool {
    cur.batchable() && next.batchable() && cur.ch == next.ch && cur.lane == next.lane
}

/// Maximal length of the same-channel batch starting at the slot `get(0)`
/// yields: consecutive batchable slots with identical `(ch, lane)`.
/// `available` bounds the scan (slots from head to tail). Returns 0 when
/// the start slot is not batchable, else `>= 1`. Used by tests and
/// metrics to compute expected doorbell counts (one ring per run).
pub fn batch_run_len(get: impl Fn(usize) -> BatchSlotInfo, available: usize) -> usize {
    if available == 0 {
        return 0;
    }
    let first = get(0);
    if !first.batchable() {
        return 0;
    }
    let mut len = 1;
    while len < available {
        let s = get(len);
        if !continues_batch(&first, &s) {
            break;
        }
        len += 1;
    }
    len
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::scheduler::{PREEMPT, SUBMIT};
    use std::vec::Vec;

    const fn slot(kind: u8, ch: u32, lane: u8, legacy: bool) -> BatchSlotInfo {
        BatchSlotInfo {
            kind,
            ch,
            lane,
            legacy,
        }
    }

    fn submit(ch: u32, lane: u8) -> BatchSlotInfo {
        slot(SUBMIT, ch, lane, false)
    }

    /// Naive reference implementation (independent of `continues_batch`).
    fn reference_run_len(slots: &[BatchSlotInfo], start: usize) -> usize {
        if start >= slots.len() {
            return 0;
        }
        let first = slots[start];
        if first.kind != SUBMIT || first.legacy {
            return 0;
        }
        let mut len = 1;
        while start + len < slots.len() {
            let s = slots[start + len];
            if s.kind != SUBMIT || s.legacy || s.ch != first.ch || s.lane != first.lane {
                break;
            }
            len += 1;
        }
        len
    }

    #[test]
    fn continues_batch_truth_table() {
        let a = submit(1, 0);
        // Same channel+lane virtual submit continues.
        assert!(continues_batch(&a, &submit(1, 0)));
        // Channel switch breaks.
        assert!(!continues_batch(&a, &submit(2, 0)));
        // Lane switch breaks.
        assert!(!continues_batch(&a, &submit(1, 1)));
        // Preemption point breaks (both directions).
        assert!(!continues_batch(&a, &slot(PREEMPT, 1, 0, false)));
        assert!(!continues_batch(&slot(PREEMPT, 1, 0, false), &a));
        // Legacy submit breaks (both directions).
        assert!(!continues_batch(&a, &slot(SUBMIT, 1, 0, true)));
        assert!(!continues_batch(&slot(SUBMIT, 1, 0, true), &a));
        // Unknown kinds break.
        assert!(!continues_batch(&a, &slot(7, 1, 0, false)));
        assert!(!continues_batch(&slot(7, 1, 0, false), &a));
    }

    #[test]
    fn batch_run_len_matches_naive_reference_exhaustively() {
        // Exhaustive over all 4-slot streams of a 6-symbol alphabet:
        // submit ch1/ch2, legacy ch1, preempt ch1, submit ch1 lane1,
        // unknown kind. 6^4 = 1296 streams x 4 start offsets.
        let alphabet = [
            submit(1, 0),
            submit(2, 0),
            slot(SUBMIT, 1, 0, true),
            slot(PREEMPT, 1, 0, false),
            submit(1, 1),
            slot(7, 1, 0, false),
        ];
        for a in alphabet {
            for b in alphabet {
                for c in alphabet {
                    for d in alphabet {
                        let stream = [a, b, c, d];
                        for start in 0..4 {
                            let got = batch_run_len(|i| stream[start + i], 4 - start);
                            let want = reference_run_len(&stream, start);
                            assert_eq!(
                                got, want,
                                "run_len mismatch at start {start} in {stream:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn batch_run_len_bounds_and_empty() {
        assert_eq!(batch_run_len(|_| submit(1, 0), 0), 0);
        // Available bound stops the scan even mid-run.
        let stream = [submit(1, 0); 8];
        assert_eq!(batch_run_len(|i| stream[i], 3), 3);
        assert_eq!(batch_run_len(|i| stream[i], 8), 8);
        // Non-batchable start yields 0.
        let preempt = [slot(PREEMPT, 1, 0, false), submit(1, 0)];
        assert_eq!(batch_run_len(|i| preempt[i], 2), 0);
    }

    /// Reference-comparison sim of the deferred-worker wire protocol
    /// (factor 2 mission requirement): the batched model (arm per
    /// `continues_batch` lookahead, boundary flush, after-loop flush)
    /// must produce the **identical method stream** as the unbatched
    /// reference, satisfy the coverage invariant (a suppressed publish is
    /// rung on its channel before any different-channel slot is
    /// processed), and ring exactly one doorbell per same-channel run
    /// plus one per failure-cut flush.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ev {
        Publish(u32, u32), // (ch, fence_id)
        Ring(u32),         // ch
        Skip,              // non-submit slot processed (preempt/legacy/etc.)
    }

    /// One modeled slot: info + whether the issue publishes (false models
    /// a staging/group_ready failure that consumes the head without
    /// publishing) + fence id for stream identity.
    #[derive(Clone, Copy, Debug)]
    struct SimSlot {
        info: BatchSlotInfo,
        publishes: bool,
        fence: u32,
    }

    /// Unbatched reference: every publishing submit rings its channel.
    fn run_reference(slots: &[SimSlot]) -> (Vec<Ev>, u32) {
        let mut ev = Vec::new();
        let mut rings = 0;
        for s in slots {
            if s.info.kind == SUBMIT && s.publishes {
                ev.push(Ev::Publish(s.info.ch, s.fence));
                ev.push(Ev::Ring(s.info.ch));
                rings += 1;
            } else {
                ev.push(Ev::Skip);
            }
        }
        (ev, rings)
    }

    /// Batched model mirroring the worker wire protocol exactly:
    /// boundary flush at the top of each iteration when the previous
    /// consumed slot does not continue into this one, binary arm per
    /// one-slot lookahead, after-loop flush.
    fn run_batched(slots: &[SimSlot]) -> (Vec<Ev>, u32) {
        let mut ev = Vec::new();
        let mut rings = 0;
        let mut pending: Vec<u32> = Vec::new(); // channels with unrung publishes
        let mut prev: Option<BatchSlotInfo> = None;
        let flush = |ev: &mut Vec<Ev>, pending: &mut Vec<u32>, rings: &mut u32| {
            for &ch in pending.iter() {
                ev.push(Ev::Ring(ch));
                *rings += 1;
            }
            pending.clear();
        };
        for (i, s) in slots.iter().enumerate() {
            // Top-of-loop boundary flush (before any dispatch of this slot).
            if let Some(p) = prev {
                if !continues_batch(&p, &s.info) {
                    flush(&mut ev, &mut pending, &mut rings);
                }
            }
            if s.info.kind == SUBMIT && s.publishes {
                ev.push(Ev::Publish(s.info.ch, s.fence));
                let next = slots.get(i + 1).map(|n| n.info);
                let arm = next.is_some_and(|n| continues_batch(&s.info, &n));
                if arm {
                    if !pending.contains(&s.info.ch) {
                        pending.push(s.info.ch);
                    }
                } else {
                    ev.push(Ev::Ring(s.info.ch));
                    rings += 1;
                    pending.retain(|&c| c != s.info.ch);
                }
            } else {
                ev.push(Ev::Skip);
            }
            prev = Some(s.info);
        }
        // After-loop flush.
        flush(&mut ev, &mut pending, &mut rings);
        (ev, rings)
    }

    /// The method stream (publishes + skips, ignoring rings) must be
    /// identical; every publish must be covered by a later ring on the
    /// same channel before any different-channel event is processed.
    fn check_stream(slots: &[SimSlot]) {
        let (ref_ev, ref_rings) = run_reference(slots);
        let (bat_ev, bat_rings) = run_batched(slots);
        let strip = |ev: &[Ev]| -> Vec<Ev> {
            ev.iter()
                .copied()
                .filter(|e| !matches!(e, Ev::Ring(_)))
                .collect()
        };
        assert_eq!(
            strip(&ref_ev),
            strip(&bat_ev),
            "method stream diverged for {slots:?}"
        );
        assert!(
            bat_rings <= ref_rings,
            "batched rang more than reference for {slots:?}"
        );
        // Coverage invariant on the batched stream.
        let mut unrung: Vec<(u32, usize)> = Vec::new(); // (ch, publish index)
        for (idx, e) in bat_ev.iter().enumerate() {
            match *e {
                Ev::Publish(ch, _) => unrung.push((ch, idx)),
                Ev::Ring(ch) => unrung.retain(|&(c, _)| c != ch),
                Ev::Skip => {
                    // A different-channel slot may only be processed when
                    // no suppressed publish is outstanding... Skip carries
                    // no channel in the model, so check at Publish/Ring of
                    // other channels below.
                    let _ = idx;
                }
            }
            // No publish/ring of a different channel while unrung exists.
            if let Ev::Publish(ch, _) | Ev::Ring(ch) = *e {
                if let Some(&(c, _)) = unrung.first() {
                    assert!(
                        c == ch,
                        "channel {ch} processed while channel {c} has an unrung suppressed publish (stream {slots:?})"
                    );
                }
            }
        }
        assert!(
            unrung.is_empty(),
            "unrung suppressed publishes remain at end for {slots:?}"
        );
    }

    #[test]
    fn sim_reference_comparison_boundaries() {
        let s = |ch: u32, fence: u32| SimSlot {
            info: submit(ch, 0),
            publishes: true,
            fence,
        };
        let fail = |ch: u32, fence: u32| SimSlot {
            info: submit(ch, 0),
            publishes: false,
            fence,
        };
        let preempt = |fence: u32| SimSlot {
            info: slot(PREEMPT, 0, 0, false),
            publishes: false,
            fence,
        };
        let legacy = |ch: u32, fence: u32| SimSlot {
            info: slot(SUBMIT, ch, 0, true),
            publishes: true,
            fence,
        };

        // Single item: no batching possible.
        check_stream(&[s(1, 10)]);
        // Same-channel run of 3 with distinct fences (fence boundaries
        // inside a batch): one ring total, stream identical.
        check_stream(&[s(1, 10), s(1, 11), s(1, 12)]);
        // Channel switch mid-stream.
        check_stream(&[s(1, 10), s(1, 11), s(2, 20), s(2, 21), s(1, 12)]);
        // Preemption point between same-channel items.
        check_stream(&[s(1, 10), preempt(99), s(1, 11)]);
        // Legacy item between virtual items of the same channel.
        check_stream(&[s(1, 10), legacy(1, 11), s(1, 12)]);
        // Mid-run failure (consumed without publishing) at every position.
        check_stream(&[fail(1, 10), s(1, 11), s(1, 12)]);
        check_stream(&[s(1, 10), fail(1, 11), s(1, 12)]);
        check_stream(&[s(1, 10), s(1, 11), fail(1, 12)]);
        check_stream(&[s(1, 10), fail(1, 11), fail(1, 12)]);
        // Failure exactly at a channel switch.
        check_stream(&[s(1, 10), fail(1, 11), s(2, 20)]);
        // Alternating channels (no batching possible).
        check_stream(&[s(1, 10), s(2, 20), s(1, 11), s(2, 21)]);
        // Lane switch breaks the batch.
        check_stream(&[
            SimSlot {
                info: submit(1, 0),
                publishes: true,
                fence: 1,
            },
            SimSlot {
                info: submit(1, 1),
                publishes: true,
                fence: 2,
            },
        ]);
        // Long run with failures and switches mixed.
        check_stream(&[
            s(1, 1),
            s(1, 2),
            fail(1, 3),
            s(1, 4),
            s(2, 5),
            preempt(6),
            s(2, 7),
            s(2, 8),
            fail(2, 9),
            s(1, 10),
        ]);
    }

    #[test]
    fn sim_doorbell_counts_match_run_structure() {
        let s = |ch: u32, fence: u32| SimSlot {
            info: submit(ch, 0),
            publishes: true,
            fence,
        };
        // One run of 3 -> exactly 1 ring (reference: 3).
        let (_, rings) = run_batched(&[s(1, 1), s(1, 2), s(1, 3)]);
        assert_eq!(rings, 1);
        let (_, ref_rings) = run_reference(&[s(1, 1), s(1, 2), s(1, 3)]);
        assert_eq!(ref_rings, 3);
        // Two runs (channel switch) -> 2 rings.
        let (_, rings) = run_batched(&[s(1, 1), s(1, 2), s(2, 3), s(2, 4)]);
        assert_eq!(rings, 2);
        // Run cut short by a failure: suppressed publish flushed at the
        // boundary -> 2 rings for 2 publishes in one broken run.
        let fail = SimSlot {
            info: submit(1, 0),
            publishes: false,
            fence: 9,
        };
        let (_, rings) = run_batched(&[s(1, 1), fail, s(2, 2)]);
        assert_eq!(rings, 2, "failure-cut run must flush at the boundary");
    }
}
