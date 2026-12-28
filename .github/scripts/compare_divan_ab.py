#!/usr/bin/env python3
"""Run interleaved A/B divan benchmarks between base and head binaries.

Compares per-benchmark medians across multiple alternating rounds on the same
CI runner so shared-VM CPU variance cancels out. Writes a Markdown summary
table to $GITHUB_STEP_SUMMARY (when set) and exits non-zero only if a
benchmark regresses beyond both the relative and absolute thresholds in a
majority of rounds.
"""

from __future__ import annotations

import os
import re
import statistics
import subprocess
import sys
from pathlib import Path

UNIT_TO_NS = {
    "ns": 1.0,
    "µs": 1_000.0,
    "us": 1_000.0,
    "ms": 1_000_000.0,
    "s": 1_000_000_000.0,
}

# Matches lines emitted by divan, e.g.:
# ├─ bench_45_scalar_subquery_correlated_where_agg_500_rows  10.31 ms │ 10.77 ms │ 10.64 ms │ ...
ROW_RE = re.compile(
    r"^[├╰]─\s+(\S+)\s+"
    r"([0-9.]+)\s*(ns|µs|us|ms|s)\s*│\s*"
    r"([0-9.]+)\s*(ns|µs|us|ms|s)\s*│\s*"
    r"([0-9.]+)\s*(ns|µs|us|ms|s)"
)


def parse_medians(output: str) -> dict[str, float]:
    medians: dict[str, float] = {}
    for line in output.splitlines():
        m = ROW_RE.match(line.strip())
        if not m:
            continue
        name = m.group(1)
        med_val = float(m.group(6))
        med_unit = m.group(7)
        medians[name] = med_val * UNIT_TO_NS[med_unit]
    return medians


def fmt_ns(ns: float) -> str:
    if ns >= 1_000_000.0:
        return f"{ns / 1_000_000.0:.3f} ms"
    if ns >= 1_000.0:
        return f"{ns / 1_000.0:.2f} µs"
    return f"{ns:.0f} ns"


def run_bench(binary: str, sample_count: int) -> dict[str, float]:
    cmd = [
        binary,
        "--bench",
        "--color",
        "never",
        "--sample-count",
        str(sample_count),
        "--sample-size",
        "1",
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
    medians = parse_medians(proc.stdout)
    if not medians:
        raise RuntimeError(f"No divan benchmark rows parsed from {binary}:\n{proc.stdout}")
    return medians


def main() -> int:
    if len(sys.argv) != 3:
        print(f"usage: {sys.argv[0]} <base_bin> <head_bin>", file=sys.stderr)
        return 2

    base_bin, head_bin = sys.argv[1], sys.argv[2]
    rounds = int(os.environ.get("BENCH_ROUNDS", "3"))
    sample_count = int(os.environ.get("BENCH_SAMPLE_COUNT", "10"))
    rel_limit = float(os.environ.get("BENCH_REL_THRESHOLD", "1.15"))
    persistent_rel_limit = float(os.environ.get("BENCH_PERSISTENT_REL_THRESHOLD", "1.25"))
    warn_rel_limit = float(os.environ.get("BENCH_WARN_REL_THRESHOLD", "1.07"))
    abs_floor_ns = float(os.environ.get("BENCH_ABS_FLOOR_US", "50")) * 1_000.0

    base_samples: dict[str, list[float]] = {}
    head_samples: dict[str, list[float]] = {}

    for r in range(1, rounds + 1):
        print(f"=== Round {r}/{rounds}: base ===")
        b = run_bench(base_bin, sample_count)
        print(f"  parsed {len(b)} benches")
        for k, v in b.items():
            base_samples.setdefault(k, []).append(v)

        print(f"=== Round {r}/{rounds}: head ===")
        h = run_bench(head_bin, sample_count)
        print(f"  parsed {len(h)} benches")
        for k, v in h.items():
            head_samples.setdefault(k, []).append(v)

    majority = (rounds // 2) + 1
    common = sorted(set(base_samples) & set(head_samples))
    new_benches = sorted(set(head_samples) - set(base_samples))

    rows: list[tuple[str, float, float, float, str]] = []
    regressions: list[str] = []
    warnings: list[str] = []

    for name in common:
        bs = base_samples[name]
        hs = head_samples[name]
        b_med = statistics.median(bs)
        h_med = statistics.median(hs)
        limit = persistent_rel_limit if "persistent" in name else rel_limit

        round_hits = sum(
            1
            for bv, hv in zip(bs, hs)
            if hv > bv * limit and (hv - bv) > abs_floor_ns
        )
        warn_hits = sum(
            1
            for bv, hv in zip(bs, hs)
            if hv > bv * warn_rel_limit and (hv - bv) > abs_floor_ns
        )
        ratio = h_med / b_med if b_med > 0 else 1.0
        if round_hits >= majority and h_med > b_med * limit and (h_med - b_med) > abs_floor_ns:
            status = f"FAIL ({round_hits}/{rounds})"
            regressions.append(name)
        elif warn_hits >= majority and h_med > b_med * warn_rel_limit and (h_med - b_med) > abs_floor_ns:
            status = f"WARN +{((ratio - 1) * 100):.0f}% ({warn_hits}/{rounds})"
            warnings.append(name)
        elif ratio <= 0.85 and (b_med - h_med) > abs_floor_ns:
            status = f"{b_med / h_med:.2f}x faster"
        else:
            status = "ok"
        rows.append((name, b_med, h_med, ratio, status))

    md_lines = [
        "### Benchmark A/B vs base (`divan`, interleaved)",
        f"- Rounds: `{rounds}`, sample-count: `{sample_count}`, fail: `>{(rel_limit - 1)*100:.0f}%` (`>{(persistent_rel_limit - 1)*100:.0f}%` persistent), warn: `>{(warn_rel_limit - 1)*100:.0f}%`, abs floor: `>{abs_floor_ns/1000:.0f} µs` in `≥{majority}/{rounds}` rounds",
        "",
        "| Benchmark | Base median | Head median | Ratio | Status |",
        "| --- | ---: | ---: | ---: | --- |",
    ]
    for name, b_med, h_med, ratio, status in rows:
        md_lines.append(
            f"| `{name}` | {fmt_ns(b_med)} | {fmt_ns(h_med)} | {ratio:.2f}x | {status} |"
        )
    for name in new_benches:
        h_med = statistics.median(head_samples[name])
        md_lines.append(f"| `{name}` | *(new)* | {fmt_ns(h_med)} | — | new |")

    summary = "\n".join(md_lines) + "\n"
    print("\n" + summary)

    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        with Path(summary_path).open("a", encoding="utf-8") as f:
            f.write(summary)

    if warnings:
        print(f"PERF WARNINGS ({len(warnings)}): {', '.join(warnings)}", file=sys.stderr)
    if regressions:
        print(f"REGRESSIONS DETECTED ({len(regressions)}): {', '.join(regressions)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
