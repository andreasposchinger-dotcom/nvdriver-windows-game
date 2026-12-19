"""Offline unit tests for tools/perf/read_live_state.py [V].

NO device, NO driver load, NO hardware: every buffer is synthetic and the
device layer is monkeypatched. Run: python tools/test_read_live_state.py
(wired into tools/validate_all.ps1 step 4/6 like the other tools/test_*.py).

Layout pins use LITERAL offsets copied from the ABI sources (klog.rs read_into
doc comment, target/agent-notes/clocks-live.md sec. 3, perf-hotpath.md) - not from
the module's own tables - so an offset drift in the tool fails here.
"""

import contextlib
import io
import json
import struct
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "perf"))

import read_live_state as rls  # noqa: E402


def build_v1_snapshot():
    """184-byte v1 snapshot; values written at LITERAL documented offsets."""
    buf = bytearray(rls.SNAPSHOT_BYTES_V1)
    struct.pack_into("<I", buf, 0x00, 0x4350564E)  # magic 'NVPC'
    struct.pack_into("<I", buf, 0x04, 1)  # version 1
    struct.pack_into("<I", buf, 0x08, 1)  # enabled
    struct.pack_into("<I", buf, 0x0C, 1000)  # sample_every
    struct.pack_into("<Q", buf, 0x10, 5_000_000)  # window_start_100ns
    struct.pack_into("<Q", buf, 0x18, 25_000_000)  # read_time_100ns
    struct.pack_into("<Q", buf, 0x20, 10_000_000)  # qpc_frequency
    struct.pack_into("<Q", buf, 0x28, 100)  # submits_total
    struct.pack_into("<Q", buf, 0x30, 40)  # mm_map_calls_total
    struct.pack_into("<Q", buf, 0x38, 9)  # vblank_wait_count
    struct.pack_into("<Q", buf, 0x40, 20)  # tlb_flushes_total
    # 7 latency total/samples pairs at 0x48..0xB0 (total, then samples at +8)
    lat = [(0x48, 1100, 10), (0x58, 2200, 20), (0x68, 3300, 30), (0x78, 4400, 40),
           (0x88, 5500, 50), (0x98, 6600, 60), (0xA8, 7700, 70)]
    for off, total, samples in lat:
        struct.pack_into("<Q", buf, off, total)
        struct.pack_into("<Q", buf, off + 8, samples)
    return bytes(buf)


def build_v2_snapshot(valid_mask=0x3F):
    """240-byte v2 snapshot: same v1 block + telemetry extension."""
    buf = bytearray(rls.SNAPSHOT_BYTES_V2)
    buf[: rls.SNAPSHOT_BYTES_V1] = build_v1_snapshot()
    struct.pack_into("<I", buf, 0x04, 2)  # version 2
    struct.pack_into("<I", buf, 0xB8, valid_mask)  # telemetry_valid_mask
    struct.pack_into("<I", buf, 0xBC, 2450)  # gpc_mhz
    struct.pack_into("<I", buf, 0xC0, 14001)  # mem_mhz
    struct.pack_into("<I", buf, 0xC4, 0)  # pstate (P0)
    struct.pack_into("<I", buf, 0xC8, 623)  # temp_deci_c (62.3 C)
    struct.pack_into("<I", buf, 0xCC, 0)  # reserved
    struct.pack_into("<Q", buf, 0xD0, 345_000)  # power_mw
    struct.pack_into("<Q", buf, 0xD8, 575_000)  # power_cap_mw
    struct.pack_into("<Q", buf, 0xE0, 12_345_678)  # last_refresh_100ns
    struct.pack_into("<Q", buf, 0xE8, 2)  # refresh_failures
    return bytes(buf)


