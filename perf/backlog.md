# nvdriver-windows Optimization Backlog (Active Beam)

Ranked by expected end-to-end FPS impact on the RTX 5090 WDDM gaming suite. Each family targets a named kernel counter and has explicit kill criteria.

---

## Status update 2026-12-19 — P6 hot-path session (read this first)

Additive update; all original families are kept below unchanged with a
`**Status:**` marker. Full design/test evidence per P6 factor:
`target/agent-notes/perf-p6.md`. All P6 work is **offline only** — no
live/VM/hardware run was performed; live-measurement items are marked
blocked-needs-live.

### Landed since this backlog was written (history)

| Item | Commit | Note |
|---|---|---|
| P0.1 rate-limited klog perf counters + admin read/control IOCTLs | `c4a944b` | measurement infrastructure for every counter below |
| P1a KEVENT poller wakeup (event-driven idle wait) | `9f3d7e2` | Family 2 landed; the artificial 100 µs dispatch delay is gone from the poller |
| P2 live clocks/telemetry (codecs + TTL cache + snapshot v2) | `c5c9bfa` `c10e291` `e6bd940` | GPCCLK/MCLK/P-State/Temp live via QueryAdapterInfo; power opt-in |
| P7.1 present honesty (stop advertising SupportContextlessPresent) | `46d8ee2` | cap/impl mismatch fix (0x10E lesson) |
| Stage-1 0x10E review follow-ups A4 / F-1 / O-1 | `7094e29` `b6fd44c` `4391f2d` | identity-aware paging caps; GSP stop on clean-fail; 0xC01E0102 pin |
| Display channel alloc parent hierarchy fix | `f81e6f7` | NvDisplay 0xca70 allocated under device first |
| **P6.1 persistent PA→kernel-VA mapping cache** | `f4644fc` | **Family 3 landed offline** — 64-entry cache in `HwExecManager`, full invalidation on destroy/reclaim/teardown; 7 host-mock tests; live `mm_map_calls_per_submit` A/B still pending |
| **P6.2 doorbell batching planner + flush state machine** | `b3db9a4` | feature `p6-doorbell-batching` **default OFF** (GB202 doorbell-fetch semantics [A] offline); planner + sim reference comparison landed; enablement needs the live evidence plan in perf-p6.md |
| **P6.3 submit-path log gating** | `3a92424` | per-submit `Submit` klog record + `D3dNo20`/`SubOth` sampled via `klog::perf::sample_gate()`; `PG_INTERVAL`/`paging_summary()` gated behind `klog::perf::enabled()` |
| **P6.4 state_lock refactor** | `80a8be0` | **blocked-needs-live, deliberately NOT attempted** — full protection map + evidence plan in perf-p6.md |

### Family status at a glance

| Family | Status 2026-12-19 |
|---|---|
| 1 TLB/L2 flush elimination | OPEN (roadmap P3; needs REA + live MMU-fault watch) |
| 2 100 µs delay + KEVENT wakeup | LANDED (`9f3d7e2`; delay gone, event-driven idle wait) |
| 3 Page-walk & mapping cache | LANDED offline (`f4644fc`); live A/B blocked-needs-live |
| 4 MSI-X interrupt completion | OPEN (roadmap P1b; 0x119 risk) |
| 5 Cross-adapter / state_lock | PARTIAL — log gating landed (`3a92424`); state_lock refactor blocked-needs-live (`80a8be0`) |

---

## Original families (history — kept verbatim, status markers added)

## Family 1: Eliminate Redundant GPU MMU TLB + L2 Flushes (`flush_tlb_gb202`)
> **Status 2026-12-19:** OPEN. `flush_tlb_gb202` is still called per submit; no `pt_dirty` tracking exists yet. Roadmap P3 (PDB/range-specific flush) requires REA + live MMU-fault watch.

- **Bottleneck:** `dxgk_ddi_submit_command_virtual` (`dxgk.rs:5302`) and `submit_d3d_async` (`hw_exec.rs:2800`) call `flush_tlb_gb202()` unconditionally on **every single submission**. Each call performs synchronous BAR0 MMIO spin-waits and invalidates the GPU MMU TLB + L2 cache, thrashing texture/shader caches and stalling the GPU pipeline even when zero page tables changed.
- **Target counter:** `tlb_flushes_per_sec` (currently `1:1` with submits; target `< 1%` — only flush when `pt_dirty` was set by `UPDATE_PAGE_TABLE`, `map_gr_va_at`, or `bind_vaspace_live`).
- **Expected gain:** +15% to +60% FPS on draw-heavy frames (Togges, Heaven, Goose).
- **Kill criteria:** Reject if `avg FPS` gain `< 3%` across all 3 standard cases or any GPU MMU fault occurs.

## Family 2: Eliminate Artificial `100 µs` Queue Delay + `KEVENT` Immediate Poller Wakeup
> **Status 2026-12-19:** LANDED via P1a `9f3d7e2` — the poller now uses a bounded spin + KEVENT idle wait; the artificial 100 µs dispatch delay no longer exists in the code. Live 1%-low A/B still pending.

