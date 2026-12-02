#!/usr/bin/env bash
# P20 72-hour resource and resilience soak. Destructive chaos is permitted
# only on a host explicitly identified as disposable; run detached by soak-control.sh.
set -Eeuo pipefail
IFS=$'\n\t'

DURATION_HOURS="${SOAK_DURATION_HOURS:-72}"
API_URL="${API_URL:?set API_URL to the daemon HTTP endpoint}"
DB_PATH="${DB_PATH:?set DB_PATH to the live SQLite database path}"
METRICS_TOKEN="${METRICS_TOKEN:?set a bearer token allowed to read /metrics}"
SERVICE_NAME="${SERVICE_NAME:?set the systemd unit name}"
SOAK_APP="${SOAK_APP:?set a disposable test app registered on this host}"
APP_URL="${SOAK_APP_URL:?set the disposable app health URL routed through Caddy}"
SOAK_SCENARIO_DRIVER="${SOAK_SCENARIO_DRIVER:-target/release/sovereign-soak-driver}"
DOCKER_SERVICE="${SOAK_DOCKER_SERVICE:?set the active container runtime service, normally docker}"
EVIDENCE_DIR="${EVIDENCE_DIR:-soak-evidence-$(date -u +%Y%m%dT%H%M%SZ)}"
SAMPLE_INTERVAL_SECS="${SOAK_SAMPLE_INTERVAL_SECS:-10}"
METRICS_INTERVAL_SECS="${SOAK_METRICS_INTERVAL_SECS:-60}"
IDLE_WINDOW_SECS="${SOAK_IDLE_WINDOW_SECS:-300}"
EXPECTED_IDLE_APPS="${SOAK_EXPECTED_IDLE_APPS:-10}"

