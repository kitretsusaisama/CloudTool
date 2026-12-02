#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

python3 scripts/verify-runtime-p10-static.py
python3 scripts/verify-runtime-p10-sqlite.py
python3 -m py_compile scripts/verify-runtime-p10-static.py scripts/verify-runtime-p10-sqlite.py
bash -n scripts/verify-runtime-p09.sh

for tool in cargo rustc rustfmt; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "error: $tool is required; P10 source and SQLite checks do not substitute for Rust qualification" >&2
    exit 127
  }
done

cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings

if [[ "${RUN_LIVE_P10_CGROUP:-0}" == "1" ]]; then
  RUN_LIVE_CGROUP_PROBE=1 scripts/verify-runtime-p09.sh
  echo "NOTE: P10 production process launch/reconciliation is not wired to the broker; this gate only adds the P09 live cgroup lifecycle proof."
fi

echo "PASS P10 source/toolchain gate. Production acceptance still requires the FI-01..FI-16 Linux VM matrix and a wired workload supervisor."
