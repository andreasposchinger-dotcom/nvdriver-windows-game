#!/usr/bin/env python3
"""Live-state reader for nvdriver_wddm.sys - observability WITHOUT a kernel debugger.

Reads, via the admin device \\\\.\\NvAdminDevice (METHOD_BUFFERED IOCTLs, user mode,
no KD/KDNET required - local KD is blocked on this Windows build, proven 2026-12-18):

  * the driver klog ring          IOCTL_NV_ADMIN_READ_KLOG        = 0x08DE00F0
    (optional clear)              IOCTL_NV_ADMIN_CLEAR_KLOG       = 0x08DE00F4
  * the perf-counter snapshot     IOCTL_NV_ADMIN_READ_PERFCOUNTERS = 0x08DE00F8
    (gate/clear control)          IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL = 0x08DE00FC
  * the klog auto-flush file      %SystemRoot%\\Temp\\nvwin_klog.txt (klog.rs
    flush_to_file, written at QueryChildRelations/StopDevice/RemoveDevice/Unload)

ABI sources (clean-room, in-repo): kernel-wddm/src/klog.rs:10-11 (klog IOCTLs),
klog.rs:13 (KLOG_CAP = 16384), klog.rs:115 (read_into ring reassembly),
klog.rs:138 (flush_to_file), klog.rs:266-286 (perf module, IOCTLs, snapshot
sizes), klog.rs read_into doc comment (full v1/v2 layout table),
kernel-wddm/src/admin.rs:495-535 (dispatch semantics), and the layout notes
target/agent-notes/perf-hotpath.md (v1, commit c4a944b) +
target/agent-notes/clocks-live.md section 3 (v2 extension, commit e6bd940).

Snapshot versions: the version word at +0x04 describes the bytes actually
returned. A buffer >= 240 bytes gets version 2 (v1 block + telemetry extension
at 0xB8..0xF0); a 184-byte buffer gets version 1; < 184 fails with
STATUS_BUFFER_TOO_SMALL. This tool always passes a 240-byte buffer, so it gets
v2 from current drivers and v1 (184 bytes returned) from pre-e6bd940 drivers;
both parse. Every v1 offset is byte-stable across the version bump.

Telemetry valid mask (snapshot v2, +0xB8): bit0 GPCCLK, bit1 MCLK, bit2 PState,
bit3 Temp, bit4 PowerMW, bit5 PowerCapMW. A field is only meaningful when its
bit is set; fields are zero with the bit clear when no live value was ever
published. Power bits stay clear until the opt-in EnableLivePowerTelemetry
driver setting is on (default OFF).

Perf control word (IOCTL ...FC, input u32): bit0 = apply enable, bit1 = enable
value, bit2 = clear counters + restart the rate window. Issue bit2 (e.g.
--perf-clear) BEFORE a benchmark window, read after it.

Usage:
  python tools/perf/read_live_state.py                 # human-readable report
  python tools/perf/read_live_state.py --json          # machine-readable (harness)
  python tools/perf/read_live_state.py --perf-clear    # zero counters + restart window
  python tools/perf/read_live_state.py --clear-klog after
  python tools/perf/read_live_state.py --self-test     # offline [V] parser check

Requires nvdriver_wddm.sys to be loaded (the admin device must exist) and
elevation. This script only READS state (plus the explicit clear/control
IOCTLs you ask for); it installs nothing, reboots nothing, touches no GPU/PCI
state directly. Output produced during a real run is [H]/VFIO-VM evidence;
--self-test output is offline [V]. Never claim live verification not actually
run (AGENTS.md).
"""

from __future__ import annotations

import argparse
import json
import os
import struct
import sys
from datetime import datetime, timezone
from pathlib import Path

# ---------------------------------------------------------------------------
# Admin-device ABI (sources cited in the module docstring)
# ---------------------------------------------------------------------------

ADMIN_DEVICE_PATH = "\\\\.\\NvAdminDevice"

