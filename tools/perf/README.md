# tools/perf — offline performance-measurement harness (skeleton)

Pure offline scripts for the nvdriver-windows gaming-performance workstreams
(see `target/agent-notes/perf-plan.md` and `target/agent-notes/live-test-plan.md`).
**Nothing in this directory accesses hardware, installs drivers, or changes
system state when run as-is.** The capture script is a *template* intended to be
run later **inside the disposable test environment** (Tier-A VFIO VM or the
approved Tier-B bare-metal window) during live-test-plan stages 2–4.

Evidence tags per AGENTS.md: results produced by these scripts during a real
test run must be tagged `[H]` (bare metal) or "VFIO VM run" in notes/reports;
self-test output produced offline is `[V]`. Never claim live verification that
was not actually run.

## Files

| File | Purpose |
|---|---|
| `capture_frame_latency.ps1` | Bounded stage runner: records stage metadata (UTC time, repo commit, `.sys` SHA-256), optionally wraps a workload command with a hard timeout, optionally captures an ETW `Microsoft-Windows-DxgKrnl` trace, and appends one JSON line per stage to a stage log. |
| `parse_present_fences.py` | Stdlib-only parser for present/flip fence timing records (JSONL or CSV). Computes frame count, mean/p50/p95/p99 frame time, FPS, and flip-completion latency stats. Has `--self-test` (offline `[V]`). |
| `read_live_state.py` | User-mode live-state reader for the next live session: klog ring + perf-counter snapshot (v1/v2) + klog flush file via `\\.\NvAdminDevice` IOCTLs — no kernel debugger needed. Has `--self-test` (offline `[V]`); unit tests in `tools/test_read_live_state.py` (gate step 4/6). See "Live observability without KD" below. |
| `README.md` | This file: stage-gate logging conventions. |

## Stage-gate logging conventions (live-test-plan stages 0–4)

1. **One JSON line per stage attempt**, appended to a log file (default
   `stage-log.jsonl` next to the capture output). Required fields:
   `utc`, `tier` (`A`/`B`), `stage` (`0`..`4`, `3a`..`3d`), `commit`,
   `sys_sha256`, `workload`, `timeout_s`, `exit_code`, `result`
   (`pass`/`fail`/`timeout`/`bugcheck`), `notes`.
2. **Before any stage that loads the driver:** update `HANDOFF.md` with the
   exact commit SHA and `.sys` SHA-256 (AGENTS.md §2). The capture script
   prints both so they can be pasted.
3. **Stop conditions** (any bugcheck/TDR/timeout): capture the dump
   (`%SystemRoot%\MEMORY.DMP` or minidump) and the WinDbg/KDNET trace **first**,
   record `result: "bugcheck"`/`"timeout"` in the stage log, then stop. No hot
   PnP rebind, no forced PCI reset; cold power cycle only as the user's decision.
4. **Frame-latency records** for `parse_present_fences.py`: one record per
   presented frame with fields `frame` (int), `present_ms` (float, ms),
   `flip_ms` (float, ms, optional — flip/scanout completion), `fence` (int,
   optional). JSONL (one object per line) or CSV with a header row are both
   accepted. Producers can be: an ETW DxgKrnl present trace converted to
   records, a PresentMon CSV export, or the driver's own `klog` present records
   (WS-1) exported post-run.
5. **Compare like-for-like** (parity.md clocks protocol): hold clocks, power
   limits, resolution, and workload settings identical between the stock
   NVIDIA baseline and the port; record ambient temperature and driver
   versions in `notes`. Treat the port's own synthetic telemetry as
   unobserved until WS-2 lands.

## Live observability without KD

`read_live_state.py` closes the klog/flush-file part of `docs/PRE_LIVE_CHECKLIST.md`
section B ("Observability ready without relying on local KD" — local KD is blocked
on this Windows build, proven 2026-12-18). Run it **inside the test environment,
elevated, while `nvdriver_wddm.sys` is loaded** — before a load attempt (baseline),
during a benchmark window, and immediately after any incident (the ring survives a
clean StopDevice/RemoveDevice; on a bugcheck use `MEMORY.DMP` + the flush file).

What it reads (all METHOD_BUFFERED, admin device `\\.\NvAdminDevice`):

| Source | IOCTL / path | Returns |
|---|---|---|
| klog ring | `IOCTL_NV_ADMIN_READ_KLOG = 0x08DE00F0` | Most recent ring bytes, oldest-to-newest (kernel-reassembled; 16 KiB cap, `klog.rs:13`). A full-buffer read means the ring wrapped: oldest lines are lost and the first partial line is dropped + flagged. |
| klog clear | `IOCTL_NV_ADMIN_CLEAR_KLOG = 0x08DE00F4` | Resets the ring (`--clear-klog before/after`). |
| perf snapshot | `IOCTL_NV_ADMIN_READ_PERFCOUNTERS = 0x08DE00F8` | Fixed LE snapshot. Buffer >= 240 B -> **v2** (240 B); 184 B -> **v1**; < 184 B -> `STATUS_BUFFER_TOO_SMALL`. The tool always passes 240 B, so old drivers answer v1 (184 B) and current drivers v2 — both parse via the version word at +0x04. |
| perf control | `IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL = 0x08DE00FC` | Input u32: bit0 apply-enable, bit1 enable value, bit2 clear counters + restart rate window. `--perf-clear` (word 0x4) BEFORE a benchmark run, read after. |
| klog flush file | `%SystemRoot%\Temp\nvwin_klog.txt` | `klog.rs flush_to_file` output (written at QueryChildRelations/StopDevice/RemoveDevice/Unload). Raw ring bytes in *physical* order — if the file is exactly 16 KiB the ring had wrapped and line order is rotated; the tool flags this and the IOCTL read stays authoritative. |

