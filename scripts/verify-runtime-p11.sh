#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

python3 scripts/verify-runtime-p09-static.py
python3 scripts/verify-runtime-p10-static.py
python3 scripts/verify-runtime-p10-sqlite.py
python3 scripts/verify-runtime-p11-static.py
python3 scripts/verify-runtime-p11-sqlite.py
python3 scripts/verify-runtime-p11-deployment-saga.py
python3 scripts/verify-runtime-p11-deployment-saga-static.py
python3 scripts/verify-runtime-p11-remote-upstream.py
python3 scripts/verify-runtime-p11-proxy-ownership.py
python3 scripts/verify-runtime-p11-observation.py
python3 scripts/verify-runtime-p11-step-commands.py
python3 scripts/verify-runtime-p11-command-fencing.py
python3 scripts/verify-runtime-p11-deploy-executor.py
python3 scripts/verify-runtime-p11-deployment-identity.py
python3 scripts/verify-runtime-p11-28a.py
python3 scripts/verify-runtime-p11-28b.py
python3 scripts/verify-runtime-p11-28c.py
python3 scripts/verify-runtime-p11-28d.py
python3 scripts/verify-runtime-p11-28e.py
python3 scripts/verify-runtime-p11-28f.py
python3 scripts/verify-runtime-p11-28g.py
python3 scripts/verify-runtime-p11-28h.py
python3 scripts/verify-runtime-p11-28i.py
python3 scripts/verify-runtime-p11-28j.py
python3 scripts/verify-runtime-p11-28k.py
python3 scripts/verify-runtime-p11-28l.py
python3 -m py_compile \
  scripts/verify-runtime-p09-static.py \
  scripts/verify-runtime-p10-static.py \
  scripts/verify-runtime-p10-sqlite.py \
  scripts/verify-runtime-p11-static.py \
  scripts/verify-runtime-p11-sqlite.py \
  scripts/verify-runtime-p11-deployment-saga.py \
  scripts/verify-runtime-p11-deployment-saga-static.py \
  scripts/verify-runtime-p11-remote-upstream.py \
  scripts/verify-runtime-p11-proxy-ownership.py \
  scripts/verify-runtime-p11-observation.py \
  scripts/verify-runtime-p11-step-commands.py \
  scripts/verify-runtime-p11-command-fencing.py \
  scripts/verify-runtime-p11-deploy-executor.py \
  scripts/verify-runtime-p11-deployment-identity.py \
  scripts/verify-runtime-p11-28a.py \
  scripts/verify-runtime-p11-28b.py \
  scripts/verify-runtime-p11-28c.py \
  scripts/verify-runtime-p11-28d.py \
  scripts/verify-runtime-p11-28e.py \
  scripts/verify-runtime-p11-28f.py \
  scripts/verify-runtime-p11-28g.py \
  scripts/verify-runtime-p11-28h.py \
  scripts/verify-runtime-p11-28i.py \
  scripts/verify-runtime-p11-28j.py \
  scripts/verify-runtime-p11-28k.py \
  scripts/verify-runtime-p11-28l.py \
  scripts/verify-runtime-p11-28j-nginx-runtime.py \
  scripts/verify-runtime-p11-28l-nginx-runtime.py
bash -n scripts/verify-runtime-p09.sh scripts/verify-runtime-p10.sh scripts/verify-runtime-p11.sh

if command -v nginx >/dev/null 2>&1 && command -v openssl >/dev/null 2>&1; then
  python3 scripts/verify-runtime-p11-28j-nginx-runtime.py
  python3 scripts/verify-runtime-p11-28l-nginx-runtime.py
else
  echo "SKIP P11.28j/28l real Nginx parser smoke: nginx and/or openssl unavailable"
fi

for tool in cargo rustc rustfmt; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "error: $tool is required; static and SQLite checks do not substitute for Rust qualification" >&2
    exit 127
  }
done

cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings

echo "PASS P11 source and Rust-toolchain gates. Fleet production acceptance still requires the documented Linux multi-host G3 matrix and completed command execution/recovery integration."