IOCTL_NV_ADMIN_READ_KLOG = 0x08DE00F0
IOCTL_NV_ADMIN_CLEAR_KLOG = 0x08DE00F4
IOCTL_NV_ADMIN_READ_PERFCOUNTERS = 0x08DE00F8
IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL = 0x08DE00FC

KLOG_CAP = 16384  # klog.rs:13 - ring capacity in bytes


def default_klog_file() -> Path:
    """%SystemRoot%\\Temp\\nvwin_klog.txt (klog.rs flush_to_file path)."""
    root = os.environ.get("SystemRoot", r"C:\Windows")
    return Path(root) / "Temp" / "nvwin_klog.txt"


SNAPSHOT_MAGIC = 0x4350564E  # 'NVPC' little-endian (klog.rs perf::SNAPSHOT_MAGIC)
SNAPSHOT_VERSION_V1 = 1
SNAPSHOT_VERSION_V2 = 2
SNAPSHOT_BYTES_V1 = 0xB8  # 184 - v1 block (klog.rs perf::SNAPSHOT_BYTES_V1)
SNAPSHOT_BYTES_V2 = 0xF0  # 240 - v1 block + telemetry extension (SNAPSHOT_BYTES)

# Telemetry valid-mask bits (live_telemetry.rs VALID_* / clocks-live.md sec. 3).
VALID_GPC_MHZ = 1 << 0
VALID_MEM_MHZ = 1 << 1
VALID_PSTATE = 1 << 2
VALID_TEMP_DECI_C = 1 << 3
VALID_POWER_MW = 1 << 4
VALID_POWER_CAP_MW = 1 << 5

# v1 block layout (klog.rs read_into doc comment; perf-hotpath.md). All LE.
_V1_U32_FIELDS = (
    (0x00, "magic"),
    (0x04, "version"),
    (0x08, "enabled"),
    (0x0C, "sample_every"),
)
_V1_U64_FIELDS = (
    (0x10, "window_start_100ns"),
    (0x18, "read_time_100ns"),
    (0x20, "qpc_frequency"),
    (0x28, "submits_total"),
    (0x30, "mm_map_calls_total"),
    (0x38, "vblank_wait_count"),
    (0x40, "tlb_flushes_total"),
)
# (total offset, name); samples live at total offset + 8.
_LATENCY_FIELDS = (
    (0x48, "submit_cpu_ns"),
    (0x58, "state_lock_wait_ns"),
    (0x68, "flush_tlb_ns"),
    (0x78, "enqueue_to_dispatch_us"),
    (0x88, "doorbell_to_complete_us"),
    (0x98, "notify_latency_us"),
    (0xA8, "present_to_flip_complete_us"),
)
# v2 telemetry extension (clocks-live.md sec. 3 table; klog.rs read_into).
_V2_U32_FIELDS = (
    (0xB8, "telemetry_valid_mask"),
    (0xBC, "gpc_mhz"),
    (0xC0, "mem_mhz"),
    (0xC4, "pstate"),
    (0xC8, "temp_deci_c"),
    (0xCC, "reserved"),
)
_V2_U64_FIELDS = (
    (0xD0, "power_mw"),
    (0xD8, "power_cap_mw"),
    (0xE0, "last_refresh_100ns"),
    (0xE8, "refresh_failures"),
)
_TELEMETRY_VALID_BITS = (
    ("gpc_mhz", VALID_GPC_MHZ),
    ("mem_mhz", VALID_MEM_MHZ),
    ("pstate", VALID_PSTATE),
    ("temp_deci_c", VALID_TEMP_DECI_C),
    ("power_mw", VALID_POWER_MW),
    ("power_cap_mw", VALID_POWER_CAP_MW),
)

# Perf control word bits (klog.rs perf::apply_control).
CONTROL_APPLY_ENABLE = 1 << 0
CONTROL_ENABLE_VALUE = 1 << 1
CONTROL_CLEAR = 1 << 2

_JSON_SCHEMA = 1


class LiveStateError(Exception):
    """A device/IOCTL/parse failure with a user-readable message.

    `code` is the process exit code: 1 = device open failed, 2 = IOCTL
    failed, 3 = snapshot parse/validation failed.
    """

    def __init__(self, message: str, code: int = 1):
        super().__init__(message)
        self.code = code