class SnapshotV1Tests(unittest.TestCase):
    def test_every_field_at_its_documented_offset(self):
        snap = rls.parse_snapshot(build_v1_snapshot())
        self.assertEqual(snap["version"], 1)
        self.assertEqual(snap["bytes"], 184)
        self.assertEqual(snap["magic"], 0x4350564E)
        self.assertEqual(snap["enabled"], 1)
        self.assertEqual(snap["sample_every"], 1000)
        self.assertEqual(snap["window_start_100ns"], 5_000_000)
        self.assertEqual(snap["read_time_100ns"], 25_000_000)
        self.assertEqual(snap["qpc_frequency"], 10_000_000)
        self.assertEqual(snap["submits_total"], 100)
        self.assertEqual(snap["mm_map_calls_total"], 40)
        self.assertEqual(snap["vblank_wait_count"], 9)
        self.assertEqual(snap["tlb_flushes_total"], 20)
        expected = {
            "submit_cpu_ns": (1100, 10),
            "state_lock_wait_ns": (2200, 20),
            "flush_tlb_ns": (3300, 30),
            "enqueue_to_dispatch_us": (4400, 40),
            "doorbell_to_complete_us": (5500, 50),
            "notify_latency_us": (6600, 60),
            "present_to_flip_complete_us": (7700, 70),
        }
        self.assertEqual(set(snap["latency"]), set(expected))
        for name, (total, samples) in expected.items():
            self.assertEqual(
                snap["latency"][name], {"total": total, "samples": samples}, name
            )
        self.assertIsNone(snap["telemetry"])

    def test_bad_magic_rejected(self):
        buf = bytearray(build_v1_snapshot())
        struct.pack_into("<I", buf, 0x00, 0xDEADBEEF)
        with self.assertRaises(rls.LiveStateError) as ctx:
            rls.parse_snapshot(bytes(buf))
        self.assertEqual(ctx.exception.code, 3)

    def test_short_buffer_rejected(self):
        with self.assertRaises(rls.LiveStateError):
            rls.parse_snapshot(build_v1_snapshot()[:100])
        with self.assertRaises(rls.LiveStateError):
            rls.parse_snapshot(b"")

    def test_unknown_version_rejected(self):
        buf = bytearray(build_v1_snapshot())
        struct.pack_into("<I", buf, 0x04, 3)
        with self.assertRaises(rls.LiveStateError):
            rls.parse_snapshot(bytes(buf))

    def test_v2_version_with_v1_sized_buffer_rejected(self):
        # Version word says 2 but only 184 bytes came back -> truncated read.
        buf = bytearray(build_v2_snapshot()[: rls.SNAPSHOT_BYTES_V1])
        with self.assertRaises(rls.LiveStateError):
            rls.parse_snapshot(bytes(buf))

    def test_v1_version_in_v2_sized_buffer_parses_v1_only(self):
        # An old (pre-e6bd940) driver answers a 240-byte request with 184 bytes
        # and version 1; extra buffer bytes must be ignored.
        buf = bytearray(build_v2_snapshot())
        struct.pack_into("<I", buf, 0x04, 1)
        snap = rls.parse_snapshot(bytes(buf))
        self.assertEqual(snap["version"], 1)
        self.assertIsNone(snap["telemetry"])
        self.assertEqual(snap["submits_total"], 100)


class SnapshotV2Tests(unittest.TestCase):
    def test_extension_fields_at_documented_offsets(self):
        snap = rls.parse_snapshot(build_v2_snapshot())
        self.assertEqual(snap["version"], 2)
        self.assertEqual(snap["bytes"], 240)
        tele = snap["telemetry"]
        self.assertEqual(tele["telemetry_valid_mask"], 0x3F)
        self.assertEqual(tele["gpc_mhz"], 2450)
        self.assertEqual(tele["mem_mhz"], 14001)
        self.assertEqual(tele["pstate"], 0)
        self.assertEqual(tele["temp_deci_c"], 623)
        self.assertEqual(tele["reserved"], 0)
        self.assertEqual(tele["power_mw"], 345_000)
        self.assertEqual(tele["power_cap_mw"], 575_000)
        self.assertEqual(tele["last_refresh_100ns"], 12_345_678)
        self.assertEqual(tele["refresh_failures"], 2)

    def test_valid_mask_gates_each_field(self):
        # Clocks/temp valid, power bits clear (opt-in gate off): raw power
        # values may be present but must read as invalid.
        snap = rls.parse_snapshot(build_v2_snapshot(valid_mask=0x0F))
        valid = snap["telemetry"]["valid"]
        self.assertEqual(
            valid,
            {
                "gpc_mhz": True,
                "mem_mhz": True,
                "pstate": True,
                "temp_deci_c": True,
                "power_mw": False,
                "power_cap_mw": False,
            },
        )
        snap = rls.parse_snapshot(build_v2_snapshot(valid_mask=0x00))
        self.assertFalse(any(snap["telemetry"]["valid"].values()))
        snap = rls.parse_snapshot(build_v2_snapshot(valid_mask=0x30))
        self.assertTrue(snap["telemetry"]["valid"]["power_mw"])
        self.assertTrue(snap["telemetry"]["valid"]["power_cap_mw"])
        self.assertFalse(snap["telemetry"]["valid"]["gpc_mhz"])

    def test_v1_offsets_byte_stable_across_version_bump(self):
        # Same counter state in a v1 buffer and a v2 buffer must parse to
        # identical v1 fields (klog.rs test snapshot_version_bump_keeps_v1_offsets_byte_stable).
        v1 = rls.parse_snapshot(build_v1_snapshot())
        v2 = rls.parse_snapshot(build_v2_snapshot())
        for key in (
            "magic", "enabled", "sample_every", "window_start_100ns",
            "read_time_100ns", "qpc_frequency", "submits_total",
            "mm_map_calls_total", "vblank_wait_count", "tlb_flushes_total",
        ):
            self.assertEqual(v1[key], v2[key], key)
        self.assertEqual(v1["latency"], v2["latency"])
        self.assertNotEqual(v1["version"], v2["version"])


