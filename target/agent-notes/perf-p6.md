# P6 — Hot-Path-Entflechtung (offline parts) — implementation notes

Session: offline implementation (user away gaming; NO host actions, NO driver
load, NO GPU/PCI access, NO device-handle opens — AGENTS.md §2 pre-live rules
respected; no pre-live review triggered because nothing was loaded).
Base: `5144059` (main, obs-tooling landed). All commits local only, NOT pushed.
Gate: `tools/validate_all.ps1` 6/6 before every commit; `largest_stack` 968 B
(unchanged vs. base), `simd_instructions` 0 on every factor commit.

Evidence tags: `[V]` offline unit/mock/oracle tests + gate 6/6;
`[D]` static analysis / code read; `[A]` unknown/unverified — never guessed.
**No live/VM/hardware run was performed in this session.** All live-measurement
items remain documented as blocked-needs-live.

Roadmap reference: `GAMING_PERF_ROADMAP_MISTRAL_VIBE.md` §P6 + recommended
order step 5; perf-backlog `perf/backlog.md` families 3/5 (tier-2).

---

## Factor 1 — Persistent VA→PA mapping cache (roadmap §P6.2, backlog family 3)

Commit: `f4644fc` — `wddm: P6.1 persistent PA→kernel-VA mapping cache for the submit page walk + staging`

### What the hot path actually does (REA, never guessed)

Mission phrasing said "persistent mapping cache for active
GPFIFO/USERD/semaphore pages". Code read shows those pages are
`DmaAllocation`s with permanent CPU VAs — they are **never** mapped via
`MmMapIoSpaceEx`. The actual per-submit maps are:

1. `hw_exec.rs` `read_phys_u64` (was `:2542`): one
   `MmMapIoSpaceEx(pa, 0x1000, PAGE_READWRITE)` + read + `MmUnmapIoSpace`
   **per page-table level read** inside `walk_va_to_pa` — up to 5 map/unmap
   pairs per walk (PD2, PD1, PD0 lo, PD0 hi, PT).
2. `hw_exec.rs` `stage_group` (was `:2628`): one more map/unmap pair per
   staged pushbuffer source page (the user/KMD GPFIFO list page being
   copied into the channel ring).

`walk_va_to_pa` is called only from `stage_group`; `stage_group` only from
`submit_d3d_async`; `submit_d3d_async` only from the deferred worker
(`service_deferred_submissions`, dxgk.rs `:7706`). `submit_async_ex`
(legacy path) performs no maps at all. The only other
`MmMapIoSpaceEx` site, `install_private_root` (dxgk.rs `:5622`,
SetRootPageTable), is a cold write path and was deliberately left
transient.

### Design

`PersistentMapCache` (new, `hw_exec.rs`): fixed 64-entry table
(`MAP_CACHE_ENTRIES`), keyed by **host physical address**, storing the
kernel VA from `MmMapIoSpaceEx`. LRU eviction (wrapping tick) unmaps
exactly one entry when full. Zero allocation, zero atomics; lives inside
`HwExecManager` (NonPagedPool, zero-initialized by `alloc_uninit`).

- `read_phys_u64` became a `&mut self` method using
  `map_cache.map_page(pa)`; `walk_va_to_pa` became `&mut self` (only
  caller `stage_group` already had `&mut self`).
- `stage_group` maps the pushbuffer source page through the cache
  **before** borrowing the destination ring (avoids overlapping borrows);
  the copy loop is unchanged and still reads volatile.
- `klog::perf::MM_MAP_CALLS_TOTAL` now counts **real** `MmMapIoSpaceEx`
  calls only (moved into the miss path), so `mm_map_calls_per_submit`
  directly measures the cache effect live. Counter semantics preserved.

### Safety model (why this cannot corrupt or stall)

- **Mappings are cached, never values.** Every read still fetches current
  page content volatile. PTE/PDE updates by GSP-RM, `map_gr_va_at`,
  `install_private_root`, or GPU DMA remain visible exactly as with
  transient mappings (same `PAGE_READWRITE` mapping type; x64 DMA is
  cache-coherent). Proven by test `walk_caches_mappings_not_walk_results`:
  a PTE rewritten through the cached mapping is observed by the very next
  walk with zero new map calls.
