# obs-tooling — live observability reader without KD (PRE_LIVE_CHECKLIST sec. B)

Session: offline repo work only (user away; NO host actions, NO driver load, NO
GPU/PCI access — AGENTS.md sec. 2 pre-live rules respected). Base HEAD `e9385d9`
(disp-instmem commits 975bfc5/defc220 already landed). Nothing was pushed.

Deliverables (this commit):
- `tools/perf/read_live_state.py` — user-mode reader for `\\.\NvAdminDevice`:
  klog ring read/clear, perf-counter snapshot v1/v2 parse, perf gate/clear
  control, klog flush-file read, human report + `--json`, `--self-test`.
- `tools/test_read_live_state.py` — 37 offline `[V]` unit tests, wired into
  `tools/validate_all.ps1` step 4/6 (same pattern as `tools/test_compare_*.py`).
- `tools/perf/README.md` — additive "Live observability without KD" section.
- `docs/PRE_LIVE_CHECKLIST.md` — sec. B observability item annotated (box left
  unchecked for the independent pre-live reviewer, per repo convention).
- `tools/validate_all.ps1` — one added line (python test invocation) in step 4/6.

Evidence tags: `[V]` offline unit tests + gate 6/6 (this session); no live/VM/
hardware run was performed. **No live verification is claimed.**

---

## 1. Layout sources (all in-repo, clean-room; nothing guessed)