class DerivedMetricsTests(unittest.TestCase):
    def test_rates_and_averages(self):
        snap = rls.parse_snapshot(build_v1_snapshot())
        d = rls.derive_metrics(snap)
        # window = (25_000_000 - 5_000_000) / 10^7 = 2.0 s
        self.assertAlmostEqual(d["window_seconds"], 2.0)
        self.assertAlmostEqual(d["tlb_flushes_per_sec"], 10.0)  # 20 / 2 s
        self.assertAlmostEqual(d["mm_map_calls_per_submit"], 0.4)  # 40 / 100
        self.assertAlmostEqual(d["latency_avg"]["submit_cpu_ns"], 110.0)
        self.assertAlmostEqual(d["latency_avg"]["present_to_flip_complete_us"], 110.0)

    def test_zero_window_and_zero_counts_are_none_not_crash(self):
        buf = bytearray(build_v1_snapshot())
        struct.pack_into("<Q", buf, 0x10, 25_000_000)  # window == read_time
        struct.pack_into("<Q", buf, 0x28, 0)  # submits_total = 0
        struct.pack_into("<Q", buf, 0x50, 0)  # submit_cpu samples = 0
        d = rls.derive_metrics(rls.parse_snapshot(bytes(buf)))
        self.assertEqual(d["window_seconds"], 0.0)
        self.assertIsNone(d["tlb_flushes_per_sec"])
        self.assertIsNone(d["mm_map_calls_per_submit"])
        self.assertIsNone(d["latency_avg"]["submit_cpu_ns"])
        self.assertAlmostEqual(d["latency_avg"]["state_lock_wait_ns"], 110.0)


class RingModel:
    """Python port of klog.rs KlogBuf + read_into (klog.rs:13-133) - the
    oracle for the reader-side reassembly tests. Mirrors the Rust exactly:
    push writes at head with wrap; read_into returns the most recent
    min(total, CAP, out_len) bytes oldest-to-newest."""

    def __init__(self, cap=rls.KLOG_CAP):
        self.cap = cap
        self.head = 0
        self.total = 0
        self.data = bytearray(cap)

    def push(self, blob: bytes):
        for b in blob:
            self.data[self.head] = b
            self.head = (self.head + 1) % self.cap
            self.total += 1

    def read_into(self, out_len: int) -> bytes:
        used = min(self.total, self.cap)
        n = min(used, out_len)
        if n == 0:
            return b""
        if self.total <= self.cap:
            start = used - n
        else:
            start = (self.head + self.cap - n) % self.cap
        first = min(self.cap - start, n)
        out = bytes(self.data[start : start + first])
        if first < n:
            out += bytes(self.data[: n - first])
        return out


def klog_record(ms, tag, a=1, b=2, c=3, d=4):
    """One klog.rs record() line: '<ms 8 hex> <tag> a=.. b=.. c=.. d=..\\n'."""
    return f"0x{ms:08x} {tag} a=0x{a:08x} b=0x{b:08x} c=0x{c:08x} d=0x{d:08x}\n".encode()