- **Both consumers are read-only** (`read_phys_u64` reads PTEs;
  `stage_group` reads the source page and writes only into the channel's
  own `DmaAllocation` ring). A stale entry can therefore never corrupt
  reused memory — it returns the current content of that PA, identical to
  what a fresh transient map would return.
- **Full invalidation on every lifetime event that can free/detach a
  cached page** (selective invalidation is impossible: WDDM-owned PT pages
  and user pushbuffer pages are not tracked by this driver):
  - `destroy_channel` (context destroy; also runs the channel-stop RM
    controls) — hook at the top of the matched-channel block.
  - `reclaim_directory` (vaspace teardown/recycle, incl. the retained
    path where the root PD2 key is detached) — hook before
    `root_pd2_pa = 0`.
  - `teardown_and_free` — hook first, before any channel/vaspace teardown
    and before `ExFreePoolWithTag` of the manager block that owns the
    table. StopDevice (dxgk.rs `:2757`), RemoveDevice (`:2797`) and
    surprise removal all funnel through here; both stop the poller first.
  - `dxgk_ddi_reset_engine` (dxgk.rs `:3705`) **frees no cacheable page**
    — verified by code read: it only resets tracking records and
    preemption state under dispatch_mutex + gsp_lock + state_lock. No hook
    needed; reset interleaving sim tests are factor 4 scope.
  - Complete free-site evidence: every `*.dma.take()` of page-table /
    channel pages in the crate is inside those three functions
    (grep-verified: `reclaim_directory` `:1467-1471`, `destroy_channel`
    `:2504-2529`, `teardown_and_free` `:3114-3118` at base).
- **Concurrency**: every cache accessor and every invalidation site runs
  under the GSP lifetime guard (`gsp_lock`, an `AtomicU32` spinlock): the
  deferred worker holds it per item around `submit_d3d_async`;
  `destroy_channel` callers hold it (`GspLockGuard::acquire` in
  `dxgk_ddi_destroy_context`); teardown stops the poller thread before
  `teardown_and_free`. The poller's lock-free observation loop never
  touches the cache (it reads only atomics + `sem_cpu_va` DMAs).
- **IRQL**: map/unmap calls happen in exactly the same contexts as before
  (`<= DISPATCH_LEVEL`); eviction/invalidation unmaps are cold-path.
- Residual hazard, documented not hidden: a cached BAR1/VRAM mapping
  (aperture 1) becomes invalid on surprise removal — covered by the
  RemoveDevice → `teardown_and_free` invalidation. RAM-page entries whose
  PA is reused read current content (benign, read-only).

### Tests (all [V], in-crate `hw_exec::p6_map_cache_tests`, 7 tests)

Host-mock extension `tests/miniport/host.rs` (purely additive, default
OFF): opt-in per-thread PA-aware `MmMapIoSpaceEx`/`MmUnmapIoSpace` model —
one stable buffer per PA, content survives unmap/remap like real hardware,
plus map/unmap call counters. No pre-existing test behavior changes.

1. `hit_avoids_remapping_and_reads_current_content` — miss maps once;
   hit performs no `MmMapIoSpaceEx`; reads see current content; PA-0 /
   misaligned guards preserved; no pool leak.
2. `walk_caches_mappings_not_walk_results` — crafted PD2→PD1→PD0→PT
   table: first walk = 4 misses / 1 hit / 4 real maps; warm walk = 0 map
   calls; PTE update through the cached mapping visible immediately.
3. `destroy_channel_invalidates_every_mapping` — destroy unmaps all 4
   cached pages, table empty, walk on reclaimed vaspace fails cleanly,
   re-created vaspace re-maps from scratch (no stale hits).
4. `reclaim_directory_invalidates_including_retained_path` — both the
   retained (key detached, DMAs alive) and full reclaim paths invalidate.
5. `teardown_and_free_unmaps_everything_before_free` — all cached pages
   unmapped before the manager block is freed; pool balance restored.
6. `eviction_unmaps_exactly_the_lru_entry` — 64-entry fill, touch entry
   0, 65th map evicts exactly the LRU entry (one unmap); invalidate
   empties; empty invalidate not counted.
7. `map_failure_returns_none_and_read_zero` — failed `MmMapIoSpaceEx`
   (host `fail_next_allocation`) → `None` / read 0, no entry inserted.

