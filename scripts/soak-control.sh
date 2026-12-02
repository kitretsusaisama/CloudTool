#!/usr/bin/env bash
# Persistent systemd lifecycle for P20's 72-hour destructive soak.
# Run as root on a dedicated disposable Linux qualification host.
set -Eeuo pipefail
IFS=$'\n\t'

ACTION="${1:-}"
STATE_ROOT="${SOAK_STATE_ROOT:-/var/lib/sovereign/p20-soak}"
RUN_ID="${SOAK_RUN_ID:-}"

usage() {
  echo "usage: $0 {start|status|collect} [run-id]" >&2
  exit 2
}
[[ "$ACTION" =~ ^(start|status|collect)$ ]] || usage
if [[ -n "${2:-}" ]]; then RUN_ID="$2"; fi
if [[ -z "$RUN_ID" && -f "$STATE_ROOT/current" ]]; then RUN_ID="$(cat "$STATE_ROOT/current")"; fi
[[ "$RUN_ID" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]{0,79}$ ]] || {
  echo "run ID must use 1-80 safe ASCII letters, digits, dot, underscore or dash" >&2
  exit 2
}
[[ "$EUID" -eq 0 ]] || { echo "soak-control must run as root to manage the system service" >&2; exit 2; }
command -v systemd-run >/dev/null 2>&1 || { echo "systemd-run is required" >&2; exit 2; }
command -v systemctl >/dev/null 2>&1 || { echo "systemctl is required" >&2; exit 2; }

RUN_DIR="$STATE_ROOT/runs/$RUN_ID"
UNIT="sovereign-p20-soak-$RUN_ID.service"

case "$ACTION" in
  start)
    [[ "${SOAK_CONFIRM_DISPOSABLE_HOST:-NO}" == "YES" ]] || {
      echo "refusing to start destructive soak without SOAK_CONFIRM_DISPOSABLE_HOST=YES" >&2
      exit 2
    }
    [[ ! -e "$RUN_DIR" ]] || { echo "run already exists: $RUN_DIR" >&2; exit 2; }
    [[ -x "${SOAK_SCENARIO_DRIVER:-target/release/sovereign-soak-driver}" ]] || {
      echo "build the scenario driver before starting the soak" >&2
      exit 2
    }
    [[ "${SOAK_DURATION_HOURS:-72}" =~ ^[1-9][0-9]{0,2}$ ]] || { echo "SOAK_DURATION_HOURS must be 1..999" >&2; exit 2; }
    mkdir -p "$RUN_DIR"
    chmod 700 "$STATE_ROOT" "$STATE_ROOT/runs" "$RUN_DIR" 2>/dev/null || true
    install -m 700 scripts/soak.sh "$RUN_DIR/soak.sh"
    install -m 700 scripts/check-soak-resource-budgets.py "$RUN_DIR/check-soak-resource-budgets.py"
    install -m 700 "${SOAK_SCENARIO_DRIVER:-target/release/sovereign-soak-driver}" "$RUN_DIR/sovereign-soak-driver"

    export P20_RUN_DIR="$RUN_DIR"
    export P20_RUN_ID="$RUN_ID"
    python3 - "$RUN_DIR/soak.env" <<'PY'
import os
import sys
from pathlib import Path

path = Path(sys.argv[1])
keys = [
    "API_URL", "DB_PATH", "METRICS_TOKEN", "SERVICE_NAME", "SOAK_APP",
    "SOAK_APP_URL", "SOAK_DOCKER_SERVICE", "SOAK_CONFIRM_DISPOSABLE_HOST",
]
values = {
    "SOAK_DURATION_HOURS": os.environ.get("SOAK_DURATION_HOURS", "72"),
    "SOAK_SAMPLE_INTERVAL_SECS": os.environ.get("SOAK_SAMPLE_INTERVAL_SECS", "10"),
    "SOAK_METRICS_INTERVAL_SECS": os.environ.get("SOAK_METRICS_INTERVAL_SECS", "60"),
    "SOAK_IDLE_WINDOW_SECS": os.environ.get("SOAK_IDLE_WINDOW_SECS", "300"),
    "SOAK_EXPECTED_IDLE_APPS": "10",
    "SOAK_SCENARIO_DRIVER": str(Path(os.environ["P20_RUN_DIR"]) / "sovereign-soak-driver"),
    "EVIDENCE_DIR": str(Path(os.environ["P20_RUN_DIR"]) / "evidence"),
    "SOAK_RUN_ID": os.environ["P20_RUN_ID"],
}
for key in keys:
    if key not in os.environ:
        raise SystemExit(f"missing required environment variable: {key}")
    values[key] = os.environ[key]