# ---------------------------------------------------------------------------
# Pure parsers (no ctypes, no device - unit-testable offline [V])
# ---------------------------------------------------------------------------


def _u32(buf: bytes, off: int) -> int:
    return struct.unpack_from("<I", buf, off)[0]


def _u64(buf: bytes, off: int) -> int:
    return struct.unpack_from("<Q", buf, off)[0]


def parse_snapshot(data: bytes) -> dict:
    """Parse a perf-counter snapshot (v1 or v2) into a dict.

    `data` must be exactly the bytes the driver returned (IRP information
    field). The version word at +0x04 describes the bytes actually written:
    v1 needs >= 184 bytes, v2 needs >= 240. Raises LiveStateError on a bad
    magic, an unknown version, or a truncated buffer.
    """
    if len(data) < 8:
        raise LiveStateError(
            f"snapshot too short ({len(data)} bytes) - no magic/version word", code=3
        )
    magic = _u32(data, 0x00)
    if magic != SNAPSHOT_MAGIC:
        raise LiveStateError(
            f"bad snapshot magic 0x{magic:08X} (expected 0x{SNAPSHOT_MAGIC:08X} 'NVPC')",
            code=3,
        )
    version = _u32(data, 0x04)
    if version == SNAPSHOT_VERSION_V1:
        need = SNAPSHOT_BYTES_V1
    elif version == SNAPSHOT_VERSION_V2:
        need = SNAPSHOT_BYTES_V2
    else:
        raise LiveStateError(
            f"unknown snapshot version {version} (expected 1 or 2)", code=3
        )
    if len(data) < need:
        raise LiveStateError(
            f"snapshot v{version} needs {need} bytes, got {len(data)} (truncated read?)",
            code=3,
        )

    snap: dict = {"version": version, "bytes": len(data)}
    for off, name in _V1_U32_FIELDS:
        snap[name] = _u32(data, off)
    for off, name in _V1_U64_FIELDS:
        snap[name] = _u64(data, off)
    latency = {}
    for off, name in _LATENCY_FIELDS:
        latency[name] = {"total": _u64(data, off), "samples": _u64(data, off + 8)}
    snap["latency"] = latency

    if version == SNAPSHOT_VERSION_V2:
        tele: dict = {}
        for off, name in _V2_U32_FIELDS:
            tele[name] = _u32(data, off)
        for off, name in _V2_U64_FIELDS:
            tele[name] = _u64(data, off)
        mask = tele["telemetry_valid_mask"]
        tele["valid"] = {
            name: bool(mask & bit) for name, bit in _TELEMETRY_VALID_BITS
        }
        snap["telemetry"] = tele
    else:
        snap["telemetry"] = None
    return snap


def derive_metrics(snap: dict) -> dict:
    """Reader-side derived values (perf-hotpath.md 'IOCTL surface').

    tlb_flushes_per_sec = tlb_flushes_total / window_seconds,
    mm_map_calls_per_submit = mm_map_calls_total / submits_total,
    per-latency average = total / samples (None when samples == 0).
    window_seconds = (read_time_100ns - window_start_100ns) / 10^7.
    """
    out: dict = {}
    window_ticks = snap["read_time_100ns"] - snap["window_start_100ns"]
    window_s = window_ticks / 10_000_000 if window_ticks > 0 else 0.0
    out["window_seconds"] = window_s
    out["tlb_flushes_per_sec"] = (
        snap["tlb_flushes_total"] / window_s if window_s > 0 else None
    )
    out["mm_map_calls_per_submit"] = (
        snap["mm_map_calls_total"] / snap["submits_total"]
        if snap["submits_total"] > 0
        else None
    )
    averages = {}
    for name, pair in snap["latency"].items():
        averages[name] = (
            pair["total"] / pair["samples"] if pair["samples"] > 0 else None
        )
    out["latency_avg"] = averages
    return out


