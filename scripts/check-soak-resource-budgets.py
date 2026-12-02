#!/usr/bin/env python3
"""Verify P20 long-soak resource budgets from immutable TSV evidence."""
from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
from pathlib import Path


def read_rows(path: Path) -> list[tuple[int, int, int, float]]:
    rows: list[tuple[int, int, int, float]] = []
    for line_no, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        if line_no == 1 and line.strip() == "epoch\tpid\trss_bytes\tcpu_pct":
            continue
        parts = line.split("\t")
        if len(parts) != 4:
            raise ValueError(f"{path}:{line_no}: expected epoch, pid, rss_bytes, cpu_pct")
        epoch, pid, rss, cpu = int(parts[0]), int(parts[1]), int(parts[2]), float(parts[3])
        if epoch <= 0 or pid <= 1 or rss <= 0 or not math.isfinite(cpu) or cpu < 0:
            raise ValueError(f"{path}:{line_no}: invalid resource sample")
        rows.append((epoch, pid, rss, cpu))
    return rows


def linear_slope_mb_per_hour(rows: list[tuple[int, int, int, float]]) -> float:
    first = rows[0][0]
    xs = [(row[0] - first) / 3600.0 for row in rows]
    ys = [row[2] / (1024.0 * 1024.0) for row in rows]
    xbar = statistics.fmean(xs)
    ybar = statistics.fmean(ys)
    denominator = sum((x - xbar) ** 2 for x in xs)
    if denominator == 0:
        raise ValueError("resource samples have no elapsed-time spread")
    return sum((x - xbar) * (y - ybar) for x, y in zip(xs, ys)) / denominator


def per_process_slopes(rows: list[tuple[int, int, int, float]]) -> list[tuple[int, int, float]]:
    """Return (pid, sample_count, slope) for PID lifetimes with >=10m span.

    The soak deliberately SIGKILL/restarts the daemon hourly. A single global
    RSS regression would mistake a healthy process restart (RSS returning to
    baseline) for a negative memory slope and could hide a leak within each
    process lifetime. Evaluate every meaningful PID segment independently.
    """
    by_pid: dict[int, list[tuple[int, int, int, float]]] = {}
    for row in rows:
        by_pid.setdefault(row[1], []).append(row)
    result: list[tuple[int, int, float]] = []
    for pid, segment in by_pid.items():
        segment.sort(key=lambda row: row[0])
        if len(segment) < 3 or segment[-1][0] - segment[0][0] < 600:
            continue
        result.append((pid, len(segment), linear_slope_mb_per_hour(segment)))
    return result


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--evidence-dir", required=True, type=Path)
    parser.add_argument("--duration-hours", required=True, type=int)
    parser.add_argument("--idle-window-secs", type=int, default=300)
    parser.add_argument("--max-idle-rss-mb", type=float, default=100.0)
    parser.add_argument("--max-idle-cpu-percent", type=float, default=2.0)
    parser.add_argument("--max-rss-slope-mb-per-hour", type=float, default=1.0)
    args = parser.parse_args()

    try:
        daemon = read_rows(args.evidence_dir / "daemon_resources.tsv")
        idle = read_rows(args.evidence_dir / "idle_resource_samples.tsv")
        meta = json.loads((args.evidence_dir / "idle_budget.json").read_text(encoding="utf-8"))
        run_meta = (args.evidence_dir / "metadata.txt").read_text(encoding="utf-8")
        actual = int(next(line.split("=", 1)[1] for line in run_meta.splitlines() if line.startswith("actual_duration_seconds=")))
    except (OSError, ValueError, StopIteration, json.JSONDecodeError) as exc:
        print(f"FAIL: incomplete or invalid resource evidence: {exc}", file=sys.stderr)
        return 2

    failures: list[str] = []
    if len(daemon) < 2:
        failures.append("at least two daemon resource samples are required")
    if actual < args.duration_hours * 3600:
        failures.append(f"soak duration {actual}s is shorter than target {args.duration_hours * 3600}s")
    if meta.get("app_count", 0) < 10:
        failures.append(f"idle window had only {meta.get('app_count')} active apps; expected at least 10")
    if meta.get("live_jobs") != 0:
        failures.append(f"idle window began with {meta.get('live_jobs')} live jobs")
    if len(idle) < max(5, int(args.idle_window_secs / 60)):
        failures.append(f"idle window has too few samples: {len(idle)}")
    idle_span = idle[-1][0] - idle[0][0] if len(idle) >= 2 else 0
    if idle_span < args.idle_window_secs:
        failures.append(f"idle samples span {idle_span}s, shorter than the {args.idle_window_secs}s requirement")

    if len(daemon) >= 2:
        slope = linear_slope_mb_per_hour(daemon)
        pid_slopes = per_process_slopes(daemon)
    else:
        slope = float("inf")
        pid_slopes = []
    if not pid_slopes:
        failures.append("no daemon PID lifetime contains at least 10 minutes of resource samples")
    worst_pid_slope = max((item[2] for item in pid_slopes), default=float("inf"))
    idle_rss_mb = max((row[2] for row in idle), default=0) / (1024.0 * 1024.0)
    idle_cpu = statistics.fmean(row[3] for row in idle) if idle else float("inf")
    if slope >= args.max_rss_slope_mb_per_hour:
        failures.append(f"global RSS slope {slope:.3f} MB/h is not below {args.max_rss_slope_mb_per_hour:.3f} MB/h")
    if worst_pid_slope >= args.max_rss_slope_mb_per_hour:
        failures.append(f"worst per-process RSS slope {worst_pid_slope:.3f} MB/h is not below {args.max_rss_slope_mb_per_hour:.3f} MB/h")
    if idle_rss_mb >= args.max_idle_rss_mb:
        failures.append(f"idle RSS peak {idle_rss_mb:.2f} MiB is not below {args.max_idle_rss_mb:.2f} MiB")
    if idle_cpu >= args.max_idle_cpu_percent:
        failures.append(f"idle CPU mean {idle_cpu:.3f}% is not below {args.max_idle_cpu_percent:.3f}% of one core")

    summary = {
        "duration_hours_target": args.duration_hours,
        "actual_duration_seconds": actual,
        "daemon_samples": len(daemon),
        "rss_slope_mb_per_hour": round(slope, 4),
        "per_process_rss_slopes_mb_per_hour": [
            {"pid": pid, "samples": count, "slope": round(value, 4)}
            for pid, count, value in pid_slopes
        ],
        "worst_per_process_rss_slope_mb_per_hour": round(worst_pid_slope, 4),
        "idle_samples": len(idle),
        "idle_span_seconds": idle_span,
        "idle_app_count": meta.get("app_count"),
        "idle_live_jobs": meta.get("live_jobs"),
        "idle_rss_peak_mib": round(idle_rss_mb, 3),
        "idle_cpu_mean_percent_one_core": round(idle_cpu, 4),
        "passed": not failures,
        "failures": failures,
    }
    (args.evidence_dir / "resource_budget_summary.json").write_text(
        json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
