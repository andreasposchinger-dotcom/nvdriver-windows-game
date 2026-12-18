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