def split_klog_lines(data: bytes, possibly_truncated: bool) -> tuple[list[str], bool]:
    """Split raw klog bytes into text lines.

    The kernel's read_into returns the most recent bytes oldest-to-newest. When
    the ring has wrapped (total > KLOG_CAP) the returned window starts mid-line;
    with a KLOG_CAP-sized read buffer that case is exactly "bytes returned ==
    buffer size", which is also the exactly-full (not wrapped) boundary - the
    reader cannot distinguish the two, so it conservatively drops the first
    partial line and reports `dropped_first_partial=True`. When fewer bytes
    than the buffer came back, the data starts at a line boundary (ring byte 0)
    and nothing is dropped.

    Returns (lines, dropped_first_partial). The final line is kept even without
    a trailing newline; invalid UTF-8 is replaced, never fatal.
    """
    if not data:
        return [], False
    text = data.decode("utf-8", errors="replace")
    segments = text.split("\n")
    dropped = False
    if possibly_truncated and len(segments) > 1:
        # First segment is the tail of a line cut by the ring wrap - drop it.
        segments = segments[1:]
        dropped = True
    if segments and segments[-1] == "":
        segments.pop()  # trailing newline -> no empty final line
    lines = [seg[:-1] if seg.endswith("\r") else seg for seg in segments]
    return lines, dropped


def read_klog_file(path: Path) -> dict:
    """Read the driver's flush_to_file output if present.

    flush_to_file (klog.rs:138) writes the RAW ring bytes data[0..min(total,
    CAP)] - physical ring order, not reassembled. When the file is exactly
    KLOG_CAP bytes the ring had wrapped and line order in the file is rotated
    (and the first/last lines can be partial); flag that and prefer the IOCTL
    read, which the kernel reassembles oldest-to-newest.
    """
    out = {
        "path": str(path),
        "present": False,
        "bytes": 0,
        "ring_wrapped_suspected": False,
        "lines": [],
    }
    try:
        data = path.read_bytes()
    except OSError:
        return out
    out["present"] = True
    out["bytes"] = len(data)
    out["ring_wrapped_suspected"] = len(data) >= KLOG_CAP
    lines, _ = split_klog_lines(data, possibly_truncated=False)
    out["lines"] = lines
    return out


# ---------------------------------------------------------------------------
# Device layer (ctypes, Windows only - lazy so parsers import anywhere)
# ---------------------------------------------------------------------------

_WIN32_ERROR_HINTS = {
    1: "ERROR_INVALID_FUNCTION - IOCTL not recognized by the loaded driver",
    2: "ERROR_FILE_NOT_FOUND - \\\\.\\NvAdminDevice does not exist (is nvdriver_wddm.sys loaded?)",
    5: "ERROR_ACCESS_DENIED - rerun from an elevated terminal",
    50: "ERROR_NOT_SUPPORTED - IOCTL not supported by the loaded driver",
    87: "ERROR_INVALID_PARAMETER - driver rejected the request buffers",
    122: "ERROR_INSUFFICIENT_BUFFER - driver wants a larger buffer",
    1167: "ERROR_DEVICE_NOT_CONNECTED - admin device not present",
}


def _win32_hint(err: int) -> str:
    return _WIN32_ERROR_HINTS.get(err, "see winerror.h")


def _kernel32():
    """Load kernel32 with correct 64-bit prototypes (lazy; Windows only)."""
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateFileW.restype = wintypes.HANDLE  # never the default c_int: truncates
    k32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    k32.DeviceIoControl.restype = wintypes.BOOL
    k32.DeviceIoControl.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPVOID,
    ]
    k32.CloseHandle.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    return k32


def open_admin_device(path: str = ADMIN_DEVICE_PATH):
    """Open \\\\.\\NvAdminDevice; returns (k32, handle). Raises LiveStateError."""
    import ctypes
    from ctypes import wintypes

    k32 = _kernel32()
    gen_read, gen_write = 0x80000000, 0x40000000
    share_read, share_write = 0x1, 0x2
    open_existing = 3
    handle = k32.CreateFileW(
        path,
        gen_read | gen_write,
        share_read | share_write,
        None,
        open_existing,
        0,
        None,
    )
    invalid = ctypes.c_void_p(-1).value
    if handle is None or handle == invalid or handle == 0:
        err = ctypes.get_last_error()
        raise LiveStateError(
            f"CreateFileW({path}) failed: err={err} ({_win32_hint(err)})"
        )
    return k32, handle