### Overhead reasoning [A] (no live measurement performed)

- Hot-path win: a warm walk performs 0 map/unmap pairs instead of up to
  5+1; each avoided `MmUnmapIoSpace` avoids a cross-core IPI TLB
  shootdown on Windows x64 [A — shootdown cost not measured live].
- Hot-path cost added: one linear scan of up to 64 entries per lookup
  (16 B/entry compare) + one tick update on hit [A — cycle cost not
  measured; bounded and allocation-free].
- Cold-path cost: full invalidation unmaps ≤64 pages per lifetime event
  (context destroy / vaspace reclaim / teardown) — these paths already
  perform GSP-RM round-trips, so the added cost is negligible [A].
- Live validation plan (blocked-needs-live): read
  `mm_map_calls_per_submit` via the perf-counter IOCTL before/after on a
  High-FPS title (Togges/Cyberpunk per roadmap §P6.3); expect ~4–6 →
  <0.1 once warm. Kill criteria per backlog family 3.

### Deliberately NOT done (factor 1)

- No VA→PA **result** MRU cache (roadmap §P6.3 "32-entry VA→PA MRU"):
  that caches walk *results* and needs `pt_dirty`-style invalidation on
  every PTE update — a separate, riskier factor; not attempted here.
- `install_private_root` (SetRootPageTable write path) left transient.
- No live measurement, no driver load, no device open.

---

## Factor 2 — Doorbell batching / submission coalescing (roadmap §P6.4)

Commit: `b3db9a4` — `wddm+nvidia: P6.2 doorbell batching planner + flush state machine (feature-gated, default OFF)`

### REA: where the doorbells are

Primary-channel doorbell writes (`bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0 /*0x00BB_0090*/, ch.work_submit_token)`) exist at five sites in `hw_exec.rs`; only two are per-submit hot-path sites on the batched path:

| Site | Function | Batched? |
|---|---|---|
| `submit_d3d_async` primary block | virtual D3D submit (deferred worker) | **yes** |
| `submit_async_ex` primary section | legacy submits + `submit_d3d_async` else-branch | **yes** (only ever armed around `submit_d3d_async`) |
| `submit_and_wait` | synchronous wait path | no (always rings — conservative) |
| `ensure_channel_live` | channel init | no (cold) |
| `ring_sibling_slice` / `publish_group_sync` | **sibling/producer** tokens (different channels) | no — batching is per-primary-channel only |

The deferred worker (`service_deferred_submissions`, dxgk.rs) processes
`d3d_q` slots one at a time; each virtual submit rang its own doorbell.
`dxgk_ddi_submit_command_virtual` itself never issues hardware work
directly when work exists — everything funnels through `d3d_q`.

### Design (wire protocol)

Pure planner in `nv-win-core` (`src/nvidia/src/scheduler/batch.rs`,
`#![forbid(unsafe_code)]`-clean):

- `BatchSlotInfo { kind, ch, lane, legacy }` + `batchable()` (virtual
  SUBMIT only — PREEMPT slots, legacy submits, unknown kinds are hard
  boundaries).
- `continues_batch(cur, next)` — the single predicate used for BOTH
  arming and flushing.
- `batch_run_len(get, available)` — run-length metric (tests/metrics).

Worker wiring (all behind `cargo feature "p6-doorbell-batching"`,
**default OFF** — the shipped default `.sys` compiles to the original
unconditional doorbell writes, byte-identical behavior):

1. **Arm** (one-slot lookahead): immediately before `submit_d3d_async`,
   set `ch.doorbell_suppress = 1` iff the next `d3d_q` slot continues the
   same `(ch, lane)` batch; **disarm to 0 immediately after the call**.
   Arm/disarm pairs sit inside the GSP-lifetime-guard section, so no
   other submit path (legacy direct issue, `submit_and_wait`) can ever
   observe a stale arm.
2. **Suppress** at the two hot-path doorbell sites
   (`HwChannel::doorbell_suppressed()`, always compiled + unit-tested):
   armed → skip the MMIO write, set `doorbell_pending` (AtomicBool,
   Release); disarmed → ring and clear pending. Stall/fence tracking,
   USERD GP_PUT publish, WFI semaphore release, `submitted_fence` stores
   all stay **per-item and unconditional** — the method stream is
   identical to the unbatched reference by construction.
