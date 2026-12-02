#!/usr/bin/env python3
"""Deterministic unit checks for P20 soak resource budget qualification."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
CHECKER = ROOT / "check-soak-resource-budgets.py"
HOUR = 3600
DURATION = 72 * HOUR


def write_fixture(directory: Path, slope_mb_per_hour: float) -> None:
    started = 1_730_000_000
    daemon = ["epoch\tpid\trss_bytes\tcpu_pct"]
    # Restart the synthetic process every six hours. Each process lifetime
    # grows at the requested slope; a global regression alone could hide this.
    samples_per_pid = 72
    interval = 300
    for index in range((DURATION // interval) + 1):
        epoch = started + index * interval
        pid = 100 + index // samples_per_pid
        elapsed_hours = (index % samples_per_pid) * interval / HOUR
        rss_mb = 70.0 + elapsed_hours * slope_mb_per_hour
        daemon.append(f"{epoch}\t{pid}\t{int(rss_mb * 1024 * 1024)}\t0.1")
    (directory / "daemon_resources.tsv").write_text("\n".join(daemon) + "\n")

    idle = ["epoch\tpid\trss_bytes\tcpu_pct"]
    for index in range(31):
        idle.append(f"{started + index * 10}\t100\t{90 * 1024 * 1024}\t1.0")
    (directory / "idle_resource_samples.tsv").write_text("\n".join(idle) + "\n")
    (directory / "idle_budget.json").write_text(json.dumps({
        "app_count": 10,
        "live_jobs": 0,
        "window_seconds": 300,
        "started_at": "2026-11-24T00:00:00Z",
        "completed_at": "2026-11-24T00:05:00Z",
    }))
    (directory / "metadata.txt").write_text(
        f"actual_duration_seconds={DURATION}\nsoak_target_duration_seconds={DURATION}\n"
    )


def run(directory: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(CHECKER), "--evidence-dir", str(directory),
         "--duration-hours", "72", "--idle-window-secs", "300"],
        text=True,
        capture_output=True,
        check=False,
    )


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="p20-soak-budget-test-") as temporary:
        directory = Path(temporary)
        write_fixture(directory, 0.5)
        good = run(directory)
        if good.returncode != 0:
            print("FAIL: valid 72-hour evidence was rejected", good.stdout, good.stderr)
            return 1
        summary = json.loads((directory / "resource_budget_summary.json").read_text())
        if summary["worst_per_process_rss_slope_mb_per_hour"] >= 1.0:
            print("FAIL: per-process slope was not measured correctly", summary)
            return 1

        write_fixture(directory, 2.0)
        bad = run(directory)
        if bad.returncode == 0:
            print("FAIL: a >1 MiB/h per-process RSS leak passed qualification")
            return 1
        summary = json.loads((directory / "resource_budget_summary.json").read_text())
        if not any("per-process RSS slope" in failure for failure in summary["failures"]):
            print("FAIL: leak failure did not identify the per-process slope", summary)
            return 1

        write_fixture(directory, 0.5)
        (directory / "idle_budget.json").write_text(json.dumps({"app_count": 10, "live_jobs": 0}))
        idle_rows = (directory / "idle_resource_samples.tsv").read_text().splitlines()
        (directory / "idle_resource_samples.tsv").write_text("\n".join(idle_rows[:6]) + "\n")
        short_idle = run(directory)
        if short_idle.returncode == 0:
            print("FAIL: short idle preflight passed the 5-minute requirement")
            return 1

    print("PASS: valid 72-hour evidence accepted; process-lifetime leak and short idle window rejected")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
