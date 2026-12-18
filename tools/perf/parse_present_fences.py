#!/usr/bin/env python3
"""Present/flip fence timing parser for nvdriver-windows perf stage logs.

Stdlib-only, fully offline. Reads per-frame present records (JSONL or CSV) as
produced during live-test-plan stages 2-4 (see tools/perf/README.md) and prints
frame-time and flip-completion statistics.

Record fields (JSON object per line, or CSV header row):
  frame      int    frame index (monotonic)
  present_ms float  present call timestamp, milliseconds
  flip_ms    float  optional flip/scanout-completion timestamp, milliseconds
  fence      int    optional present-fence value

Usage:
  python tools/perf/parse_present_fences.py presents.jsonl
  python tools/perf/parse_present_fences.py presents.csv
  python tools/perf/parse_present_fences.py --self-test     # offline [V] check

Evidence: output produced from a real test run is [H]/VFIO-VM evidence; output
from --self-test is offline [V]. Never claim live verification not actually run.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import sys
from pathlib import Path


def _percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return float("nan")
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    rank = (len(sorted_vals) - 1) * (pct / 100.0)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return sorted_vals[int(rank)]
    frac = rank - lo
    return sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac


def load_records(path: Path) -> list[dict]:
    text = path.read_text(encoding="utf-8-sig").splitlines()
    lines = [ln for ln in text if ln.strip()]
    if not lines:
        raise ValueError(f"no records in {path}")
    first = lines[0].lstrip()
    records: list[dict] = []
    if first.startswith("{"):
        for ln in lines:
            records.append(json.loads(ln))
    else:
        for row in csv.DictReader(lines):
            rec = {}
            for key, val in row.items():
                if val is None or val == "":
                    continue
                key = (key or "").strip()
                if key in ("frame", "fence"):
                    rec[key] = int(val)
                elif key in ("present_ms", "flip_ms"):
                    rec[key] = float(val)
                else:
                    rec[key] = val
            records.append(rec)
    for rec in records:
        if "present_ms" not in rec:
            raise ValueError(f"record missing present_ms: {rec!r}")
    records.sort(key=lambda r: (r.get("frame", 0), r["present_ms"]))
    return records


def summarize(records: list[dict]) -> dict:
    presents = [r["present_ms"] for r in records]
    frame_times = [b - a for a, b in zip(presents, presents[1:]) if b >= a]
    flip_lats = [
        r["flip_ms"] - r["present_ms"]
        for r in records
        if "flip_ms" in r and r["flip_ms"] >= r["present_ms"]
    ]
    out = {
        "frames": len(records),
        "span_ms": (presents[-1] - presents[0]) if len(presents) > 1 else 0.0,
    }
    if frame_times:
        ft = sorted(frame_times)
        mean = sum(ft) / len(ft)
        out.update(
            frame_time_mean_ms=round(mean, 3),
            frame_time_p50_ms=round(_percentile(ft, 50), 3),
            frame_time_p95_ms=round(_percentile(ft, 95), 3),
            frame_time_p99_ms=round(_percentile(ft, 99), 3),
            frame_time_max_ms=round(ft[-1], 3),
            fps_mean=round(1000.0 / mean, 2) if mean > 0 else None,
            fps_1pct_low=round(1000.0 / _percentile(ft, 99), 2)
            if _percentile(ft, 99) > 0
            else None,
        )
    if flip_lats:
        fl = sorted(flip_lats)
        out.update(
            flip_latency_mean_ms=round(sum(fl) / len(fl), 3),
            flip_latency_p95_ms=round(_percentile(fl, 95), 3),
            flip_latency_max_ms=round(fl[-1], 3),
        )
    return out


def self_test() -> int:
    """Offline [V]: synthetic 60 fps stream with known stats must parse exactly."""
    import tempfile

    records = []
    t = 1000.0
    for i in range(121):  # 120 intervals at 16.666.. ms -> 60 fps
        records.append({"frame": i, "present_ms": round(t, 3), "flip_ms": round(t + 4.0, 3), "fence": i})
        t += 1000.0 / 60.0
    with tempfile.TemporaryDirectory() as td:
        p = Path(td) / "synth.jsonl"
        p.write_text("\n".join(json.dumps(r) for r in records), encoding="utf-8")
        loaded = load_records(p)
        stats = summarize(loaded)
    assert stats["frames"] == 121, stats
    assert abs(stats["frame_time_mean_ms"] - 1000.0 / 60.0) < 0.01, stats
    assert abs(stats["fps_mean"] - 60.0) < 0.05, stats
    assert abs(stats["flip_latency_mean_ms"] - 4.0) < 0.001, stats
    # CSV path
    with tempfile.TemporaryDirectory() as td:
        p = Path(td) / "synth.csv"
        p.write_text(
            "frame,present_ms,flip_ms,fence\n"
            + "\n".join(f"{r['frame']},{r['present_ms']},{r['flip_ms']},{r['fence']}" for r in records),
            encoding="utf-8",
        )
        stats_csv = summarize(load_records(p))
    assert stats_csv["frames"] == 121, stats_csv
    assert abs(stats_csv["fps_mean"] - 60.0) < 0.05, stats_csv
    print("self-test PASS [V]: JSONL + CSV paths, 60 fps synthetic stream, flip latency 4 ms")
    return 0


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("log", nargs="?", type=Path, help="JSONL or CSV present-record log")
    ap.add_argument("--self-test", action="store_true", help="run the offline [V] self-test")
    ap.add_argument("--json", action="store_true", help="emit stats as JSON")
    args = ap.parse_args(argv)
    if args.self_test:
        return self_test()
    if not args.log:
        ap.error("log path required unless --self-test")
    stats = summarize(load_records(args.log))
    if args.json:
        print(json.dumps(stats, indent=2))
    else:
        for key, val in stats.items():
            print(f"{key}: {val}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
