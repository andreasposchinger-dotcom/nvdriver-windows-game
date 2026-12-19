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

Commit: `<sha1>` — `wddm: P6.1 persistent PA→kernel-VA mapping cache for the submit page walk + staging`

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