Snapshot layout (all little-endian; sources: `klog.rs` `read_into` doc comment,
`target/agent-notes/perf-hotpath.md`, `target/agent-notes/clocks-live.md` sec. 3):

- **v1 block (184 B, byte-stable across the v2 bump):** magic `'NVPC'` @0x00,
  version @0x04, enabled @0x08, sample_every @0x0C, window_start_100ns @0x10,
  read_time_100ns @0x18, qpc_frequency @0x20, submits_total @0x28,
  mm_map_calls_total @0x30, vblank_wait_count @0x38, tlb_flushes_total @0x40,
  then 7 latency total/samples u64 pairs @0x48..0xB0 (submit_cpu_ns,
  state_lock_wait_ns, flush_tlb_ns, enqueue_to_dispatch_us,
  doorbell_to_complete_us, notify_latency_us, present_to_flip_complete_us).
- **v2 extension (appended @0xB8..0xF0):** telemetry_valid_mask @0xB8
  (bit0 GPCCLK, bit1 MCLK, bit2 PState, bit3 Temp, bit4 PowerMW, bit5
  PowerCapMW), gpc_mhz @0xBC, mem_mhz @0xC0, pstate @0xC4, temp_deci_c @0xC8
  (0.1 C), reserved @0xCC, power_mw @0xD0, power_cap_mw @0xD8,
  last_refresh_100ns @0xE0, refresh_failures @0xE8. **Check the valid bit
  before using a field** — fields are zero with the bit clear when never
  published; power bits stay clear until the opt-in `EnableLivePowerTelemetry`
  setting is on (default OFF).
- **Derived reader-side:** window_seconds = (read_time - window_start)/10^7;
  tlb_flushes_per_sec = tlb_flushes_total / window_seconds;
  mm_map_calls_per_submit = mm_map_calls_total / submits_total;
  latency avg = total / samples.

Usage:

```powershell
python tools\perf\read_live_state.py                  # human-readable timed report
python tools\perf\read_live_state.py --json           # machine-readable (harness)
python tools\perf\read_live_state.py --perf-clear     # zero counters + restart window (before a run)
python tools\perf\read_live_state.py --clear-klog after --tail 200
python tools\perf\read_live_state.py --self-test      # offline [V] parser check
```

Exit codes: 0 ok, 1 device open failed, 2 IOCTL failed, 3 snapshot parse failed.

`--json` schema (version 1, for `perf/harness/` consumers): top-level `schema`,
`tool`, `utc`, `device`, `perf` (null when `--klog-only`), `klog` (null when
`--perf-only`), `klog_file`. `perf` carries the raw snapshot fields by their
layout names plus `latency` (`{total, samples}` per counter), `derived`
(`window_seconds`, `tlb_flushes_per_sec`, `mm_map_calls_per_submit`,
`latency_avg`), and `telemetry` (raw fields + `valid_mask` + per-field `valid`
booleans). `klog` carries `bytes`, `truncated`, `dropped_first_partial`,
`lines`; `klog_file` carries `path`, `present`, `bytes`,
`ring_wrapped_suspected`, `lines`. `--tail N` truncates the `lines` arrays.

Evidence: output from a real run is `[H]`/VFIO-VM evidence; `--self-test` and
`tools/test_read_live_state.py` output is offline `[V]`. The tool only reads
state (plus the clear/control IOCTLs you explicitly pass); it installs nothing
and changes no host configuration.

## Usage (inside the test environment, elevated)

```powershell
# Stage 2 example: run vkcube bounded to 120 s, with DxgKrnl ETW capture:
powershell -NoProfile -ExecutionPolicy Bypass -File tools\perf\capture_frame_latency.ps1 `
  -Tier A -Stage 2 -Workload "C:\vk\vkcube.exe" -TimeoutSeconds 120 `
  -EtwProvider "Microsoft-Windows-DxgKrnl" -OutDir .\perf-out

# Parse present/flip records afterwards (any machine, offline):
python tools\perf\parse_present_fences.py .\perf-out\presents.jsonl
python tools\perf\parse_present_fences.py --self-test   # offline [V] check
```

The ETW trace is written as `.etl`; convert it to present records with your
preferred tooling (e.g. `tracerpt`/WPA export or PresentMon) before parsing.
The parser itself never touches ETW or the driver.