[[ "${SOAK_CONFIRM_DISPOSABLE_HOST:-NO}" == "YES" ]] || {
  echo "refusing destructive soak: set SOAK_CONFIRM_DISPOSABLE_HOST=YES only on a disposable test host" >&2
  exit 2
}
[[ "$DURATION_HOURS" =~ ^[1-9][0-9]{0,2}$ ]] || { echo "SOAK_DURATION_HOURS must be 1..999" >&2; exit 2; }
[[ "$SAMPLE_INTERVAL_SECS" =~ ^[1-9][0-9]*$ ]] || { echo "SOAK_SAMPLE_INTERVAL_SECS must be positive" >&2; exit 2; }
[[ "$METRICS_INTERVAL_SECS" =~ ^[1-9][0-9]*$ ]] || { echo "SOAK_METRICS_INTERVAL_SECS must be positive" >&2; exit 2; }
[[ "$IDLE_WINDOW_SECS" =~ ^[1-9][0-9]*$ ]] || { echo "SOAK_IDLE_WINDOW_SECS must be positive" >&2; exit 2; }
[[ "$EXPECTED_IDLE_APPS" =~ ^10$ ]] || { echo "SOAK_EXPECTED_IDLE_APPS must be exactly 10 for the P20 budget" >&2; exit 2; }
[[ -x "$SOAK_SCENARIO_DRIVER" ]] || { echo "scenario driver is not executable: $SOAK_SCENARIO_DRIVER" >&2; exit 2; }
[[ -f "$DB_PATH" ]] || { echo "SQLite database does not exist: $DB_PATH" >&2; exit 2; }
[[ "$APP_URL" == http://* || "$APP_URL" == https://* ]] || { echo "SOAK_APP_URL must be an http(s) URL" >&2; exit 2; }

for command in curl jq sqlite3 systemctl journalctl sha256sum getconf python3; do
  command -v "$command" >/dev/null 2>&1 || { echo "required command not found: $command" >&2; exit 2; }
done

mkdir -p "$EVIDENCE_DIR"
chmod 700 "$EVIDENCE_DIR"
printf "epoch\tpid\trss_bytes\tcpu_pct\n" > "$EVIDENCE_DIR/daemon_resources.tsv"
printf "epoch\tpid\trss_bytes\tcpu_pct\n" > "$EVIDENCE_DIR/idle_resource_samples.tsv"
PREFLIGHT_STARTED_AT="$(date -u +%FT%TZ)"
STARTED_AT="$PREFLIGHT_STARTED_AT"
START_EPOCH="$(date +%s)"
END_EPOCH=$((START_EPOCH + DURATION_HOURS * 3600))
LAST_HOUR_CHAOS="$START_EPOCH"
LAST_15M_SCENARIO="$START_EPOCH"
LAST_6H_DOCKER="$START_EPOCH"
LAST_METRICS=0
LAST_JOURNAL_CAPTURE=""
LAST_CPU_PID=0
LAST_CPU_TICKS=0
LAST_CPU_EPOCH=0
CLK_TCK="$(getconf CLK_TCK)"
[[ "$CLK_TCK" =~ ^[1-9][0-9]*$ ]] || { echo "could not determine CLK_TCK" >&2; exit 2; }
NONREADY_SINCE=0
PREVIOUS_READY="unknown"
APP_NONREADY_SINCE=0
PREVIOUS_APP_HEALTH="unknown"
PREVIOUS_AUDIT_COUNT=0
INITIAL_SCHEMA_VERSION=""
INITIAL_DB_SHA256=""

log() { printf '[%s] %s\n' "$(date -u +%FT%TZ)" "$*" | tee -a "$EVIDENCE_DIR/soak.log"; }
fatal() { log "FATAL: $*"; exit 1; }

db_scalar() { sqlite3 -readonly "$DB_PATH" "$1"; }
schema_version() { db_scalar "SELECT COALESCE(MAX(version),0) FROM _sqlx_migrations WHERE success=1;"; }

current_daemon_pid() {
  local pid
  pid="$(systemctl show --property=MainPID --value "$SERVICE_NAME")" \
    || fatal "cannot read MainPID for $SERVICE_NAME"
  [[ "$pid" =~ ^[0-9]+$ && "$pid" -gt 1 && -r "/proc/$pid/stat" ]] \
    || fatal "$SERVICE_NAME has no readable main process (MainPID=$pid)"
  printf '%s' "$pid"
}

process_cpu_ticks() {
  local pid="$1" stat rest
  stat="$(cat "/proc/$pid/stat")" || return 1
  # Remove through the final ')' because comm may itself contain spaces.
  rest="${stat##*) }"
  local -a fields
  read -r -a fields <<< "$rest"
  (( ${#fields[@]} > 12 )) || return 1
  printf '%s' "$(( fields[11] + fields[12] ))"
}

sample_daemon_resources() {
  local output="$1" pid rss_kib rss_bytes ticks now cpu_pct
  pid="$(current_daemon_pid)"
  rss_kib="$(awk '/^VmRSS:/ { print $2; exit }' "/proc/$pid/status")"
  [[ "$rss_kib" =~ ^[0-9]+$ ]] || fatal "cannot read RSS for daemon PID $pid"
  rss_bytes=$((rss_kib * 1024))
  ticks="$(process_cpu_ticks "$pid")" || fatal "cannot read CPU ticks for daemon PID $pid"
  now="$(date +%s)"
  cpu_pct="0.0"
  if [[ "$LAST_CPU_PID" == "$pid" ]] && (( LAST_CPU_EPOCH > 0 && now > LAST_CPU_EPOCH && ticks >= LAST_CPU_TICKS )); then
    cpu_pct="$(awk -v d="$((ticks - LAST_CPU_TICKS))" -v hz="$CLK_TCK" -v elapsed="$((now - LAST_CPU_EPOCH))" 'BEGIN { printf "%.6f", (d * 100.0) / (hz * elapsed) }')"
  fi
  printf '%s\t%s\t%s\t%s\n' "$now" "$pid" "$rss_bytes" "$cpu_pct" >> "$output"
  LAST_CPU_PID="$pid"
  LAST_CPU_TICKS="$ticks"
  LAST_CPU_EPOCH="$now"
}

live_job_count() {
  db_scalar "SELECT COUNT(*) FROM job WHERE state NOT IN ('succeeded','failed_permanent','cancelled','closed');"
}

active_app_count() {
  db_scalar "SELECT COUNT(*) FROM app WHERE status != 'archived';"
}

run_idle_budget_window() {
  local app_count live_jobs i samples
  app_count="$(active_app_count)"
  live_jobs="$(live_job_count)"
  [[ "$app_count" =~ ^[0-9]+$ && "$app_count" -ge "$EXPECTED_IDLE_APPS" ]] \
    || fatal "P20 idle RSS/CPU qualification requires at least $EXPECTED_IDLE_APPS active apps; found $app_count"
  [[ "$live_jobs" == "0" ]] || fatal "P20 idle CPU qualification requires zero non-terminal jobs; found $live_jobs"

  printf '{"app_count":%s,"live_jobs":%s,"window_seconds":%s,"started_at":"%s"}\n' \
    "$app_count" "$live_jobs" "$IDLE_WINDOW_SECS" "$(date -u +%FT%TZ)" > "$EVIDENCE_DIR/idle_budget.json"
  log "measuring idle daemon budget for ${IDLE_WINDOW_SECS}s with ${app_count} apps and no live jobs"
  i=0
  while (( i <= IDLE_WINDOW_SECS )); do
    [[ "$(live_job_count)" == "0" ]] || fatal "a non-terminal job appeared during the P20 idle budget window"
    sample_daemon_resources "$EVIDENCE_DIR/idle_resource_samples.tsv"
    (( i + SAMPLE_INTERVAL_SECS > IDLE_WINDOW_SECS )) && break
    sleep "$SAMPLE_INTERVAL_SECS"
    i=$((i + SAMPLE_INTERVAL_SECS))
  done
  local end_app_count end_jobs
  end_app_count="$(active_app_count)"
  end_jobs="$(live_job_count)"
  [[ "$end_app_count" -ge "$EXPECTED_IDLE_APPS" && "$end_jobs" == "0" ]] \
    || fatal "idle qualification conditions changed during the measurement window"
  printf '{"app_count":%s,"live_jobs":%s,"window_seconds":%s,"started_at":"%s","completed_at":"%s"}\n' \
    "$end_app_count" "$end_jobs" "$IDLE_WINDOW_SECS" \
    "$(jq -r .started_at "$EVIDENCE_DIR/idle_budget.json")" "$(date -u +%FT%TZ)" \
    > "$EVIDENCE_DIR/idle_budget.json"
}


# Validate the schema and DB before touching the service.
[[ "$(db_scalar 'PRAGMA quick_check;')" == "ok" ]] || fatal "SQLite quick_check did not return ok"
INITIAL_SCHEMA_VERSION="$(schema_version)"
INITIAL_DB_SHA256="$(sha256sum "$DB_PATH" | awk '{print $1}')"
PREVIOUS_AUDIT_COUNT="$(db_scalar 'SELECT COUNT(*) FROM audit_event;')"
printf 'preflight_started_at=%s\nduration_hours=%s\nservice=%s\ndb_path=%s\napp_url=%s\ninitial_schema_version=%s\ninitial_db_sha256=%s\nexpected_idle_apps=%s\nidle_window_secs=%s\n' \
  "$PREFLIGHT_STARTED_AT" "$DURATION_HOURS" "$SERVICE_NAME" "$DB_PATH" "$APP_URL" "$INITIAL_SCHEMA_VERSION" "$INITIAL_DB_SHA256" "$EXPECTED_IDLE_APPS" "$IDLE_WINDOW_SECS" \
  > "$EVIDENCE_DIR/metadata.txt"

check_readyz() {
  local code now state
  : > "$EVIDENCE_DIR/readyz.body"
  if code="$(curl --connect-timeout 3 --max-time 5 -sS -o "$EVIDENCE_DIR/readyz.body" -w '%{http_code}' "$API_URL/readyz")"; then
    :
  else
    code="000"
  fi
  now="$(date +%s)"
  state="not_ready"
  [[ "$code" == "200" ]] && state="ready"

  if [[ "$state" != "$PREVIOUS_READY" ]]; then
    printf '%s state=%s http=%s body=%s\n' "$(date -u +%FT%TZ)" "$state" "$code" "$(tr '\n' ' ' < "$EVIDENCE_DIR/readyz.body")" \
      >> "$EVIDENCE_DIR/readyz_transitions.log"
    PREVIOUS_READY="$state"
  fi

  if [[ "$state" == "ready" ]]; then
    if (( NONREADY_SINCE > 0 )); then
      log "readiness recovered after $((now - NONREADY_SINCE))s"
    fi
    NONREADY_SINCE=0
  else
    (( NONREADY_SINCE == 0 )) && NONREADY_SINCE="$now"
    if (( now - NONREADY_SINCE > 120 )); then
      fatal "/readyz has remained non-ready for more than 120 seconds (HTTP $code)"
    fi
  fi
}


check_app_health() {
  local code now state
  if code="$(curl --connect-timeout 3 --max-time 5 -sS -o /dev/null -w '%{http_code}' "$APP_URL")"; then
    :
  else
    code="000"
  fi
  now="$(date +%s)"
  state="not_ready"
  [[ "$code" =~ ^2[0-9][0-9]$ ]] && state="ready"

  if [[ "$state" != "$PREVIOUS_APP_HEALTH" ]]; then
    printf '%s state=%s http=%s\n' "$(date -u +%FT%TZ)" "$state" "$code" \
      >> "$EVIDENCE_DIR/app_health_transitions.log"
    PREVIOUS_APP_HEALTH="$state"
  fi

  if [[ "$state" == "ready" ]]; then
    if (( APP_NONREADY_SINCE > 0 )); then
      log "disposable app health recovered after $((now - APP_NONREADY_SINCE))s"
    fi
    APP_NONREADY_SINCE=0
  else
    (( APP_NONREADY_SINCE == 0 )) && APP_NONREADY_SINCE="$now"
    if (( now - APP_NONREADY_SINCE > 120 )); then
      fatal "disposable app health has remained non-ready for more than 120 seconds (HTTP $code)"
    fi
  fi
}

wait_ready() {
  local deadline=$(( $(date +%s) + 120 ))
  while [[ "$PREVIOUS_READY" != "ready" ]]; do
    check_readyz
    [[ "$PREVIOUS_READY" == "ready" ]] && break
    (( $(date +%s) < deadline )) || fatal "service did not become ready within 120 seconds"
    sleep 5
  done
}

collect_metrics() {
  local stamp="$1" code
  if code="$(curl --connect-timeout 3 --max-time 10 -sS -o "$EVIDENCE_DIR/metrics.current" -w '%{http_code}' \
    -H "Authorization: Bearer $METRICS_TOKEN" "$API_URL/metrics")"; then
    :
  else
    code="000"
  fi
  [[ "$code" == "200" ]] || fatal "/metrics scrape failed with HTTP $code (authentication is required)"
  grep -E '^(sovereign_(build_info|ready|job_|schedule_lag|outbox_|fleet_servers|cert_expiry|route_generation_drift|process_rss_bytes|db_size_bytes|deploy_step_duration_seconds))' \
    "$EVIDENCE_DIR/metrics.current" >> "$EVIDENCE_DIR/metrics_samples.prom"
  for required_metric in sovereign_build_info sovereign_ready sovereign_job_queue_depth \
      sovereign_job_in_flight sovereign_job_oldest_queued_seconds sovereign_job_settled_total \
      sovereign_schedule_lag_seconds sovereign_outbox_pending sovereign_outbox_dead \
      sovereign_fleet_servers sovereign_route_generation_drift sovereign_process_rss_bytes sovereign_db_size_bytes; do
    grep -q "^${required_metric}" "$EVIDENCE_DIR/metrics.current" || fatal "required metric family missing: $required_metric"
  done
  if ! grep -q '^sovereign_cert_expiry_seconds' "$EVIDENCE_DIR/metrics.current"; then
    printf '%s optional_metric_missing=sovereign_cert_expiry_seconds reason=no_nonrevoked_fleet_certificate\n' \
      "$stamp" >> "$EVIDENCE_DIR/metrics_optional.log"
  fi
  printf '%s status=200 bytes=%s\n' "$stamp" "$(wc -c < "$EVIDENCE_DIR/metrics.current")" >> "$EVIDENCE_DIR/metrics_scrape.log"
}

collect_journal_warnings() {
  local since until unit output
  since="${LAST_JOURNAL_CAPTURE:-$STARTED_AT}"
  until="$(date -u +%FT%TZ)"
  for unit in "$SERVICE_NAME" "$DOCKER_SERVICE"; do
    output="$(journalctl --unit "$unit" --since "$since" --until "$until" \
      --priority=warning --no-pager --output=short-iso)" \
      || fatal "journalctl failed while collecting warnings for $unit"
    if [[ -n "$output" ]]; then
      {
        printf '[%s] unit=%s\n' "$until" "$unit"
        printf '%s\n' "$output"
      } >> "$EVIDENCE_DIR/journal_warnings.log"
    fi
  done
  LAST_JOURNAL_CAPTURE="$until"
}

verify_db_invariants() {
  local current_schema audit_count stuck_jobs jobs_count outbox_pending outbox_dead needs_operator
  current_schema="$(schema_version)"
  [[ "$current_schema" == "$INITIAL_SCHEMA_VERSION" ]] || fatal "schema version changed from $INITIAL_SCHEMA_VERSION to $current_schema during soak"
  stuck_jobs="$(db_scalar "SELECT COUNT(*) FROM job WHERE state IN ('running','inspecting') AND (lease_expires_at IS NULL OR lease_expires_at < CAST(strftime('%s','now') AS INTEGER)-120);")"
  [[ "$stuck_jobs" == "0" ]] || fatal "found $stuck_jobs running/inspecting jobs past lease plus 120s grace"
  audit_count="$(db_scalar 'SELECT COUNT(*) FROM audit_event;')"
  (( audit_count >= PREVIOUS_AUDIT_COUNT )) || fatal "append-only audit row count decreased from $PREVIOUS_AUDIT_COUNT to $audit_count"
  PREVIOUS_AUDIT_COUNT="$audit_count"
  jobs_count="$(db_scalar 'SELECT COUNT(*) FROM job;')"
  outbox_pending="$(db_scalar "SELECT COUNT(*) FROM event_outbox WHERE state IN ('pending','delivering');")"
  outbox_dead="$(db_scalar "SELECT COUNT(*) FROM event_outbox WHERE state='dead';")"
  needs_operator="$(db_scalar "SELECT COUNT(*) FROM job WHERE state='needs_operator';")"
  printf '%s schema=%s jobs=%s stuck_jobs=%s audit_events=%s outbox_pending=%s outbox_dead=%s needs_operator=%s\n' \
    "$(date -u +%FT%TZ)" "$current_schema" "$jobs_count" "$stuck_jobs" "$audit_count" \
    "$outbox_pending" "$outbox_dead" "$needs_operator" >> "$EVIDENCE_DIR/row_counts.log"
  db_scalar 'SELECT id || "|" || ts || "|" || kind FROM audit_event ORDER BY id DESC LIMIT 10;' \
    >> "$EVIDENCE_DIR/audit_tail.log"
}

run_scenario_cycle() {
  local key result
  key="p13-soak-$(date -u +%Y%m%dT%H%M%S)-$RANDOM"
  # The built-in driver performs a real duplicate deploy on the explicitly
  # named disposable dev app, cancels an approval-gated probe, and runs the
  # registered retention handler. No dry-run is accepted.
  result="$("$SOAK_SCENARIO_DRIVER" run-cycle --app "$SOAK_APP" --idempotency-key "$key" --json)" \
    || fatal "scenario driver failed"
  jq -e '.duplicate_job_ids_equal == true and .deploy_completed == true and .cancel_completed == true and .retention_prune_completed == true' \
    <<< "$result" >/dev/null || fatal "scenario driver result did not prove duplicate idempotency, cancellation, and retention prune"
  jq -c '{duplicate_job_ids_equal,deploy_completed,cancel_completed,retention_prune_completed,retention_removed}' \
    <<< "$result" >> "$EVIDENCE_DIR/scenario_cycles.jsonl"
}

run_hourly_chaos() {
  log "running destructive daemon crash/restart test for $SERVICE_NAME"
  systemctl kill --kill-who=main --signal=SIGKILL "$SERVICE_NAME"
  systemctl restart "$SERVICE_NAME"
  PREVIOUS_READY="unknown"
  NONREADY_SINCE=0
  wait_ready
  systemctl is-active --quiet "$SERVICE_NAME" || fatal "$SERVICE_NAME is not active after restart"
  printf '%s service=%s result=restarted_after_sigkill\n' "$(date -u +%FT%TZ)" "$SERVICE_NAME" \
    >> "$EVIDENCE_DIR/chaos_events.log"
}

run_six_hour_chaos() {
  log "restarting container runtime service $DOCKER_SERVICE"
  systemctl is-active --quiet "$DOCKER_SERVICE" || fatal "$DOCKER_SERVICE was not active before restart"
  systemctl restart "$DOCKER_SERVICE"
  systemctl is-active --quiet "$DOCKER_SERVICE" || fatal "$DOCKER_SERVICE failed to become active"
  PREVIOUS_READY="unknown"
  NONREADY_SINCE=0
  wait_ready
  printf '%s service=%s result=restarted\n' "$(date -u +%FT%TZ)" "$DOCKER_SERVICE" \
    >> "$EVIDENCE_DIR/chaos_events.log"
}

systemctl is-active --quiet "$SERVICE_NAME" || fatal "$SERVICE_NAME is not active before soak start"
systemctl is-active --quiet "$DOCKER_SERVICE" || fatal "$DOCKER_SERVICE is not active before soak start"
wait_ready
check_app_health
verify_db_invariants
sample_daemon_resources "$EVIDENCE_DIR/daemon_resources.tsv"
run_idle_budget_window
# The no-job five-minute idle qualification is a separate preflight. The
# release soak clock starts only after it completes, so the recorded run
# contains the full requested duration rather than 71h55m for a 72h request.
STARTED_AT="$(date -u +%FT%TZ)"
START_EPOCH="$(date +%s)"
END_EPOCH=$((START_EPOCH + DURATION_HOURS * 3600))
LAST_HOUR_CHAOS="$START_EPOCH"
LAST_15M_SCENARIO="$START_EPOCH"
LAST_6H_DOCKER="$START_EPOCH"
LAST_METRICS=0
printf 'soak_started_at=%s\nsoak_start_epoch=%s\nsoak_target_duration_seconds=%s\n' \
  "$STARTED_AT" "$START_EPOCH" "$((DURATION_HOURS * 3600))" >> "$EVIDENCE_DIR/metadata.txt"
collect_journal_warnings
log "soak started: duration=${DURATION_HOURS}h evidence=$EVIDENCE_DIR"
run_scenario_cycle
LAST_15M_SCENARIO="$(date +%s)"

while (( $(date +%s) < END_EPOCH )); do
  now="$(date +%s)"
  check_readyz
  check_app_health
  verify_db_invariants
  sample_daemon_resources "$EVIDENCE_DIR/daemon_resources.tsv"

  if (( now - LAST_15M_SCENARIO >= 900 )); then
    run_scenario_cycle
    LAST_15M_SCENARIO="$now"
  fi
  if (( now - LAST_HOUR_CHAOS >= 3600 )); then
    run_hourly_chaos
    LAST_HOUR_CHAOS="$now"
  fi
  if (( now - LAST_6H_DOCKER >= 21600 )); then
    run_six_hour_chaos
    LAST_6H_DOCKER="$now"
  fi
  if (( now - LAST_METRICS >= METRICS_INTERVAL_SECS )); then
    collect_metrics "$(date -u +%FT%TZ)"
    collect_journal_warnings
    LAST_METRICS="$now"
  fi
  sleep "$SAMPLE_INTERVAL_SECS"
done

verify_db_invariants
collect_metrics "$(date -u +%FT%TZ)"
collect_journal_warnings
END_AUDIT_COUNT="$(db_scalar 'SELECT COUNT(*) FROM audit_event;')"
END_SCHEMA_VERSION="$(schema_version)"
END_DB_SHA256="$(sha256sum "$DB_PATH" | awk '{print $1}')"
{
  printf 'completed_at=%s\n' "$(date -u +%FT%TZ)"
  printf 'actual_duration_seconds=%s\n' "$(( $(date +%s) - START_EPOCH ))"
  printf 'final_schema_version=%s\n' "$END_SCHEMA_VERSION"
  printf 'final_audit_event_count=%s\n' "$END_AUDIT_COUNT"
  printf 'final_db_sha256=%s\n' "$END_DB_SHA256"
} >> "$EVIDENCE_DIR/metadata.txt"
python3 "$(dirname "$0")/check-soak-resource-budgets.py" --evidence-dir "$EVIDENCE_DIR" --duration-hours "$DURATION_HOURS" --idle-window-secs "$IDLE_WINDOW_SECS" \
  > "$EVIDENCE_DIR/resource_budget_check.log" 2>&1 || { cat "$EVIDENCE_DIR/resource_budget_check.log" >&2; fatal "P20 resource budgets failed"; }

log "SOAK PASSED: ${DURATION_HOURS}h, RSS slope/idle RSS/idle CPU budgets passed, zero stuck jobs, stable schema, append-only audit count"