3. **Flush**: `flush_all_doorbells` (64-channel pending scan, rings each
   pending channel with a nonzero token) runs (a) at the top of any loop
   iteration whose slot does not continue the previous consumed slot's
   batch (channel switch, preemption point, legacy item, corrupt slot),
   and (b) once after the loop (covers drain end, `Wait` breaks and
   defer/credit-stall retention breaks — defer only occurs on the
   primary-bound copy path, which is never armed).
4. **Hygiene**: `destroy_channel` clears arm + pending.

**Invariant (proven in sim):** a suppressed publish is always rung on its
own channel before any different-channel slot is processed, and always
before the worker returns. A ring covers every entry up to the current
PUT, so even a flush that races a concurrent set loses nothing (worst
case: one spurious extra ring; `doorbell_pending` is atomic for exactly
this reason).

### Tests (all [V])

- `nv-win-core scheduler::batch` (5 tests, run in gate step 4):
  `continues_batch` truth table; `batch_run_len` vs an independent naive
  reference **exhaustively** over all 1296 four-slot streams x 4 starts;
  bounds/empty; **reference-comparison sim** of the wire protocol vs the
  unbatched reference over boundary streams (channel switch, fence
  variation inside a batch, preemption points, legacy items, mid-run
  failures at every position, lane switch, mixed long stream) asserting
  identical method streams, the coverage invariant, and exact doorbell
  counts (1 per run + 1 per failure-cut flush vs 1 per item).
- `kernel-wddm hw_exec::p6_doorbell_batch_tests` (4 tests, run in default
  gate builds): arm/disarm semantics of `doorbell_suppressed`;
  `flush_doorbell` rings only when pending+token (host-mock BAR0 reads
  back the token at `0x00BB_0090`); `flush_all_doorbells` rings each
  pending channel once and clears token-less pendings; `destroy_channel`
  clears batch state.
- Feature build verified separately (not part of the 6/6 gate):
  `cargo build --release --features p6-doorbell-batching` and
  `cargo test ... --features p6-doorbell-batching` both green.

### Overhead reasoning [A] (no live measurement performed)

- Win when enabled: one doorbell MMIO write per same-channel run instead
  of one per item [A — MMIO write cost and GPU fetch behavior not
  measured live].
- Cost when enabled: one extra slot-metadata read per issue (lookahead)
  + a 64-channel pending scan per run boundary and per drain [A].
- Cost in DEFAULT builds: zero — all wiring is `cfg(feature)`-gated out;
  only the always-compiled helper/flush functions exist (never called).
- **Hardware semantics are [A] and were NOT verified offline**: that a
  single doorbell write after N USERD GP_PUT publishes fetches all N
  entries on GB202, and that no other fetch trigger exists. This is the
  exact reason the feature ships default OFF.

### Blocked-needs-live (evidence required to enable the feature)

1. AGENTS.md §2 pre-live review (independent agent, GO recorded in
   HANDOFF.md) for the feature-enabled build.
2. Disposable VFIO VM first: A/B doorbell counts (perf-counter IOCTL /
   klog) and fence-completion correctness under D3D12 load; watch for
   VIDEO_TDR_FAILURE.
3. Bare-metal A/B on Togges/Cyberpunk: FPS + 1% lows, zero TDRs, then
   flip the default only with user approval.

### Deliberately NOT done (factor 2)

- No default-ON enablement (hardware semantics unproven offline).
- No batching of sibling/producer doorbells (different channels).
- No batching of the legacy `submit_async` direct-issue path or
  `submit_and_wait` (conservative; legacy items are batch boundaries).
- No GPFIFO write-combining across items beyond doorbell coalescing
  ("write all entries in one pass" in the mission sense): the per-item
  staging/publication order is preserved exactly; only the doorbell
  write is coalesced. Full write-combining would require restructuring
  `submit_d3d_async`'s publication phase — not attempted offline.
- No live measurement, no driver load, no device open.

---

## Factor 3 — Debug/summary logs off the submit hot path (roadmap §P6.5)

Commit: `3a92424` — `wddm: P6.3 gate submit-path diagnostic klog records + paging summary behind the klog::perf rate-limit gate`

### Sites found (REA of both submit DDIs + deferred worker)

