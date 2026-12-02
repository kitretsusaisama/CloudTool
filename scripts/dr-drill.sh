#!/usr/bin/env bash
# Operator-driven, two-host disaster-recovery drill.
# This script deliberately does not provision or destroy cloud resources.
# Source destruction is a manual provider-console/API action between transfer
# and restore, so the operator can verify the correct disposable VM first.
set -Eeuo pipefail

: "${DR_SOURCE_HOST:?Set DR_SOURCE_HOST to the disposable source user@host}"
: "${DR_TARGET_HOST:?Set DR_TARGET_HOST to a fresh target user@host}"
: "${DR_HEALTH_URL:?Set DR_HEALTH_URL to the restored app health URL}"

SOVEREIGN_BIN="${SOVEREIGN_BIN:-sovereign}"
BUNDLE="${DR_BUNDLE_PATH:-$PWD/sovereign-dr-drill-$(date -u +%Y%m%dT%H%M%SZ).sovdr}"
REMOTE_BUNDLE="/var/lib/sovereign/recovery/restore.sovdr"
TARGET_UNIT="${DR_SYSTEMD_UNIT:-sovereign-daemon}"
[[ "$DR_SOURCE_HOST" != -* && "$DR_TARGET_HOST" != -* ]] || { echo 'SSH host values must not begin with a dash' >&2; exit 2; }
[[ "$TARGET_UNIT" =~ ^[A-Za-z0-9_.@-]+$ ]] || { echo 'Invalid DR_SYSTEMD_UNIT name' >&2; exit 2; }

for command in "$SOVEREIGN_BIN" ssh scp curl; do
  command -v "$command" >/dev/null 2>&1 || {
    printf 'Required command not found: %s\n' "$command" >&2
    exit 2
  }
done

[[ ! -e "$BUNDLE" ]] || {
  printf 'Refusing to overwrite existing bundle: %s\n' "$BUNDLE" >&2
  exit 2
}

printf '\n[1/7] Exporting source host (passphrases are prompted remotely)\n'
ssh -tt "$DR_SOURCE_HOST" \
  'sudo sovereign dr export --out /tmp/sovereign-dr-drill.sovdr --include-config --include-backups --include-volumes'

printf '\n[2/7] Retrieving and verifying encrypted bundle\n'
scp "$DR_SOURCE_HOST:/tmp/sovereign-dr-drill.sovdr" "$BUNDLE"
chmod 600 "$BUNDLE"
"$SOVEREIGN_BIN" dr inspect "$BUNDLE"

printf '\n[3/7] Manual destructive boundary\n'
printf '%s\n' 'Destroy the disposable SOURCE VM using your cloud provider console/API now.'
printf '%s\n' 'Do not continue against a production source host.'
read -r -p 'After confirming the disposable source VM is destroyed, type DESTROYED: ' confirmation
[[ "$confirmation" == DESTROYED ]] || {
  printf 'Source-destruction confirmation missing; stopping before target restore.\n' >&2
  exit 3
}

printf '\n[4/7] Preparing the fresh target\n'
ssh "$DR_TARGET_HOST" 'umask 077; sudo install -d -m 0700 /var/lib/sovereign/recovery'
scp "$BUNDLE" "$DR_TARGET_HOST:$REMOTE_BUNDLE"
ssh -tt "$DR_TARGET_HOST" \
  "sudo $SOVEREIGN_BIN --dry-run dr import '$REMOTE_BUNDLE'"

printf '\n[5/7] Importing on target (DR/local key passphrases are prompted)\n'
ssh -tt "$DR_TARGET_HOST" \
  "sudo $SOVEREIGN_BIN dr import '$REMOTE_BUNDLE' && sudo $SOVEREIGN_BIN doctor --level basic"

printf '\n[6/7] Starting restored daemon\n'
ssh "$DR_TARGET_HOST" "sudo systemctl start '$TARGET_UNIT' && sudo systemctl is-active --quiet '$TARGET_UNIT'"

printf '\n[7/7] Checking restored application health from this operator host\n'
for attempt in $(seq 1 30); do
  if curl --fail --silent --show-error "$DR_HEALTH_URL" >/dev/null; then
    printf 'PASS: restored health endpoint is reachable: %s\n' "$DR_HEALTH_URL"
    exit 0
  fi
  sleep 2
done
printf 'FAIL: restored health endpoint did not become healthy: %s\n' "$DR_HEALTH_URL" >&2
exit 4
