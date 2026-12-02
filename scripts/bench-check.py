#!/usr/bin/env python3
"""Check benchmark output against absolute and committed drift budgets."""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

RESULT = re.compile(r"^BENCH_RESULT\s+([a-z0-9_]+)=([0-9]+)\s*$", re.MULTILINE)
EXPECTED = {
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
    parser.add_argument("--require-baselines", action="store_true")
    args = parser.parse_args()

    output = args.output.read_text(encoding="utf-8", errors="replace")
    matches = RESULT.findall(output)
    measured = {name: int(value) for name, value in matches}
    if len(measured) != len(matches):
        print("FAIL: duplicate benchmark result keys", file=sys.stderr)
        return 2
    extra = measured.keys() - EXPECTED
    if extra:
        print(f"FAIL: unexpected benchmark result keys: {', '.join(sorted(extra))}", file=sys.stderr)
        return 2
    missing = EXPECTED - measured.keys()
    if missing:
        print(f"FAIL: missing benchmark results: {', '.join(sorted(missing))}", file=sys.stderr)
        return 2

    baselines = json.loads(args.baselines.read_text(encoding="utf-8"))
    drift = float(baselines.get("_meta", {}).get("drift_limit_percent", 25)) / 100.0
    failed = False
    for name in sorted(EXPECTED):
        row = baselines.get(name)
        if not isinstance(row, dict) or not isinstance(row.get("budget_ns"), int):
            print(f"FAIL: {name} has no absolute budget", file=sys.stderr)
            failed = True
            continue
        value = measured[name]
        budget = row["budget_ns"]
        if value > budget:
            print(f"FAIL: {name} measured {value} ns > budget {budget} ns", file=sys.stderr)
            failed = True
            continue
        recorded = row.get("recorded_ns")
        if recorded is None:
            message = f"PENDING BASELINE: {name}={value} ns is under budget {budget} ns; drift gate not yet calibrated"
            if args.require_baselines:
                print(f"FAIL: {message}", file=sys.stderr)
                failed = True
            else:
                print(message)
            continue
        if not isinstance(recorded, int) or recorded <= 0:
            print(f"FAIL: {name} has invalid recorded_ns", file=sys.stderr)
            failed = True
            continue
        ceiling = int(recorded * (1.0 + drift))
        if value > ceiling:
            print(f"FAIL: {name} measured {value} ns > {drift:.0%} drift ceiling {ceiling} ns (recorded {recorded} ns)", file=sys.stderr)
            failed = True
        else:
            print(f"PASS: {name}={value} ns (budget {budget}; drift ceiling {ceiling})")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