| Site | Fires | Action |
|---|---|---|
| `dxgk_ddi_submit_command` final `klog::record(b"Submit", ...)` (dxgk.rs) | **every legacy submit, unconditionally** (spinlock acquire + `KeQueryPerformanceCounter` + ~90 B ring formatting) | **gated behind `submit_log_sampled()`** (= `klog::perf::sample_gate()`) |
| `PG_INTERVAL.fetch_add` + `paging_summary()` in `dxgk_ddi_submit_command_virtual` | fetch_add on **every virtual submit**; summary every 1024 (up to ~25 klog records per summary) | **gated behind `paging_summary_due()`** = `klog::perf::enabled() && interval…` — disabled gate keeps a single relaxed load, no fetch_add, no summary |
| `klog::record(b"D3dNo20", ...)` (unusual prefix layout) | potentially per-submit for some apps [A] | **gated behind `submit_log_sampled()`** |
| `klog::record(b"SubOth", ...)` (unknown/D3D11/DWM layout) | potentially per-submit for D3D11/DWM workloads [A] | **gated behind `submit_log_sampled()`** |
| `klog::record(b"D3dBig", ...)` (h18 > 65000, abnormal) | rare/abnormal | left unconditional (error visibility) |
| `klog::record(b"PgSub", ...)` (paging snapshot rejection) | error path | left unconditional |
| worker `D3dNoCh`, hw_exec `D3dMiss/D3dRoot/D3dPage` | error paths (D3dMiss already key-rate-limited) | left unconditional |
| `pg_hit(21/22)` + other `PG_OBS` fetch_adds | paging-flag submits | left (counters, not logs; feed the summary) — documented |
| poller `HwCh/HwMmu/HwHung…` records | inside hang-detection branches, already once-per-hang gated | left (out of submit-DDI scope) |

### Mechanism (read-only use of `klog::perf` from c4a944b)

- `submit_log_sampled()` → `klog::perf::sample_gate()`: one relaxed load
  when the perf gate is disabled (admin IOCTL `IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL`),
  one sampled sequence step when enabled (default every 1000 invocations).
  Sampled logs keep diagnosability at 1/1000 submits instead of every
  submit — the roadmap's "selteneres Sampling" option.
- `paging_summary_due()` → `klog::perf::enabled() && fetch_add…`: when
  the admin disables perf counters, the virtual-submit hot path keeps
  only one relaxed load (no RMW, no summary). Default (enabled) behavior
  is unchanged for this site.
- No changes to `klog.rs` (perf module internals untouched, read-only
  use per mission constraints).

### Tests (all [V], `dxgk::p6_log_gating_tests`, 3 tests)

1. `submit_log_sampled_follows_perf_gate` — disabled: 64/64 false;
   enabled+every=1: 8/8 true; enabled+every=4: exactly 2 of 8.
2. `paging_summary_due_requires_perf_gate` — disabled: 2048/2048 false
   **and interval counter stays 0** (proves no fetch_add on the hot
   path); enabled: exactly 2 dues per 2048 calls, interval == 2048.
3. `legacy_submit_record_is_gated_off_when_perf_disabled` — drives the
   real `dxgk_ddi_submit_command` direct-issue path on a host-mock
   adapter: gate disabled → zero `Submit` klog lines; gate enabled +
   sample_every=1 → exactly one line. Proves both the suppression and
   the preserved diagnosability end-to-end.

### Overhead reasoning [A] (no live measurement performed)

- Legacy submit: removes a spinlock acquire + QPC read + ~90 B format
  from 999/1000 submits when the gate is enabled, and from all submits
  when disabled [A — cycle cost not measured live].
- Virtual submit: removes one shared-cacheline fetch_add per submit plus
  the periodic summary when the gate is disabled [A].
- Added cost when enabled: one extra `sample_gate()` sequence step per
  gated site per submit (shared SEQ atomic RMW) [A — contention not
  measured; same pattern as the existing P0.1 LatencyGuard sites].
- Live validation (blocked-needs-live): A/B submit CPU via the
  `submit_cpu_ns` perf counter with the gate on/off on a High-FPS title.

### Deliberately NOT done (factor 3)

- No compile-time removal feature (the perf gate already provides the
  runtime off-switch; a feature flag remains an option if the team wants
  hard removal).
- No gating of error-path records (D3dBig/PgSub/D3dNoCh/D3dMiss…) —
  error visibility preserved.
