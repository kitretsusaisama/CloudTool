#!/usr/bin/env bash
set -euo pipefail

# Reproducible validation for Sovereign's OCI image/layer/rootfs slice.
# Run kernel-backed mount tests only in a disposable Linux VM.

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo is required" >&2
  exit 127
fi

cargo fmt --all -- --check
cargo check -p sovereign-runtime-image -p sovereign-runtime-rootfs
cargo test -p sovereign-runtime-image -p sovereign-runtime-rootfs
cargo clippy -p sovereign-runtime-image -p sovereign-runtime-rootfs --all-targets -- -D warnings

if [[ "${SOVEREIGN_RUN_OVERLAY_TESTS:-0}" == "1" ]]; then
  if [[ "$(uname -s)" != "Linux" ]]; then
    echo "error: OverlayFS validation requires Linux" >&2
    exit 2
  fi
  cargo test -p sovereign-runtime-rootfs overlay_ -- --test-threads=1
else
  echo "kernel-backed OverlayFS validation skipped; use a disposable Linux VM and set SOVEREIGN_RUN_OVERLAY_TESTS=1"
fi