def device_ioctl(k32, handle, code: int, in_data: bytes | None = None, out_size: int = 0) -> bytes:
    """One METHOD_BUFFERED DeviceIoControl; returns the output bytes written."""
    import ctypes
    from ctypes import wintypes

    in_buf = ctypes.create_string_buffer(in_data, len(in_data)) if in_data else None
    out_buf = ctypes.create_string_buffer(out_size) if out_size else None
    bytes_ret = wintypes.DWORD(0)
    ok = k32.DeviceIoControl(
        handle,
        code,
        in_buf,
        len(in_data) if in_data else 0,
        out_buf,
        out_size,
        ctypes.byref(bytes_ret),
        None,
    )
    if not ok:
        err = ctypes.get_last_error()
        raise LiveStateError(
            f"DeviceIoControl(0x{code:08X}) failed: err={err} ({_win32_hint(err)})",
            code=2,
        )
    if out_buf is None:
        return b""
    return out_buf.raw[: bytes_ret.value]


def read_klog(k32, handle) -> bytes:
    """IOCTL_NV_ADMIN_READ_KLOG with a KLOG_CAP buffer (whole ring)."""
    return device_ioctl(k32, handle, IOCTL_NV_ADMIN_READ_KLOG, None, KLOG_CAP)


def clear_klog(k32, handle) -> None:
    """IOCTL_NV_ADMIN_CLEAR_KLOG - resets the ring (head/total = 0)."""
    device_ioctl(k32, handle, IOCTL_NV_ADMIN_CLEAR_KLOG, None, 0)


def read_perf_snapshot(k32, handle) -> bytes:
    """IOCTL_NV_ADMIN_READ_PERFCOUNTERS with a 240-byte buffer.

    Current drivers return 240 bytes (v2); pre-e6bd940 drivers return 184
    (v1) - parse_snapshot handles both via the version word.
    """
    return device_ioctl(
        k32, handle, IOCTL_NV_ADMIN_READ_PERFCOUNTERS, None, SNAPSHOT_BYTES_V2
    )


def perf_control(k32, handle, word: int) -> None:
    """IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL - input u32 control word."""
    if not 0 <= word <= 0xFFFFFFFF:
        raise LiveStateError(f"perf control word out of u32 range: {word!r}", code=2)
    device_ioctl(
        k32, handle, IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL, struct.pack("<I", word), 0
    )


# ---------------------------------------------------------------------------
# Collection / reporting
# ---------------------------------------------------------------------------


def collect_state(args: argparse.Namespace) -> dict:
    """Open the admin device and gather everything requested. Raises LiveStateError."""
    state: dict = {
        "schema": _JSON_SCHEMA,
        "tool": "tools/perf/read_live_state.py",
        "utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "device": args.device,
        "perf": None,
        "klog": None,
        "klog_file": None,
    }
    k32, handle = open_admin_device(args.device)
    try:
        if args.clear_klog == "before":
            clear_klog(k32, handle)
        if args.perf_control_word is not None:
            perf_control(k32, handle, args.perf_control_word)
        if not args.klog_only:
            raw = read_perf_snapshot(k32, handle)
            snap = parse_snapshot(raw)
            snap["derived"] = derive_metrics(snap)
            state["perf"] = snap
        if not args.perf_only:
            raw = read_klog(k32, handle)
            possibly_truncated = len(raw) >= KLOG_CAP
            lines, dropped = split_klog_lines(raw, possibly_truncated)
            state["klog"] = {
                "bytes": len(raw),
                "truncated": possibly_truncated,
                "dropped_first_partial": dropped,
                "lines": lines,
            }
        if args.clear_klog == "after":
            clear_klog(k32, handle)
    finally:
        k32.CloseHandle(handle)
    if not args.no_klog_file:
        state["klog_file"] = read_klog_file(args.klog_file)
    return state


