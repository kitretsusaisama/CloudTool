#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

command -v cargo >/dev/null 2>&1 || {
  echo "error: cargo is required; static checks do not substitute for Rust compilation" >&2
  exit 127
}

cargo fmt --all -- --check
cargo check \
  -p sovereign-runtime-api \
  -p sovereign-runtime-cgroup \
  -p sovereign-runtime-host \
  -p sovereign-runtime-agent \
  -p sovereign-runtime-broker \
  --all-targets

cargo test -p sovereign-runtime-api
cargo test -p sovereign-runtime-cgroup
cargo test -p sovereign-runtime-host
cargo test -p sovereign-runtime-agent

cargo clippy \
  -p sovereign-runtime-api \
  -p sovereign-runtime-cgroup \
  -p sovereign-runtime-host \
  -p sovereign-runtime-agent \
  -p sovereign-runtime-broker \
  --all-targets -- -D warnings

if [[ "${RUN_LIVE_CGROUP_PROBE:-0}" == "1" ]]; then
  if [[ "$(id -u)" != "0" ]]; then
    echo "error: live cgroup qualification must run as initial-namespace root in a disposable Linux VM" >&2
    exit 2
  fi
  for tool in systemctl systemd-analyze journalctl cmp stat; do
    command -v "$tool" >/dev/null 2>&1 || {
      echo "error: $tool is required for live cgroup qualification" >&2
      exit 2
    }
  done

  SERVICE="sovereign-runtime-broker.service"
  TEMPLATE="$ROOT/crates/sovereign/src/scripts/sovereign-runtime-broker.service"
  INSTALLED="/etc/systemd/system/$SERVICE"
  ENV_FILE="/etc/sovereign/runtime-broker.env"
  BROKER="/usr/local/bin/sovereign-runtime-broker"
  AGENT="/usr/local/bin/sovereign-runtime-agent"
  SOCKET="/run/sovereign/runtime.sock"

  [[ -f "$INSTALLED" && ! -L "$INSTALLED" ]] || {
    echo "error: install the P09 service template at $INSTALLED before the live gate" >&2
    exit 2
  }
  cmp -s "$TEMPLATE" "$INSTALLED" || {
    echo "error: installed systemd unit differs from the P09 source template" >&2
    exit 2
  }
  [[ -f "$ENV_FILE" && ! -L "$ENV_FILE" ]] || {
    echo "error: provision the root-owned broker environment file at $ENV_FILE" >&2
    exit 2
  }

  for file in "$ENV_FILE" "$BROKER" "$AGENT"; do
    [[ -f "$file" && ! -L "$file" ]] || {
      echo "error: required regular file missing or symlinked: $file" >&2
      exit 2
    }
    owner="$(stat -c '%u' "$file")"
    mode="$(stat -c '%a' "$file")"
    mode_value=$((8#$mode))
    if [[ "$owner" != "0" ]] || (( (mode_value & 022) != 0 )); then
      echo "error: $file must be root-owned and not group/world writable" >&2
      exit 2
    fi
  done
  [[ -x "$BROKER" && -x "$AGENT" ]] || {
    echo "error: broker and agent binaries must be executable" >&2
    exit 2
  }

  if systemctl is-active --quiet "$SERVICE"; then
    echo "error: refusing to disturb an already-active $SERVICE" >&2
    exit 2
  fi

  systemctl daemon-reload
  fragment="$(systemctl show --property=FragmentPath --value "$SERVICE")"
  dropins="$(systemctl show --property=DropInPaths --value "$SERVICE")"
  [[ "$fragment" == "$INSTALLED" && -z "$dropins" ]] || {
    echo "error: systemd resolved an unexpected unit fragment or drop-in override" >&2
    exit 2
  }
  systemd-analyze verify "$INSTALLED"

  # Always stop a service whose start was attempted, including partial startup
  # failures. Never leave a restart loop running after a failed qualification.
  start_attempted=0
  cleanup_live_probe() {
    if [[ "$start_attempted" == "1" ]]; then
      systemctl stop "$SERVICE" >/dev/null 2>&1 || true
    fi
  }
  trap cleanup_live_probe EXIT

  start_attempted=1
  if ! systemctl start "$SERVICE"; then
    journalctl -u "$SERVICE" -b --no-pager || true
    exit 1
  fi
  systemctl is-active --quiet "$SERVICE"
  [[ -S "$SOCKET" ]] || {
    journalctl -u "$SERVICE" -b --no-pager || true
    echo "error: broker service is active but its Unix socket was not created" >&2
    exit 1
  }
  journalctl -u "$SERVICE" -b --no-pager
  systemctl stop "$SERVICE"
  start_attempted=0
  trap - EXIT
fi
