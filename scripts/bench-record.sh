#!/usr/bin/env bash
# Run all real benchmarks and explicitly record the resulting baseline.
set -euo pipefail

if [[ "${1:-}" != "--confirm" ]]; then
  echo "usage: scripts/bench-record.sh --confirm" >&2
  echo "This runs optimized benchmarks and updates benchmarks/baselines.json." >&2
  exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
output="$(mktemp)"
trap 'rm -f "$output"' EXIT

cargo build --release --locked -p sovereign --bin sovereign
{
  cargo bench --locked -p sovereign --bench cli_cold_start
  cargo bench --locked -p sovereign-core --bench engine_tick
  cargo bench --locked -p sovereign-core --bench reconcile_derive
  cargo bench --locked -p sovereign-storage-sqlite --bench state_transitions
} 2>&1 | tee "$output"

python3 scripts/bench-record.py --output "$output" --confirm-baseline-update