def _fmt_int(value):
    return f"{value:,}" if isinstance(value, int) else str(value)


def format_report(state: dict, tail: int = 0) -> str:
    """Human-readable timed report."""
    out = []
    out.append(f"=== nvdriver live state @ {state['utc']} (no KD required) ===")
    out.append(f"device: {state['device']}")

    perf = state.get("perf")
    if perf is not None:
        derived = perf["derived"]
        out.append("")
        out.append(
            f"--- perf-counter snapshot v{perf['version']} ({perf['bytes']} bytes) ---"
        )
        out.append(
            f"enabled={perf['enabled']} sample_every={_fmt_int(perf['sample_every'])} "
            f"qpc_frequency={_fmt_int(perf['qpc_frequency'])}"
        )
        out.append(
            f"window: {derived['window_seconds']:.3f} s "
            f"(start={perf['window_start_100ns']} read={perf['read_time_100ns']} 100ns ticks)"
        )
        out.append(
            f"submits_total={_fmt_int(perf['submits_total'])} "
            f"mm_map_calls_total={_fmt_int(perf['mm_map_calls_total'])} "
            f"vblank_wait_count={_fmt_int(perf['vblank_wait_count'])} "
            f"tlb_flushes_total={_fmt_int(perf['tlb_flushes_total'])}"
        )
        mm = derived["mm_map_calls_per_submit"]
        tlb = derived["tlb_flushes_per_sec"]
        out.append(
            f"derived: mm_map_calls/submit={mm:.4f} tlb_flushes/s={tlb:.4f}"
            if mm is not None and tlb is not None
            else "derived: (window or submits zero - rates unavailable)"
        )
        for name, pair in perf["latency"].items():
            avg = derived["latency_avg"][name]
            unit = "ns" if name.endswith("_ns") else "us"
            avg_s = f"{avg:.1f} {unit}" if avg is not None else "n/a (no samples)"
            out.append(
                f"  {name}: total={_fmt_int(pair['total'])} samples={_fmt_int(pair['samples'])} avg={avg_s}"
            )
        tele = perf.get("telemetry")
        if tele is not None:
            out.append(
                f"telemetry valid_mask=0x{tele['telemetry_valid_mask']:02X} "
                f"last_refresh={tele['last_refresh_100ns']} refresh_failures={tele['refresh_failures']}"
            )

            def field(name, text):
                flag = "valid" if tele["valid"][name] else "INVALID (bit clear)"
                out.append(f"  {text} [{flag}]")

            field("gpc_mhz", f"GPCCLK: {tele['gpc_mhz']} MHz")
            field("mem_mhz", f"MCLK: {tele['mem_mhz']} MHz")
            field("pstate", f"P-State: P{tele['pstate']}")
            field("temp_deci_c", f"Temp: {tele['temp_deci_c'] / 10.0:.1f} C")
            field("power_mw", f"Power: {tele['power_mw'] / 1000.0:.1f} W")
            field("power_cap_mw", f"Power cap: {tele['power_cap_mw'] / 1000.0:.1f} W")
        else:
            out.append("telemetry: none (snapshot v1 - pre-e6bd940 driver)")

    klog = state.get("klog")
    if klog is not None:
        out.append("")
        note = ""
        if klog["truncated"]:
            note = " [ring wrapped: oldest lines lost"
            if klog["dropped_first_partial"]:
                note += ", first partial line dropped"
            note += "]"
        out.append(f"--- klog ring ({klog['bytes']} bytes, {len(klog['lines'])} lines){note} ---")
        lines = klog["lines"]
        if tail and tail > 0:
            lines = lines[-tail:]
        out.extend(lines if lines else ["(empty)"])

    kf = state.get("klog_file")
    if kf is not None:
        out.append("")
        if not kf["present"]:
            out.append(f"--- klog flush file {kf['path']}: not present ---")
        else:
            warn = " [WARNING: file is KLOG_CAP bytes - ring had wrapped; physical order, prefer the IOCTL read]" if kf["ring_wrapped_suspected"] else ""
            out.append(
                f"--- klog flush file {kf['path']} ({kf['bytes']} bytes, {len(kf['lines'])} lines){warn} ---"
            )
            lines = kf["lines"]
            if tail and tail > 0:
                lines = lines[-tail:]
            out.extend(lines if lines else ["(empty)"])
    return "\n".join(out)


