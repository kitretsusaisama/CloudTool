#!/usr/bin/env python3
"""Measure 20 warm, digest-pinned deployments on a disposable Docker host."""
from __future__ import annotations

import json
import os
import re
import statistics
import subprocess
import sys
import time
from pathlib import Path

RUNS = 20
P50_LIMIT_SECONDS = 10.0
P95_LIMIT_SECONDS = 60.0
MAX_IMAGE_BYTES = 10_000_000


def required(name: str) -> str:
    value = os.environ.get(name, "").strip()
    if not value:
        raise SystemExit(f"missing required environment variable: {name}")
    return value


def run(argv: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
    try:
        return subprocess.run(argv, text=True, check=True, **kwargs)  # type: ignore[arg-type]
    except FileNotFoundError as exc:
        raise SystemExit(f"required executable not found: {argv[0]}") from exc
    except subprocess.CalledProcessError as exc:
        print(exc.stdout or "", end="")
        print(exc.stderr or "", file=sys.stderr, end="")
        raise SystemExit(f"command failed ({exc.returncode}): {' '.join(argv)}") from exc


def percentile(values: list[float], q: float) -> float:
    ordered = sorted(values)
    index = max(0, min(len(ordered) - 1, int((len(ordered) * q + 0.999999) // 1) - 1))
    return ordered[index]


def main() -> int:
    if required("P20_CONFIRM_DISPOSABLE_HOST") != "YES":
        raise SystemExit("refusing to mutate app without P20_CONFIRM_DISPOSABLE_HOST=YES")

    binary = Path(os.environ.get("SOVEREIGN_BIN", "target/release/sovereign")).resolve()
    app = required("P20_WARM_DEPLOY_APP")
    image = required("P20_WARM_DEPLOY_IMAGE")
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"Sovereign binary is not executable: {binary}")
    if not re.search(r"@sha256:[0-9a-f]{64}$", image):
        raise SystemExit("warm deploy image must be an immutable name@sha256:<64 lowercase hex> reference")

    image_info = run(
        ["docker", "image", "inspect", image, "--format", "{{json .}}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        image_record = json.loads(image_info.stdout)
    except json.JSONDecodeError as exc:
        raise SystemExit(f"Docker returned invalid image-inspect JSON: {exc}") from exc
    size = int(image_record.get("Size", 0))
    repo_digests = image_record.get("RepoDigests") or []
    if image not in repo_digests:
        raise SystemExit("exact digest reference is not present in the local Docker image RepoDigests")
    if size <= 0 or size > MAX_IMAGE_BYTES:
        raise SystemExit(f"warm image size must be 1..{MAX_IMAGE_BYTES} bytes; got {size}")

    samples: list[float] = []
    print(f"warm deploy gate: app={app} image={image} image_bytes={size} runs={RUNS}")
    for index in range(1, RUNS + 1):
        started = time.monotonic()
        run(
            [str(binary), "--format", "json", "deploy", "--app", app, "--image", image, "--wait"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        duration = time.monotonic() - started
        samples.append(duration)
        print(f"  run {index:02d}/{RUNS}: {duration:.3f}s")

    p50 = percentile(samples, 0.50)
    p95 = percentile(samples, 0.95)
    print(f"p50={p50:.3f}s (budget < {P50_LIMIT_SECONDS:.1f}s)")
    print(f"p95={p95:.3f}s (budget < {P95_LIMIT_SECONDS:.1f}s)")
    print(f"cold_pull=excluded image_ref={image}")
    if p50 >= P50_LIMIT_SECONDS or p95 >= P95_LIMIT_SECONDS:
        raise SystemExit("warm deploy latency budget exceeded")
    print("PASS: 20 warm digest-pinned deployments met latency budgets")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