class KlogReassemblyTests(unittest.TestCase):
    def test_linear_ring_reads_complete(self):
        ring = RingModel()
        stream = b"".join(klog_record(i, f"Tag{i}") for i in range(50))
        ring.push(stream)
        raw = ring.read_into(rls.KLOG_CAP)
        self.assertEqual(raw, stream)
        lines, dropped = rls.split_klog_lines(raw, possibly_truncated=len(raw) >= rls.KLOG_CAP)
        self.assertFalse(dropped)
        self.assertEqual(len(lines), 50)
        self.assertEqual(lines[0], stream.split(b"\n")[0].decode())
        self.assertEqual(lines[-1], stream.split(b"\n")[-2].decode())

    def test_wrapped_ring_drops_first_partial_line(self):
        ring = RingModel(cap=256)
        # Push well past capacity so the ring wraps mid-line.
        stream = b"".join(klog_record(i, f"T{i:03d}", a=i) for i in range(40))
        ring.push(stream)
        self.assertGreater(ring.total, 256)
        raw = ring.read_into(256)
        self.assertEqual(len(raw), 256)
        # Kernel reassembles oldest-to-newest; the window starts mid-line.
        expected_tail = stream[-256:]
        self.assertEqual(raw, expected_tail)
        lines, dropped = rls.split_klog_lines(raw, possibly_truncated=True)
        self.assertTrue(dropped)
        # Every remaining line must be a complete record line from the stream.
        stream_lines = [ln for ln in stream.decode().split("\n") if ln]
        self.assertTrue(lines)
        for ln in lines:
            self.assertIn(ln, stream_lines)
        # And they are the NEWEST lines, in order.
        self.assertEqual(lines, stream_lines[-len(lines):])
        # The dropped first partial is a suffix of some stream line.
        first_partial = raw.split(b"\n")[0].decode()
        self.assertTrue(any(sl.endswith(first_partial) for sl in stream_lines))

    def test_exactly_full_ring_is_conservatively_flagged(self):
        # total == CAP exactly: bytes returned == buffer size, reader cannot
        # distinguish from wrapped -> flags truncated, drops first line.
        ring = RingModel(cap=256)
        line = klog_record(1, "Only")
        ring.push(line * (256 // len(line)))
        while ring.total < 256:
            ring.push(b"x")
        raw = ring.read_into(256)
        self.assertEqual(len(raw), 256)
        lines, dropped = rls.split_klog_lines(raw, possibly_truncated=True)
        self.assertTrue(dropped)

    def test_small_read_returns_most_recent_bytes(self):
        # Kernel behavior pin (reader always uses a CAP buffer, but the
        # model documents why a smaller buffer would lose the oldest lines).
        ring = RingModel(cap=256)
        stream = b"".join(klog_record(i, f"T{i}") for i in range(30))
        ring.push(stream)
        raw = ring.read_into(100)
        self.assertEqual(raw, stream[-100:])

    def test_empty_ring(self):
        lines, dropped = rls.split_klog_lines(b"", possibly_truncated=False)
        self.assertEqual(lines, [])
        self.assertFalse(dropped)

    def test_final_line_without_newline_is_kept(self):
        lines, dropped = rls.split_klog_lines(b"abc\ndef", possibly_truncated=False)
        self.assertEqual(lines, ["abc", "def"])
        self.assertFalse(dropped)

    def test_invalid_utf8_is_replaced_not_fatal(self):
        lines, _ = rls.split_klog_lines(b"ok\xff\xfe line\nnext\n", False)
        self.assertEqual(len(lines), 2)
        self.assertIn("\ufffd", lines[0])
        self.assertEqual(lines[1], "next")

    def test_crlf_tolerated(self):
        lines, _ = rls.split_klog_lines(b"a\r\nb\r\n", False)
        self.assertEqual(lines, ["a", "b"])


class KlogFileTests(unittest.TestCase):
    def test_missing_file(self):
        with tempfile.TemporaryDirectory() as td:
            info = rls.read_klog_file(Path(td) / "nope.txt")
        self.assertFalse(info["present"])
        self.assertEqual(info["lines"], [])

    def test_small_file_reads_clean(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "nvwin_klog.txt"
            p.write_bytes(klog_record(1, "A") + klog_record(2, "B"))
            info = rls.read_klog_file(p)
        self.assertTrue(info["present"])
        self.assertFalse(info["ring_wrapped_suspected"])
        self.assertEqual(len(info["lines"]), 2)

    def test_cap_sized_file_flags_suspected_wrap(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "nvwin_klog.txt"
            p.write_bytes(b"x" * rls.KLOG_CAP)
            info = rls.read_klog_file(p)
        self.assertTrue(info["present"])
        self.assertTrue(info["ring_wrapped_suspected"])


class CliTests(unittest.TestCase):
    def run_main(self, argv):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = rls.main(argv)
        return rc, buf.getvalue()

    def test_self_test_flag(self):
        rc, out = self.run_main(["--self-test"])
        self.assertEqual(rc, 0)
        self.assertIn("self-test PASS [V]", out)

    def test_unknown_argument_exits_2(self):
        with self.assertRaises(SystemExit) as ctx:
            rls.resolve_args(["--bogus"])
        self.assertEqual(ctx.exception.code, 2)

    def test_perf_control_word_parsing(self):
        args = rls.resolve_args(["--perf-control", "0x4"])
        self.assertEqual(args.perf_control_word, 4)
        args = rls.resolve_args(["--perf-control", "7"])
        self.assertEqual(args.perf_control_word, 7)
        self.assertEqual(rls.resolve_args(["--perf-clear"]).perf_control_word, 4)
        self.assertEqual(rls.resolve_args(["--perf-enable"]).perf_control_word, 3)
        self.assertEqual(rls.resolve_args(["--perf-disable"]).perf_control_word, 1)
        self.assertIsNone(rls.resolve_args([]).perf_control_word)
        with self.assertRaises(SystemExit):
            rls.resolve_args(["--perf-control", "notanumber"])

    def test_clear_klog_choices(self):
        self.assertEqual(rls.resolve_args(["--clear-klog", "before"]).clear_klog, "before")
        self.assertEqual(rls.resolve_args(["--clear-klog", "after"]).clear_klog, "after")
        self.assertIsNone(rls.resolve_args([]).clear_klog)
        with self.assertRaises(SystemExit):
            rls.resolve_args(["--clear-klog", "sideways"])

    def test_tail_must_be_non_negative(self):
        with self.assertRaises(SystemExit):
            rls.resolve_args(["--tail", "-1"])

    def test_klog_only_perf_only_mutually_exclusive(self):
        with self.assertRaises(SystemExit):
            rls.resolve_args(["--klog-only", "--perf-only"])

    class _FakeKernel32:
        def CloseHandle(self, handle):
            return True

    def _patch_device(self, klog_bytes=b"", snapshot=None, fail_open=False):
        """Monkeypatch the device layer; returns a cleanup restorer."""
        saved = {
            name: getattr(rls, name)
            for name in (
                "open_admin_device", "read_klog", "clear_klog",
                "read_perf_snapshot", "perf_control",
            )
        }
        calls = []

        if fail_open:
            def fake_open(path):
                raise rls.LiveStateError("CreateFileW failed: err=2", code=1)
        else:
            def fake_open(path):
                return self._FakeKernel32(), 0x1234

        def fake_read_klog(k32, handle):
            calls.append("read_klog")
            return klog_bytes

        def fake_clear_klog(k32, handle):
            calls.append("clear_klog")

        def fake_read_perf(k32, handle):
            calls.append("read_perf")
            return snapshot if snapshot is not None else build_v2_snapshot()

        def fake_perf_control(k32, handle, word):
            calls.append(("perf_control", word))

        rls.open_admin_device = fake_open
        rls.read_klog = fake_read_klog
        rls.clear_klog = fake_clear_klog
        rls.read_perf_snapshot = fake_read_perf
        rls.perf_control = fake_perf_control

        def restore():
            for name, fn in saved.items():
                setattr(rls, name, fn)

        return calls, restore

    def test_json_report_with_fake_device(self):
        klog = klog_record(1, "StartDevice") + klog_record(2, "Submit")
        calls, restore = self._patch_device(klog_bytes=klog)
        self.addCleanup(restore)
        with tempfile.TemporaryDirectory() as td:
            rc, out = self.run_main(["--json", "--klog-file", str(Path(td) / "missing.txt")])
        self.assertEqual(rc, 0)
        doc = json.loads(out)
        self.assertEqual(doc["schema"], 1)
        self.assertEqual(doc["perf"]["version"], 2)
        self.assertEqual(doc["perf"]["telemetry"]["gpc_mhz"], 2450)
        self.assertTrue(doc["perf"]["telemetry"]["valid"]["gpc_mhz"])
        self.assertEqual(doc["perf"]["submits_total"], 100)
        self.assertIn("derived", doc["perf"])
        self.assertEqual(doc["klog"]["lines"], [
            "0x00000001 StartDevice a=0x00000001 b=0x00000002 c=0x00000003 d=0x00000004",
            "0x00000002 Submit a=0x00000001 b=0x00000002 c=0x00000003 d=0x00000004",
        ])
        self.assertFalse(doc["klog"]["truncated"])
        self.assertFalse(doc["klog_file"]["present"])
        self.assertIn("read_klog", calls)
        self.assertIn("read_perf", calls)

    def test_human_report_has_units_and_valid_flags(self):
        calls, restore = self._patch_device(klog_bytes=klog_record(1, "A"))
        self.addCleanup(restore)
        with tempfile.TemporaryDirectory() as td:
            rc, out = self.run_main(["--klog-file", str(Path(td) / "missing.txt")])
        self.assertEqual(rc, 0)
        self.assertIn("MHz", out)
        self.assertIn("62.3 C", out)
        self.assertIn("345.0 W", out)
        self.assertIn("ns", out)
        self.assertIn("valid", out)
        self.assertIn("klog ring", out)
        self.assertIn("not present", out)

    def test_control_and_clear_ordering(self):
        calls, restore = self._patch_device(klog_bytes=b"")
        self.addCleanup(restore)
        with tempfile.TemporaryDirectory() as td:
            rc, _ = self.run_main([
                "--perf-clear", "--clear-klog", "after",
                "--klog-file", str(Path(td) / "missing.txt"),
            ])
        self.assertEqual(rc, 0)
        self.assertIn(("perf_control", 4), calls)
        self.assertEqual(calls[-1], "clear_klog")  # after the reads
        self.assertLess(calls.index(("perf_control", 4)), calls.index("read_perf"))

    def test_clear_before(self):
        calls, restore = self._patch_device(klog_bytes=b"")
        self.addCleanup(restore)
        with tempfile.TemporaryDirectory() as td:
            rc, _ = self.run_main([
                "--clear-klog", "before", "--klog-file", str(Path(td) / "m.txt"),
            ])
        self.assertEqual(rc, 0)
        self.assertEqual(calls[0], "clear_klog")

    def test_device_open_failure_exit_code(self):
        calls, restore = self._patch_device(fail_open=True)
        self.addCleanup(restore)
        rc, _ = self.run_main([])
        self.assertEqual(rc, 1)

    def test_ioctl_failure_exit_code(self):
        calls, restore = self._patch_device()
        self.addCleanup(restore)

        def failing_read(k32, handle):
            raise rls.LiveStateError("DeviceIoControl failed: err=87", code=2)

        rls.read_perf_snapshot = failing_read
        rc, _ = self.run_main([])
        self.assertEqual(rc, 2)

    def test_parse_failure_exit_code(self):
        calls, restore = self._patch_device(snapshot=b"garbage-garbage")
        self.addCleanup(restore)
        rc, _ = self.run_main([])
        self.assertEqual(rc, 3)

    def test_klog_only_skips_perf(self):
        calls, restore = self._patch_device(klog_bytes=klog_record(1, "A"))
        self.addCleanup(restore)
        with tempfile.TemporaryDirectory() as td:
            rc, out = self.run_main(["--klog-only", "--json", "--klog-file", str(Path(td) / "m.txt")])
        self.assertEqual(rc, 0)
        doc = json.loads(out)
        self.assertIsNone(doc["perf"])
        self.assertNotIn("read_perf", calls)

    def test_tail_limits_json_lines(self):
        klog = b"".join(klog_record(i, f"T{i}") for i in range(10))
        calls, restore = self._patch_device(klog_bytes=klog)
        self.addCleanup(restore)
        with tempfile.TemporaryDirectory() as td:
            rc, out = self.run_main(["--json", "--tail", "3", "--klog-file", str(Path(td) / "m.txt")])
        self.assertEqual(rc, 0)
        doc = json.loads(out)
        self.assertEqual(len(doc["klog"]["lines"]), 3)
        self.assertIn("T7", doc["klog"]["lines"][0])


if __name__ == "__main__":
    unittest.main()