def state_to_json(state: dict, tail: int = 0) -> str:
    """Machine-readable report for the benchmark harness (schema documented in
    tools/perf/README.md 'Live observability without KD')."""
    doc = dict(state)
    if tail and tail > 0:
        for key in ("klog", "klog_file"):
            section = doc.get(key)
            if section and section.get("lines"):
                section = dict(section)
                section["lines"] = section["lines"][-tail:]
                doc[key] = section
    return json.dumps(doc, indent=2)


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def _perf_word(text: str) -> int:
    try:
        return int(text, 0)
    except ValueError:
        raise argparse.ArgumentTypeError(f"not an integer word: {text!r}")


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description=__doc__.splitlines()[0],
        epilog="Reads only; clears/controls only when explicitly asked. "
        "Requires nvdriver_wddm.sys loaded + elevation.",
    )
    ap.add_argument("--device", default=ADMIN_DEVICE_PATH, help="admin device path")
    ap.add_argument("--json", action="store_true", help="emit the JSON report")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--klog-only", action="store_true", help="skip the perf snapshot")
    mode.add_argument("--perf-only", action="store_true", help="skip the klog ring")
    ap.add_argument(
        "--clear-klog",
        choices=("before", "after"),
        help="issue IOCTL_NV_ADMIN_CLEAR_KLOG before or after reading",
    )
    ctl = ap.add_mutually_exclusive_group()
    ctl.add_argument(
        "--perf-control",
        type=_perf_word,
        default=None,
        metavar="WORD",
        help="raw u32 control word for IOCTL_NV_ADMIN_PERFCOUNTERS_CONTROL (issued before the read)",
    )
    ctl.add_argument(
        "--perf-clear",
        action="store_true",
        help="control word 0x4: clear counters + restart the rate window (issue BEFORE a benchmark run)",
    )
    ctl.add_argument(
        "--perf-enable",
        action="store_true",
        help="control word 0x3: apply enable=ON",
    )
    ctl.add_argument(
        "--perf-disable",
        action="store_true",
        help="control word 0x1: apply enable=OFF",
    )
    ap.add_argument(
        "--klog-file",
        type=Path,
        default=None,
        help=f"flush-to-file path (default {default_klog_file()})",
    )
    ap.add_argument("--no-klog-file", action="store_true", help="skip the flush file")
    ap.add_argument(
        "--tail",
        type=int,
        default=0,
        metavar="N",
        help="show only the last N klog lines (0 = all)",
    )
    ap.add_argument(
        "--self-test",
        action="store_true",
        help="run the offline [V] parser self-test (no device needed)",
    )
    return ap


def resolve_args(argv: list[str]) -> argparse.Namespace:
    ap = build_parser()
    args = ap.parse_args(argv)
    if args.perf_clear:
        args.perf_control_word = CONTROL_CLEAR
    elif args.perf_enable:
        args.perf_control_word = CONTROL_APPLY_ENABLE | CONTROL_ENABLE_VALUE
    elif args.perf_disable:
        args.perf_control_word = CONTROL_APPLY_ENABLE
    else:
        args.perf_control_word = args.perf_control
    if args.klog_file is None:
        args.klog_file = default_klog_file()
    if args.tail < 0:
        ap.error("--tail must be >= 0")
    return args