- **Bottleneck:**
  1. `hw_completion_poller` (`dxgk.rs:3907`) artificially refuses to dispatch any `d3d_q` item until `now_us - item.enqueued_us >= 100` µs!
  2. When idle past the 20 ms burst window, `hw_completion_poller` sleeps via `KeDelayExecutionThread` (Windows default 15.6 ms timer tick!) instead of waking immediately on a `KEVENT` signaled by `dxgk_ddi_submit_command_virtual`.
- **Target counter:** `q_dispatch_delay_us` (currently `>= 100 µs` + up to `15,600 µs` wakeup jitter; target `< 5 µs`).
- **Expected gain:** +10% to +40% FPS and dramatically tighter 1% lows.
- **Kill criteria:** Reject if UMD ring-write race appears (0 faults required) or gain `< 3%`.

## Family 3: Page-Walk & GPFIFO Mapping Cache (Eliminate `MmMapIoSpaceEx` IPI Shootdowns)
> **Status 2026-12-19:** LANDED OFFLINE via P6.1 `f4644fc` — persistent 64-entry PA→kernel-VA cache (mappings cached, never walk results; read-only consumers; full invalidation on `destroy_channel`/`reclaim_directory`/`teardown_and_free`). Note: the actual per-submit maps were page-table pages + pushbuffer source pages (GPFIFO/USERD/sem pages are `DmaAllocation`s with permanent CPU VAs). `MM_MAP_CALLS_TOTAL` now counts real map calls only, so `mm_map_calls_per_submit` measures the effect live. Live A/B on Togges/Cyberpunk blocked-needs-live.

- **Bottleneck:** On **every single D3D submission**, `read_d3d_gpfifo` -> `walk_va_to_pa` calls `MmMapIoSpaceEx` + `MmUnmapIoSpace` for PD4/PD3/PD2/PD1/PD0/PT + the GPFIFO page itself (up to 6 map/unmap pairs per submit!). On Windows x64, `MmUnmapIoSpace` triggers cross-core IPI TLB shootdowns across all vCPUs!
- **Target counter:** `mm_map_calls_per_submit` (currently 4–6; target `< 0.05` via an MRU 16-entry `(va_page -> pa, mapped_va)` cache invalidated on `pt_dirty`, plus persistent mapping of active GPFIFO ring pages).
- **Expected gain:** +20% to +100% FPS on CPU/submit-bound games (Goose, Togges, Heaven).
- **Kill criteria:** Reject if stack frame exceeds 1024 B, VA teardown leaks, or gain `< 5%`.

## Family 4: Direct Hardware Interrupt Completion (`DxgkDdiInterruptRoutine` MSI-X) & Lockless Fast-Path
> **Status 2026-12-19:** OPEN (roadmap P1b). Poller + P1a KEVENT wakeup remain the completion mechanism; MSI-X/NON_STALL_INTERRUPT not attempted (0x119 risk).

- **Bottleneck:** GPU completions are currently discovered by a background polling thread (`hw_completion_poller`) instead of `DxgkDdiInterruptRoutine` notifying `DxgkCbNotifyInterrupt(DMA_COMPLETED)` directly at DIRQL on the GPU's `NON_STALL_INTERRUPT` (`0x2001_0008`). Also `dxgk_ddi_submit_command` (Node 2 paging) blocks synchronously up to `5,000 µs`.
- **Target counter:** `fence_notify_latency_us` and `dxgk_submit_cpu_us`.
- **Expected gain:** +10% to +35% FPS and tighter frame pacing (1% low).
- **Kill criteria:** Reject if DIRQL race/deadlock occurs or gain `< 8%` (structural change bar).

## Family 5: Cross-Adapter Blit / Memory Segment & Cacheability Optimization
> **Status 2026-12-19:** PARTIAL. Submit-path diagnostic log gating landed (P6.3 `3a92424`); doorbell coalescing planner landed feature-gated default-OFF (P6.2 `b3db9a4`); the `state_lock` removal was analyzed and deliberately NOT attempted — blocked-needs-live with a precise evidence plan (P6.4 `80a8be0`, see `target/agent-notes/perf-p6.md`).

- **Bottleneck:** In KVM/VFIO cross-adapter setups (RTX 5090 → VirtIO GPU DOD), DWM reads cross-adapter swapchain surfaces from Segment 2 (SysMem). Optimizing Segment 2 cacheability (`Cached` vs `WriteCombined`), allocation alignment, `DxgkDdiBuildPagingBuffer` `TRANSFER_VIRTUAL` batching, and removing unnecessary `state_lock` acquisitions in `submit_command_virtual` reduces frame-present wall time.
- **Target counter:** `present_copy_ms` / `MsBetweenPresents` on Togges and Unigine Heaven.
- **Expected gain:** +20% to +100% on cross-adapter-bound workloads (Togges, Heaven).
- **Kill criteria:** Reject if visual corruption or VidMm errors occur, or gain `< 5%`.