for key, value in values.items():
    if "\n" in value or "\r" in value or "\0" in value:
        raise SystemExit(f"refusing newline/NUL in {key}")
    # systemd EnvironmentFile double-quoted value; systemd does not perform
    # shell evaluation of command substitutions in EnvironmentFile values.
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    with path.open("a", encoding="utf-8") as out:
        out.write(f'{key}="{escaped}"\n')
os.chmod(path, 0o600)
PY
    chmod 600 "$RUN_DIR/soak.env"
    printf '%s\n' "$UNIT" > "$RUN_DIR/unit"
    printf '%s\n' "$RUN_ID" > "$STATE_ROOT/current.tmp"
    chmod 600 "$STATE_ROOT/current.tmp"
    mv -f "$STATE_ROOT/current.tmp" "$STATE_ROOT/current"

    systemd-run --no-block \
      --unit="$UNIT" \
      --description="Sovereign P20 disposable-host resilience and resource soak ($RUN_ID)" \
      --property=Type=exec \
      --property="WorkingDirectory=$RUN_DIR" \
      --property="EnvironmentFile=$RUN_DIR/soak.env" \
      --property="RuntimeMaxSec=$(( ${SOAK_DURATION_HOURS:-72} * 3600 + 1800 ))s" \
      --property=KillMode=control-group \
      --property=UMask=0077 \
      --property=Restart=no \
      /usr/bin/bash "$RUN_DIR/soak.sh"
    printf 'run_id=%s\nunit=%s\nrun_dir=%s\n' "$RUN_ID" "$UNIT" "$RUN_DIR"
    ;;

  status)
    [[ -f "$RUN_DIR/unit" ]] || { echo "unknown soak run: $RUN_ID" >&2; exit 2; }
    UNIT="$(cat "$RUN_DIR/unit")"
    systemctl show "$UNIT" --property=Id --property=ActiveState --property=SubState \
      --property=MainPID --property=Result --property=ExecMainStatus --no-pager
    echo "run_id=$RUN_ID"
    echo "run_dir=$RUN_DIR"
    if [[ -f "$RUN_DIR/evidence/soak.log" ]]; then tail -n 20 "$RUN_DIR/evidence/soak.log"; fi
    ;;

  collect)
    [[ -f "$RUN_DIR/unit" ]] || { echo "unknown soak run: $RUN_ID" >&2; exit 2; }
    UNIT="$(cat "$RUN_DIR/unit")"
    ACTIVE="$(systemctl show "$UNIT" --property=ActiveState --value)"
    [[ "$ACTIVE" != "active" && "$ACTIVE" != "activating" ]] || {
      echo "soak is still running; collect only after the unit exits" >&2
      exit 2
    }
    mkdir -p "$RUN_DIR/evidence"
    journalctl --unit "$UNIT" --no-pager --output=short-iso \
      > "$RUN_DIR/evidence/systemd_journal.log" || {
        echo "failed to collect systemd journal for $UNIT" >&2
        exit 1
      }
    ARCHIVE="${SOAK_ARCHIVE_OUT:-$PWD/sovereign-p20-soak-$RUN_ID.tar.gz}"
    ARCHIVE_DIR="$(dirname -- "$ARCHIVE")"
    [[ -d "$ARCHIVE_DIR" ]] || { echo "archive directory does not exist: $ARCHIVE_DIR" >&2; exit 2; }
    [[ ! -e "$ARCHIVE" && ! -L "$ARCHIVE" ]] || { echo "refusing to overwrite archive: $ARCHIVE" >&2; exit 2; }
    ARCHIVE_TMP="$(mktemp "${ARCHIVE}.tmp.XXXXXX")" || { echo "cannot create private archive staging file" >&2; exit 1; }
    cleanup_archive_tmp() { [[ -z "${ARCHIVE_TMP:-}" ]] || rm -f -- "$ARCHIVE_TMP"; }
    trap cleanup_archive_tmp EXIT
    tar -czf "$ARCHIVE_TMP" -C "$RUN_DIR" evidence unit
    chmod 640 "$ARCHIVE_TMP"
    if [[ -n "${SUDO_GID:-}" ]]; then chgrp "$SUDO_GID" "$ARCHIVE_TMP"; fi
    sync -f "$ARCHIVE_TMP"
    # Hard-link publication is atomic and never replaces an existing path,
    # including a path created by a concurrent collector after the check above.
    ln -- "$ARCHIVE_TMP" "$ARCHIVE" || { echo "refusing to overwrite archive: $ARCHIVE" >&2; exit 2; }
    rm -f -- "$ARCHIVE_TMP"
    ARCHIVE_TMP=""
    sync -f "$ARCHIVE_DIR"
    trap - EXIT
    printf 'archive=%s\n' "$ARCHIVE"
    systemctl reset-failed "$UNIT" >/dev/null 2>&1 || true
    ;;
esac