- No changes to `klog.rs` internals, `pg_hit` counters, or poller
  hang-path records.
- No live measurement, no driver load, no device open.

---

## Factor 4 — `state_lock` out of the fast submit path (roadmap §P6.1): BLOCKED-NEEDS-LIVE (documented, not attempted)

Commit: `80a8be0` — `docs: P6.4 state_lock submit-path analysis — refactor blocked-needs-live, evidence plan`

Mission rule applied: *"attempt it ONLY if you can prove safety with the
existing test suite + new race-oriented sim tests … otherwise document
precisely why it is blocked-needs-live and what evidence would be needed.
Do NOT ship an unproven lock refactor."* — **No code was changed for this
factor.** Offline simulation can demonstrate the *presence* of races,
never their *absence*; a lock removal on the adapter's central state lock
cannot be proven safe with a host-mock suite, so it was not attempted.

### What `state_lock` protects in the submit path (complete map, dxgk.rs @ `3a92424`)

50 acquisitions crate-wide; the submit-path ones:

| Site | Protects |
|---|---|
| legacy submit enqueue block (`lock_raise_to_dpc_perf`) | d3d_q producer serialization: read head/tail → `tracking[i].full()` → `reserve_gp_sequence` → `RecordSource::queue` (tracking + lane mutation) → `wddm_state.submit_command` → **slot write → tail publish** must be atomic vs. concurrent producers |
| legacy submit post-issue block | `records.end_issue` / `check_channel` + `retire_submissions` (record mutation + completion callback) |
| virtual submit `effective_gp` resolution | `wddm_state` context table read (`effective_gp`, `context_policy`) — mutated by create/destroy-context DDIs under the same lock |
| virtual submit enqueue block | `records.full()`, `slot_available`, `paging_batches.take_snapshot` (shared with BuildPagingBuffer), slot write, sequence reserve, `source.queue`, tail publish |
| worker reconcile (`reconcile_d3d_fifo`) | d3d_q + tracking + lanes consistency after reset bail-outs (bug 2472 R2) |
| worker per-item record read | `tracking[i].record(ticket)` withdrawn/primary flags — mutated by destroy_context/reset under the same lock |
| worker post-item block | `end_issue` / `check_channel` + `lane.queued` |
| worker per-lane retire | `retire_submissions` (records + `dxgk_cb_notify_interruption`) |
| `issue_record` (inside `begin_issue` closures in `submit_d3d_async`) | `records.begin_issue` — nested acquisition inside the hw submit call |

Lock hierarchy constraints (must be preserved by any redesign):
`state_lock` (raised to DISPATCH_LEVEL) → disp-channel spinlock;
`gsp_lock` (separate atomic spinlock) orders GSP session access;
`dispatch_mutex` excludes the deferred worker vs ResetEngine.

### Why this is not provable offline

1. **Producer/consumer ring semantics**: head/tail are atomics but slot
   contents are plain writes; correctness rests on the lock making
   read-tail → write-slot → publish-tail atomic against *concurrent
   producers*. dxgkrnl's actual concurrency contract (which DDIs may run
   concurrently, at which IRQL, with what ordering) is [A] offline — a
   sim can only test our model of that contract, not the contract.
2. **Destroy/reset races**: `tracking` records and the `wddm_state`
   context table are mutated by destroy-context/reset paths under the
   same lock; submit-path lock-free reads would need RCU-style snapshot
   machinery whose grace-period guarantees depend on real Windows
   threading [A].
3. **Incident history**: bug 2472 (pinned FIFO head, reset interplay)
   and the stage-1 0x10E bugcheck both live in exactly this area; both
   were root-caused from live dumps. Changing the locking here without
   live dump evidence repeats that risk pattern.
4. **No measured problem yet**: the P0.1 `state_lock_wait_ns` counter is
   already wired at the named submit sites — whether lock *wait time*
   (not acquisition cost) is a significant fraction of `submit_cpu_ns`
   is unmeasured [A]. Removing a lock whose wait time is ~0 wins nothing.

### Evidence required before any attempt (precise plan)

1. **Live measurement first**: read `state_lock_wait_ns` vs
   `submit_cpu_ns` via the perf-counter IOCTL on a High-FPS title
   (Togges/Cyberpunk). If wait time is not significant, stop — no
   refactor needed.