def self_test() -> int:
    """Offline [V]: synthetic snapshots + klog edge cases must parse exactly."""
    # v1 snapshot with distinctive values at the documented offsets.
    v1 = bytearray(SNAPSHOT_BYTES_V1)
    struct.pack_into("<I", v1, 0x00, SNAPSHOT_MAGIC)
    struct.pack_into("<I", v1, 0x04, SNAPSHOT_VERSION_V1)
    struct.pack_into("<I", v1, 0x08, 1)
    struct.pack_into("<I", v1, 0x0C, 1000)
    struct.pack_into("<Q", v1, 0x10, 5_000_000)
    struct.pack_into("<Q", v1, 0x18, 15_000_000)
    struct.pack_into("<Q", v1, 0x20, 10_000_000)
    struct.pack_into("<Q", v1, 0x28, 42)
    struct.pack_into("<Q", v1, 0x40, 7)
    struct.pack_into("<Q", v1, 0x48, 999)
    struct.pack_into("<Q", v1, 0x50, 3)
    snap = parse_snapshot(bytes(v1))
    assert snap["version"] == 1 and snap["telemetry"] is None
    assert snap["submits_total"] == 42 and snap["tlb_flushes_total"] == 7
    assert snap["latency"]["submit_cpu_ns"] == {"total": 999, "samples": 3}
    derived = derive_metrics(snap)
    assert abs(derived["window_seconds"] - 1.0) < 1e-9, derived
    assert abs(derived["tlb_flushes_per_sec"] - 7.0) < 1e-9, derived
    assert abs(derived["latency_avg"]["submit_cpu_ns"] - 333.0) < 1e-9, derived

    # v2 snapshot: same v1 block + telemetry extension with a partial mask.
    v2 = bytearray(SNAPSHOT_BYTES_V2)
    v2[: SNAPSHOT_BYTES_V1] = v1
    struct.pack_into("<I", v2, 0x04, SNAPSHOT_VERSION_V2)
    struct.pack_into("<I", v2, 0xB8, VALID_GPC_MHZ | VALID_TEMP_DECI_C)
    struct.pack_into("<I", v2, 0xBC, 2450)
    struct.pack_into("<I", v2, 0xC8, 623)
    struct.pack_into("<Q", v2, 0xD0, 345_000)
    snap2 = parse_snapshot(bytes(v2))
    assert snap2["version"] == 2
    tele = snap2["telemetry"]
    assert tele["gpc_mhz"] == 2450 and tele["valid"]["gpc_mhz"] is True
    assert tele["temp_deci_c"] == 623 and tele["valid"]["temp_deci_c"] is True
    assert tele["power_mw"] == 345_000 and tele["valid"]["power_mw"] is False
    assert tele["mem_mhz"] == 0 and tele["valid"]["mem_mhz"] is False
    # v1 byte-stability: the v1 fields parse identically from both buffers.
    for key in ("enabled", "sample_every", "submits_total", "tlb_flushes_total"):
        assert snap[key] == snap2[key], key
    assert snap["latency"] == snap2["latency"]

    # klog splitting: complete data keeps every line; a wrapped (full-buffer)
    # read drops the first partial line.
    lines, dropped = split_klog_lines(b"0x00000001 A a=0x1 b=0x2 c=0x3 d=0x4\n0x00000002 B x=0x1 y=0x2\n", False)
    assert lines == ["0x00000001 A a=0x1 b=0x2 c=0x3 d=0x4", "0x00000002 B x=0x1 y=0x2"] and not dropped
    lines, dropped = split_klog_lines(b"TAIL a=0x1 b=0x2 c=0x3 d=0x4\n0x00000002 B x=0x1 y=0x2\n", True)
    assert lines == ["0x00000002 B x=0x1 y=0x2"] and dropped
    lines, dropped = split_klog_lines(b"", False)
    assert lines == [] and not dropped

    # bad inputs are rejected
    for bad in (b"", b"XXXX" + bytes(200), bytes(184)):
        try:
            parse_snapshot(bad)
        except LiveStateError:
            pass
        else:
            raise AssertionError(f"bad snapshot accepted: {bad[:8]!r}")
    print("self-test PASS [V]: v1/v2 snapshot parsers, valid-mask handling, derived rates, klog split edge cases")
    return 0


def main(argv: list[str] | None = None) -> int:
    args = resolve_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        return self_test()
    try:
        state = collect_state(args)
    except LiveStateError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return exc.code
    if args.json:
        print(state_to_json(state, args.tail))
    else:
        print(format_report(state, args.tail))
    return 0


if __name__ == "__main__":
    sys.exit(main())