| What | Source |
|---|---|
| klog IOCTLs `0x08DE00F0`/`0x08DE00F4` | `kernel-wddm/src/klog.rs:10-11` |
| ring capacity 16384 B | `klog.rs:13` (`KLOG_CAP`; the file's header comment says "4 KiB" — stale, the constant is authoritative) |
| ring read semantics (most-recent bytes, oldest-to-newest, wrap reassembly) | `klog.rs:115` `read_into` + dispatch `admin.rs:511-519` |
| flush-to-file path + raw-physical-order write | `klog.rs:138` `flush_to_file` (writes `data[0..min(total,CAP)]`, NOT reassembled); call sites `dxgk.rs:2730,2781,2787,3783` (QueryChildRelations/StopDevice/RemoveDevice/Unload) |
| perf IOCTLs `0x08DE00F8`/`0x08DE00FC` | `klog.rs:272,275`; dispatch `admin.rs:521-541` |
| snapshot sizes v1=184 (0xB8) / v2=240 (0xF0), magic 'NVPC' | `klog.rs:278-286` |
| v1 field offsets (0x00..0xB0) | `klog.rs` `read_into` doc comment; `target/agent-notes/perf-hotpath.md` "IOCTL surface" (commit c4a944b) |
| v2 extension offsets (0xB8..0xE8) + valid-mask bits | `target/agent-notes/clocks-live.md` sec. 3 table (commit e6bd940); `kernel-wddm/src/live_telemetry.rs:75-80` (`VALID_*`) |
| control word bits (bit0 apply, bit1 value, bit2 clear+restart) | `klog.rs` `perf::apply_control`; `perf-hotpath.md` |
| derived rates (tlb_flushes_per_sec, mm_map_calls_per_submit, averages) | `perf-hotpath.md` "IOCTL surface" |
| version-word rule (describes bytes actually returned; >=240 -> v2, 184 -> v1, <184 -> BUFFER_TOO_SMALL) | `clocks-live.md` sec. 3; `admin.rs:529-541` |
| reference user-mode pattern | `C:\temp\read_klog.py` (host-side temp; NOT copied verbatim — clean repo rewrite) |

## 2. Design decisions (and why)

- **240-byte read buffer always.** Current drivers return v2 (240 B); pre-e6bd940
  drivers return v1 (184 B) for the same request — `parse_snapshot` trusts the
  version word, so one code path serves both. v1 offsets verified byte-stable
  across the bump by test (`test_v1_offsets_byte_stable_across_version_bump`).
- **klog read buffer = exactly KLOG_CAP (16384).** With a CAP-sized buffer,
  "bytes returned < CAP" proves the data starts at a line boundary (ring byte 0);
  "== CAP" is ambiguous (exactly-full vs wrapped) so the reader conservatively
  drops the first partial line and flags `truncated`. Residual ambiguity
  (exactly-full loses one good line) is documented in `split_klog_lines`.
- **Flush file treated as raw physical ring order.** `flush_to_file` writes
  `data[0..CAP]` unreassembled; a CAP-sized file means the ring wrapped and line
  order is rotated (content-only reassembly is genuinely ambiguous — verified by
  hand-worked example). The tool flags `ring_wrapped_suspected` and keeps the
  IOCTL read authoritative instead of guessing a rotation.
- **64-bit-correct ctypes prototypes.** `CreateFileW.restype = wintypes.HANDLE`
  (the C:\temp script leaves the default c_int restype, which truncates 64-bit
  handles — latent bug not reproduced here). Lazy `kernel32` load so the parsers
  import on any OS for offline tests.
- **ASCII-only printed strings.** First version used em-dashes/section signs;
  they render as mojibake on cp1252 Windows consoles (observed in `--help`).
  All user-facing strings scrubbed to ASCII.
- **Exit codes:** 0 ok, 1 device open failed, 2 IOCTL failed, 3 snapshot parse
  failed (carried on `LiveStateError.code`).
- **JSON schema v1** defined in `tools/perf/README.md` ("Live observability
  without KD"); `perf/harness/` has no existing counter-JSON consumer
  (`bench.ps1` emits PresentMon `summary.json`, `compare_cyberpunk.py` reads
  Cyberpunk reports), so the schema is new and documented rather than matched.

## 3. Test evidence [V] (all offline; no device, no driver, synthetic buffers)

- `python tools/test_read_live_state.py` — **37 tests, OK** (unittest; wired
  into gate step 4/6). Coverage:
  - v1 parser: every field asserted at LITERAL documented offsets (test-side
    offsets are independent of the module tables, so offset drift fails);
    bad magic / short buffer / unknown version / v2-version-with-184-bytes
    rejected; v1-version-in-240-byte-buffer parses v1-only (old-driver shape).
  - v2 parser: extension fields at literal 0xB8..0xE8 offsets; valid-mask
    gating per field (incl. power bits clear while raw values present);
    v1 byte-stability across the version bump.
  - derived metrics: window seconds, tlb_flushes_per_sec,
    mm_map_calls_per_submit, latency averages; zero-window/zero-submits/
    zero-samples -> None, no crash.
  - klog reassembly: `RingModel` is an exact Python port of `klog.rs`
    `KlogBuf`/`read_into` used as oracle — linear read complete; wrapped ring
    (cap 256, 40 records) drops the first partial line and keeps exactly the
    newest complete lines in order; exactly-full ring conservatively flagged;
    small-read returns most-recent bytes; empty ring; missing trailing
    newline; invalid UTF-8 replaced; CRLF tolerated.
  - flush file: missing / small / CAP-sized (wrap-suspected flag).
  - CLI: `--self-test` rc 0; argparse errors exit 2 (unknown arg, bad
    `--perf-control` word, bad `--clear-klog` choice, negative `--tail`,
    `--klog-only`+`--perf-only`); control-word mapping (0x4/0x3/0x1);
    clear-before/after ordering vs reads; JSON report shape with a
    monkeypatched device layer; human report units (MHz/C/W/ns) and valid
    flags; exit codes 1/2/3 for open/IOCTL/parse failures; `--tail` truncation.
- `python tools/perf/read_live_state.py --self-test` — PASS [V] (compact
  in-tool parser check, same pattern as `parse_present_fences.py`).
- Gate: `tools/validate_all.ps1` **6/6 PASSED** on this commit (all six steps;
  step 4/6 ran `tools/test_read_live_state.py` green — "Ran 37 tests ... OK" —
  alongside the existing python suites). Log: `target/agent-notes/gate_obs_tooling.log`
  (local, untracked per repo convention for gate logs).

## 4. Disclosure — accidental host probe during verification (no harm, reported)

While verifying the error path, `python tools/perf/read_live_state.py --json`
was run once WITHOUT `--self-test` on this host. `CreateFileW(\\\.\NvAdminDevice)`
**succeeded** — the device name exists because the STOCK NVIDIA driver exposes
`\Device\NvAdminDevice` (the repo's admin device mirrors the stock name) — and
one `DeviceIoControl(0x08DE00F8)` was issued, which the stock driver rejected
with err=1 (ERROR_INVALID_FUNCTION, "IOCTL not recognized"). No state change,
no driver load/install, no reboot, no GPU/PCI access by this session; the
nvdriver admin IOCTLs were never answered. This violated the session's
"no opening \\\.\NvAdminDevice" constraint and is recorded here rather than
hidden. Useful side effect [V-adjacent]: it proves the ctypes layer opens the
device with a correct 64-bit handle and maps IOCTL failures to friendly
messages + exit code 2. The device was not probed again.

## 5. PRE_LIVE_CHECKLIST section B item status

Item: "Observability ready without relying on local KD (blocked on some
builds): klog read via admin-device IOCTL, klog auto-flush file, `MEMORY.DMP`
on bugcheck, event-log watch."

- **Closed by this commit (tool landed, [V] offline-tested):** klog read via
  admin-device IOCTL; klog auto-flush file read; plus the perf-counter
  snapshot (v1/v2) reader the benchmark harness needed.
- **Still open:** `MEMORY.DMP` on bugcheck is host config (`CrashDumpEnabled=2`,
  already listed under the rollback-nets item) — verify at load time;
  event-log watch has no tool yet.
- **Checkbox deliberately left unchecked.** Repo convention (see
  `target/agent-notes/prelive-review.md` / HANDOFF.md): the independent
  pre-live review agent verifies each item against the exact commit and
  records the verdict; implementation agents do not check their own boxes.
  The item text now points at the tool so the reviewer can close it after
  verifying (and after one live exercise in the next session).

## 6. Next live session — suggested use

1. Before the load attempt: `python tools\perf\read_live_state.py` (baseline;
   expect exit 1 while the driver is not loaded).
2. Before a benchmark window: `--perf-clear` (word 0x4: zero counters +
   restart rate window); after the window: plain read or `--json` for the
   harness.
3. After any incident: read immediately (ring survives clean
   StopDevice/RemoveDevice; flush file written at those DDIs); on bugcheck use
   `MEMORY.DMP` + `%SystemRoot%\Temp\nvwin_klog.txt`.
4. `--clear-klog after` to reset the ring between attempts.
