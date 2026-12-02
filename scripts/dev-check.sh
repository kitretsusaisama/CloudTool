#!/usr/bin/env bash
# Reproducible contributor loop for P14.3. No silent cargo-test fallback:
# the quick profile is part of the documented developer/CI contract.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FULL=0
case "${1:-}" in
  "") ;;
  --full) FULL=1 ;;
  *) echo "usage: $0 [--full]" >&2; exit 2 ;;
esac

if ! command -v cargo-nextest >/dev/null 2>&1; then
  echo "cargo-nextest is required (install: cargo install cargo-nextest --locked)" >&2
  exit 127
fi

run_step() {
  local name="$1"; shift
  local start end elapsed status
  start="$(date +%s)"
  printf '\n==> START %s\n' "$name"
  if "$@"; then
    end="$(date +%s)"
    elapsed=$((end - start))
    printf '==> PASS  %s (%ss)\n' "$name" "$elapsed"
  else
    status=$?
    end="$(date +%s)"
    elapsed=$((end - start))
    printf '==> FAIL  %s (%ss, exit=%s)\n' "$name" "$elapsed" "$status" >&2
    return "$status"
  fi
}

run_step "format" cargo fmt --all -- --check
run_step "clippy" cargo clippy --workspace --all-targets --locked -- -D warnings
run_step "nextest quick" cargo nextest run --workspace --locked --profile quick

if [[ "$FULL" -eq 1 ]]; then
  run_step "storage coverage" cargo test -p sovereign-storage-sqlite --test storage_coverage --locked
  run_step "upgrade drill" cargo test -p sovereign-storage-sqlite --test upgrade_drill --locked
fi

printf '\nAll requested contributor checks passed.\n'
