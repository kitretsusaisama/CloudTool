#!/usr/bin/env bash
set -euo pipefail

# Reproducible validation commands for the dedicated runtime agent slice.
# Run the ignored live-kernel test only inside an approved disposable Linux VM.

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo is required" >&2
  exit 127
fi

cargo fmt --all -- --check
cargo clippy \
  -p sovereign-runtime-agent \
  -p sovereign-runtime-broker \
  -p sovereign-runtime-host \
  --all-targets -- -D warnings
cargo test \
  -p sovereign-runtime-agent \
  -p sovereign-runtime-host \
  -p sovereign-runtime-api

if [[ "${SOVEREIGN_RUN_LIVE_KERNEL_TESTS:-0}" == "1" ]]; then
  if [[ "$(uname -s)" != "Linux" ]]; then
    echo "error: live namespace test requires Linux" >&2
    exit 2
  fi
  cargo test -p sovereign-runtime-agent \
    live_gated_user_namespace_child_is_mapped_before_release_and_reaped \
    -- --ignored --test-threads=1
else
  echo "live kernel test skipped; set SOVEREIGN_RUN_LIVE_KERNEL_TESTS=1 in a disposable Linux VM"
fi
