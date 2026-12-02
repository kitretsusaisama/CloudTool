#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

command -v cargo >/dev/null 2>&1 || {
  echo "error: cargo is required; this script does not substitute static checks for Rust compilation" >&2
  exit 127
}

cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test -p sovereign-runtime-rootfs
cargo test -p sovereign-runtime-agent
cargo clippy -p sovereign-runtime-rootfs -p sovereign-runtime-agent --all-targets -- -D warnings

if [[ "${RUN_LIVE_NAMESPACE_TESTS:-0}" == "1" ]]; then
  if [[ "$(id -u)" != "0" ]]; then
    echo "error: live mount namespace tests must run as initial-namespace root in a disposable Linux VM" >&2
    exit 2
  fi
  cargo test -p sovereign-runtime-agent live_mount_tests -- --ignored --test-threads=1
fi