2. **Contract pin [REA]**: which submit-related DDIs dxgkrnl may invoke
   concurrently and at which IRQL (WDK docs + dxgkrnl REA), recorded in
   `docs/WDK_COMPAT.md`.
3. **Designed replacement**, reviewed by the independent pre-live review
   agent (AGENTS.md §2): per-channel MPSC ring with CAS tail claim for
   the producer side; RCU/snapshot metadata for `wddm_state` reads;
   per-lane record ownership transfer; explicit lock-hierarchy
   preservation table.
4. **Race-oriented sim tests as a necessary-but-not-sufficient gate**:
   multithreaded host-mock harness driving concurrent
   submit/destroy/reset/preempt interleavings, asserting d3d_q
   invariants (head/tail distance ≤ DISPATCH_SLOTS, no lost slots, pool
   balance) — recommended as future groundwork; deliberately NOT added
   to the gate in this session because timing-dependent tests can be
   flaky in CI and cannot prove absence of races anyway.
5. **Live stress**: VFIO VM stress (submit/destroy/reset/preempt
   hammers) with KDNET dumps, then bare-metal only with user approval
   and rollback nets per `docs/PRE_LIVE_CHECKLIST.md`.

### What was done instead (offline-safe, landed in factors 1–3)

The hot-path costs *around* the lock were reduced without touching the
locking: persistent mapping cache (factor 1), feature-gated doorbell
coalescing (factor 2), sampled diagnostic logs + gated paging summary
(factor 3). `state_lock_wait_ns` remains the measurement instrument for
a future evidence-based attempt.

---

## Factor 5 — perf/backlog.md refresh (additive, history kept)

Commit: `8cc6039` — `docs: perf/backlog.md status update — landed items + P6 session results (additive)`

- Added a "Status update 2026-12-19" section at the top: landed-items
  table (P0.1 `c4a944b`, P1a `9f3d7e2`, P2 `c5c9bfa`/`c10e291`/`e6bd940`,
  P7.1 `46d8ee2`, A4 `7094e29`, F-1 `b6fd44c`, O-1 `4391f2d`,
  disp-alloc `f81e6f7` — all SHAs verified against git log) plus the four
  P6 factor commits, and a family-status table.
- All five original families kept **verbatim** below, each with an added
  `**Status 2026-12-19:**` marker (F1 open, F2 landed via P1a, F3 landed
  offline via P6.1, F4 open, F5 partial). No history deleted.
- Verified while updating: the artificial 100 µs dispatch delay cited in
  family 2 no longer exists in the poller code (P1a landed); family 3's
  "GPFIFO page map per submit" phrasing was corrected in the status
  marker (the real per-submit maps are page-table + pushbuffer source
  pages; GPFIFO/USERD/sem are permanent `DmaAllocation` CPU VAs).

---

## Session summary (final)

Base `5144059` → head `8cc6039` (+ final notes commit), 5 factor commits,
one factor per commit, gate 6/6 before every commit, `largest_stack`
968 B and `simd_instructions` 0 on every code commit, nothing pushed.

| Factor | Commit | Result |
|---|---|---|
| 1 Persistent mapping cache | `f4644fc` | landed offline + 7 host-mock tests; live A/B pending |
| 2 Doorbell batching | `b3db9a4` | planner + sim reference comparison landed; wiring feature-gated **default OFF** (hardware semantics [A]); 5 nv-win-core + 4 host-mock tests |
| 3 Log gating | `3a92424` | landed; 3 tests incl. DDI-level integration |
| 4 state_lock refactor | `80a8be0` | **not attempted** — blocked-needs-live, precise evidence plan documented |
| 5 backlog refresh | `8cc6039` | additive update, history kept |

New tests total: 7 (map cache) + 5 (batch planner/sim) + 4 (doorbell
arm/flush) + 3 (log gating) = **19 new offline tests**, all running in
the default 6/6 gate. Constraints respected: no host actions, no
driver load, no GPU/PCI access, no device-handle opens, no push; forbidden
files untouched (stage_gsp_firmware.py, packaging/inf, scheduler/reset/
CollectDbgInfo, rmapi/capabilities.rs, disp_channel.rs, present path,
klog.rs perf internals, tools/perf/read_live_state.py).
