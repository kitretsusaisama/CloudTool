#!/usr/bin/env python3
"""Update committed benchmark baselines from real BENCH_RESULT output."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

RESULT = re.compile(r"^BENCH_RESULT\s+([a-z0-9_]+)=([0-9]+)\s*$", re.MULTILINE)
REQUIRED = {
    "state_transitions",
    "cli_cold_start",
    "engine_idle_tick",
    "engine_dispatch_100",
    "engine_dispatch_1000",
    "reconcile_derive_1",
    "reconcile_derive_1000",
}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--baselines", default=Path("benchmarks/baselines.json"), type=Path)
    parser.add_argument("--commit", help="full git commit hash; defaults to HEAD")
    parser.add_argument("--confirm-baseline-update", action="store_true")
    args = parser.parse_args()

    if not args.confirm_baseline_update:
        print("refusing to update baselines without --confirm-baseline-update", file=sys.stderr)
        return 2

    matches = RESULT.findall(args.output.read_text(encoding="utf-8", errors="replace"))
    measurements = {name: int(value) for name, value in matches}
    if len(measurements) != len(matches):
        print("duplicate benchmark result keys", file=sys.stderr)
        return 2
    extra = measurements.keys() - REQUIRED
    if extra:
        print(f"unexpected benchmark result keys: {', '.join(sorted(extra))}", file=sys.stderr)
        return 2
    missing = REQUIRED - measurements.keys()
    if missing:
        print(f"missing real benchmark output for: {', '.join(sorted(missing))}", file=sys.stderr)
        return 2

    commit = args.commit
    if not commit:
        try:
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        except (OSError, subprocess.CalledProcessError):
            print("cannot resolve git HEAD; pass --commit with a full commit hash", file=sys.stderr)
            return 2
    if not re.fullmatch(r"[0-9a-fA-F]{40}", commit):
        print("commit must be a full 40-character hexadecimal git hash", file=sys.stderr)
        return 2

    data = json.loads(args.baselines.read_text(encoding="utf-8"))
    for name in sorted(REQUIRED):
        row = data.get(name)
        if not isinstance(row, dict) or measurements[name] > row["budget_ns"]:
            print(f"refusing to record {name}: missing budget or measured value exceeds budget", file=sys.stderr)
            return 1
    for name, value in measurements.items():
        data[name]["recorded_ns"] = value
        data[name]["commit"] = commit
    args.baselines.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    print(f"updated {len(REQUIRED)} baselines at {args.baselines} for {commit}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
