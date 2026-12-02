#!/usr/bin/env python3
"""Source-contract verifier for P20/F24/T22.

This is deliberately static: it catches missing wiring and unsafe drift, but
it does not pretend to replace cargo test, benchmarks, Docker or a 72-hour soak.
"""
from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks: list[tuple[str, bool]] = []


def read(path: str) -> str:
    return (ROOT / path).read_text(encoding="utf-8")


def check(name: str, condition: bool) -> None:
    checks.append((name, bool(condition)))


health = read("crates/sovereign-core/src/use_cases/health.rs")
deploy = read("crates/sovereign-core/src/use_cases/deploy.rs")
state = read("crates/sovereign-core/src/state.rs")
engine = read("crates/sovereign-core/src/use_cases/orchestrator.rs")
reconcile = read("crates/sovereign-core/src/use_cases/reconcile.rs")
runtime = read("crates/sovereign-core/src/ports/runtime.rs")
docker = read("crates/sovereign-runtime-docker/src/lib.rs")
sqlite = read("crates/sovereign-storage-sqlite/src/lib.rs")
storage_port = read("crates/sovereign-core/src/ports/storage.rs")
daemon = read("crates/sovereign/src/daemon.rs")
doctor = read("crates/sovereign/src/commands_doctor.rs")
db_cmd = read("crates/sovereign/src/commands_db.rs")
audit_cmd = read("crates/sovereign/src/commands_audit.rs")
cli = read("crates/sovereign/src/cli.rs")
route_test = read("crates/sovereign-storage-sqlite/tests/route_reconcile_integration.rs")
footprint_test = read("crates/sovereign-storage-sqlite/tests/p20_sqlite_footprint.rs")
concurrency_test = read("crates/sovereign-storage-sqlite/tests/concurrency.rs")
route_bench = read("crates/sovereign-storage-sqlite/benches/route_derive.rs")
audit_bench = read("crates/sovereign-storage-sqlite/benches/audit_query.rs")
deployment_bench = read("crates/sovereign-storage-sqlite/benches/deployment_list.rs")
deploy_lease_test = read("crates/sovereign-core/tests/deploy_lease.rs")
audit_storage = read("crates/sovereign-storage-sqlite/src/audit.rs")
audit_roundtrip_test = read("crates/sovereign-storage-sqlite/tests/audit_kind_roundtrip.rs")
engine_scenarios_test = read("crates/sovereign-storage-sqlite/tests/engine_scenarios.rs")
reconcile_integration_test = read("crates/sovereign-storage-sqlite/tests/route_reconcile_integration.rs")
daemon_command = read("crates/sovereign/src/commands_daemon.rs")
soak = read("scripts/soak.sh")
soak_control = read("scripts/soak-control.sh")
budget_checker = read("scripts/check-soak-resource-budgets.py")
budget_tests = read("scripts/test-soak-resource-budgets.py")
warm_deploy_bench = read("scripts/bench-deploy-warm.py")
ci = read(".github/workflows/ci.yml")
perf = read(".github/workflows/perf.yml")
soak_workflow = read(".github/workflows/soak.yml")
perf_deploy_workflow = read(".github/workflows/perf-deploy.yml")

# 20.1 — bounded probes, step timings, event-driven wakeups, digest pins.
check("health probe accepts per-attempt and whole-budget limits", "pub async fn probe_http_until" in health and "per_attempt: Duration" in health and "budget: Duration" in health)
check("probe uses 100ms first-two-seconds cadence", "Duration::from_millis(100)" in health and "elapsed < Duration::from_secs(2)" in health)
check("probe uses 500ms post-two-second cadence", "Duration::from_millis(500)" in health)
check("attempt is bounded by remaining deadline", "per_attempt.min(remaining)" in health)
check("probe preserves the last observed error", "last_error.or_else" in health)
check("slow-start integration test covers 1.2 seconds", "probe_honours_slow_startup_budget_at_twelve_hundred_milliseconds" in health)
check("fast-start integration test covers 50ms within 150ms", "probe_detects_a_fifty_millisecond_starter_within_one_hundred_fifty_ms" in health)
check("probe exhaustion test preserves HTTP 503", "probe_preserves_the_last_http_error_when_budget_expires" in health and 'Some("http 503")' in health)
check("health timeout has strict 1..300 second range", "SOVEREIGN_HEALTH_TIMEOUT_SECS" in deploy and "1..=300" in deploy)
check("health timeout is parsed before lease side effect", deploy.index("configured_health_timeout()?") < deploy.index("acquire_deploy_lease"))
check("closed six deploy-step labels", all(f'DeployStepTimer::new("{label}")' in deploy for label in ("pull", "create", "start", "probe", "route", "persist")))
check("step histogram records seconds", 'sovereign_deploy_step_duration_seconds' in deploy and "as_secs_f64()" in deploy)
check("pull timer closes immediately after pull resolution", "drop(_pull_timer)" in deploy and deploy.index("drop(_pull_timer)") < deploy.index('DeployStepTimer::new("persist")'))
check("wake handles are attached to shared app state", "pub struct WakeHandles" in state and "pub wake: WakeHandles" in state)
check("engine exposes a wake handle", "pub fn wake_handle" in engine and "self.wake.clone()" in engine)
check("engine run loop selects on event wake", "_ = self.wake.notified()" in engine)
check("engine wake permit causes immediate tick", engine.count("self.tick(Timestamp::now()).await") >= 2)
check("engine wake regression covers pre-run permit and post-submit latency", "engine_wake_permit_sent_before_run_is_not_lost" in engine_scenarios_test and "engine_wake_after_durable_submit_is_serviced_within_quarter_second" in engine_scenarios_test)
check("reconciler exposes a wake handle", "pub fn wake_handle" in reconcile)
check("reconciler wake is ignored during backoff floor", "Consume and ignore wake permits during the backoff" in reconcile and reconcile.count("_ = self.wake.notified() => {}") >= 2)
check("reconciler backoff test proves repeated wake events do not reapply failed routes", "reconciler_wake_events_are_consumed_during_backoff_without_proxy_hammering" in reconcile_integration_test and "proxy.applies.load(Ordering::SeqCst), 1" in reconcile_integration_test)
check("durable webhook enqueue wakes engine", "wake_engine_after_enqueue" in read("crates/sovereign/src/webhook.rs"))
check("durable job deploy enqueues route reconciliation", "enqueue_route_reconcile_after_mutation" in read("crates/sovereign/src/daemon_jobs.rs"))
check("runtime port has backward-compatible image digest method", "async fn image_digest" in runtime and "Ok(None)" in runtime)
check("Docker adapter inspects repo digest or image ID", "async fn image_digest" in docker and "inspect_image(image)" in docker)
check("only pinned digest refs can skip pull", "split_once(\"@sha256:\")" in deploy and "already_have_digest" in deploy)
check("tags and missing digest still pull", "if already_have_digest" in deploy and "pull_image(&image)" in deploy)
check("matching local digest has an executable regression test", "digest_pinned_redeploy_skips_pull_when_host_has_same_digest" in deploy_lease_test and "runtime.pulled.lock().unwrap().is_empty()" in deploy_lease_test)

# 20.2 — SQLite tuning and measured process footprint.
check("SQLite page cache configured at 16MiB", '.pragma("cache_size", "-16000")' in sqlite)
check("SQLite temporary storage uses memory", '.pragma("temp_store", "MEMORY")' in sqlite)
check("SQLite WAL checkpoint is 4000 pages", '.pragma("wal_autocheckpoint", "4000")' in sqlite)
check("PRAGMA optimize after migrations", "PRAGMA optimize" in sqlite and "migrate!" in sqlite)
check("PRAGMA optimize is best-effort on shutdown", "optimize_and_close" in sqlite and "during SQLite shutdown" in sqlite)
check("daemon always optimizes/checkpoints SQLite after engine drain", "orchestrator.shutdown().await;\n    store.optimize_and_close().await;" in daemon_command and "let daemon_result = daemon::run(" in daemon_command)
check("production SQLite pool remains at one until real qualification", ".max_connections(1)" in sqlite)
check("pragma test verifies every open pool path", "open_existing(&path)" in footprint_test and "cache_size_2" in footprint_test)
check("VACUUM INTO regression verifies shrink, integrity, FK and row-count preservation", "vacuum_into_compaction_returns_free_pages_and_preserves_every_table_count" in footprint_test and "before_counts" in footprint_test and "after_size < before_size" in footprint_test and "integrity_check" in footprint_test and "foreign_key_violation_count" in footprint_test)
check("concurrency gate uses eight readers and candidate four-reader pool", "for _ in 0..8" in concurrency_test and "pool(&path, 4)" in concurrency_test)
check("concurrency gate includes independent writer for five seconds", "Duration::from_secs(5)" in concurrency_test and "writer insert" in concurrency_test)
check("WAL readers can proceed during active write transaction", "wal_reader_completes_while_another_connection_holds_an_uncommitted_writer" in concurrency_test)
check("RSS gauge uses Linux process RSS", "process_rss_bytes" in daemon and "/proc/self/statm" in daemon)
check("database size gauge reports main WAL and freelist", "sovereign_db_size_bytes" in daemon and '"main"' in daemon and '"wal"' in daemon and '"freelist"' in daemon)
check("footprint gauges refresh every 30 seconds independent of scrape", "Duration::from_secs(30)" in daemon and "refresh_footprint_metrics" in daemon)
check("doctor reports effective cache size units", "unsigned_abs()" in doctor and "KiB" in doctor and "database_footprint" in doctor)
check("doctor warns above 25 percent freelist", "ratio > 0.25" in doctor and "sovereign db compact --yes" in doctor)
check("boot benchmark spawns actual version child process", "Command::new(&exe)" in read("crates/sovereign/src/commands_bench.rs") and '"version"' in read("crates/sovereign/src/commands_bench.rs"))
check("boot benchmark default is 50 runs and threshold 50ms", "default_value_t = 50" in cli and "50_000_000" in read("crates/sovereign/src/commands_bench.rs"))

# 20.3 — single-query route inventory and scale gates.
check("storage port has a backward-compatible route inventory method", "async fn route_inventory" in storage_port and "get_current_deployment" in storage_port and "list_domains" in storage_port)
check("SQLite route inventory uses one JOIN statement", "async fn route_inventory" in sqlite and "JOIN deployment" in sqlite and "LEFT JOIN domain" in sqlite)
check("SQLite inventory filters archived apps and verified domains", "a.status != 'archived'" in sqlite and "dm.verified_at IS NOT NULL" in sqlite)
check("reconciler consumes the route inventory port", "storage.route_inventory().await?" in reconcile)
check("1000 randomized route equivalence cases", "route_inventory_matches_slow_oracle_for_1000_randomized_states" in route_test)
check("route benchmark defaults to 1000 apps and supports nightly 10k routes", "DEFAULT_APPS: usize = 1_000" in route_bench and "P20_ROUTE_BENCH_APPS" in route_bench and "NIGHTLY_10K_BUDGET_P95_MS" in route_bench)
check("route benchmark gates PR at 200ms and nightly 10k at 500ms", "PR_BUDGET_P95_MS: f64 = 200.0" in route_bench and "NIGHTLY_10K_BUDGET_P95_MS: f64 = 500.0" in route_bench)

# 20.4 — database size/compaction and append-only audit export.
check("CLI exposes db size and compact", "pub enum DbCmd" in cli and "Size" in cli and "Compact" in cli)
check("db size reports page and freelist statistics", "freelist_count" in db_cmd and "page_size" in db_cmd and "wal_file_bytes" in db_cmd)
check("db compact requires explicit yes", "required = true" in cli and "DbCmd::Compact" in db_cmd)
check("db compact refuses live daemon and live jobs", "daemon is reachable" in db_cmd and "live jobs are present" in db_cmd)
check("db compact uses VACUUM INTO", "vacuum_into(&staged)" in db_cmd)
check("db compact validates integrity, FK, and all table row counts", "integrity_check" in db_cmd and "foreign_key_violation_count" in db_cmd and "table_row_counts" in db_cmd)
check("db compact retains rollback link and fsyncs publication", "hard_link(&path, &rollback)" in db_cmd and "sync_directory(parent)" in db_cmd)
check("CLI exposes audit list and export", "pub enum AuditCmd" in cli and "List" in cli and "Export" in cli)
check("audit export uses immutable ID cursor", "query_audit_page" in audit_cmd and "after_id = id" in audit_cmd and "through_id" in audit_cmd)
check("audit export is JSONL and append-only", 'write_all(b"\\n")' in audit_cmd and "append-only audit ledger" in audit_cmd)
check("audit export stages private file and fsyncs", "options.mode(0o600)" in audit_cmd and "file.sync_all()" in audit_cmd)
check("audit export publishes without overwriting", "hard_link(&staging, target)" in audit_cmd)
check("SQLite audit decoder preserves job and exec kinds", '"job" => AuditKind::Job' in audit_storage and '"exec" => AuditKind::Exec' in audit_storage)
check("all 12 audit kinds round-trip through normal and export readers", "all_audit_kinds_round_trip_through_sqlite_and_id_pagination" in audit_roundtrip_test and "query_audit_page" in audit_roundtrip_test and "AuditKind::Job" in audit_roundtrip_test and "AuditKind::Exec" in audit_roundtrip_test)
check("JSONL export regression covers multiple pages and same-timestamp IDs", "jsonl_export_streams_multiple_pages_in_id_order_without_mutation" in audit_cmd and "const ROWS: usize = 2_053" in audit_cmd and "strictly ascending" in audit_cmd)
check("audit benchmark defaults to 100k and supports 1M nightly", "DEFAULT_ROWS: i64 = 100_000" in audit_bench and "P20_AUDIT_ROWS" in audit_bench and "1_000_000" in audit_bench)
check("audit benchmark enforces 10ms PR and 20ms nightly", "PR_P95_LIMIT_100_MS: f64 = 10.0" in audit_bench and "NIGHTLY_P95_LIMIT_MS: f64 = 20.0" in audit_bench)

# Soak: true 72h duration, independent idle preflight, detached service, budgets.
check("soak requires a disposable host opt-in", "SOAK_CONFIRM_DISPOSABLE_HOST" in soak and '== "YES"' in soak)
check("soak requires 10 active apps and zero live jobs", "EXPECTED_IDLE_APPS" in soak and "live_jobs" in soak and "active_app_count" in soak)
check("idle window occurs before the 72h clock starts", soak.index("run_idle_budget_window") < soak.index("soak_target_duration_seconds") and "soak_started_at" in soak)
check("soak runs for the requested full duration after preflight", "END_EPOCH=$((START_EPOCH + DURATION_HOURS * 3600))" in soak and "actual_duration_seconds" in soak)
check("soak samples daemon RSS and CPU from procfs", "/proc/$pid/status" in soak and "/proc/$pid/stat" in soak and "cpu_pct" in soak)
check("resource checker enforces per-process RSS slope", "per_process_slopes" in budget_checker and "worst per-process RSS slope" in budget_checker)
check("resource checker enforces full idle sample span", "idle_span < args.idle_window_secs" in budget_checker)
check("resource-budget tests accept healthy and reject leak/short idle", "valid 72-hour evidence accepted" in budget_tests and "short idle preflight" in budget_tests)
check("soak-control supports start status collect", all(action in soak_control for action in ("start)", "status)", "collect)")))
check("soak-control starts detached persistent systemd service", "systemd-run --no-block" in soak_control and "RuntimeMaxSec" in soak_control)
check("soak control copies immutable run evidence and mode-600 environment", "install -m 700" in soak_control and "chmod 600" in soak_control)
check("soak collection refuses active service and no-overwrite archive", "soak is still running" in soak_control and "refusing to overwrite archive" in soak_control)
check("soak archive uses exclusive staging and atomic no-clobber publish", "mktemp \"${ARCHIVE}.tmp.XXXXXX\"" in soak_control and 'ln -- "$ARCHIVE_TMP" "$ARCHIVE"' in soak_control)
check("soak workflow uses short bounded control job", "timeout-minutes: 10" in soak_workflow and "start, status, collect" in soak_workflow)
check("CI runs P20 static and soak checker tests", "verify-runtime-p20-static.py" in ci and "test-soak-resource-budgets.py" in ci)
check("CI runs route and audit storage benches", "--bench route_derive" in ci and "--bench audit_query" in ci)
check("CI executes 50-run real process boot budget", "bench boot --iterations 50" in ci)
check("nightly workflow runs 10k routes and 1M audit rows", "P20_ROUTE_BENCH_APPS: \"5000\"" in perf and "P20_AUDIT_ROWS: \"1000000\"" in perf)
check("nightly workflow also gates 100k deployment history under 10ms", "P20_DEPLOYMENT_ROWS: \"100000\"" in perf and "--bench deployment_list" in perf and "P95_LIMIT_MS: f64 = 10.0" in deployment_bench)
check("warm deploy bench requires a disposable host and exact local 10MB digest", "P20_CONFIRM_DISPOSABLE_HOST" in warm_deploy_bench and "@sha256:" in warm_deploy_bench and "MAX_IMAGE_BYTES = 10_000_000" in warm_deploy_bench)
check("warm deploy bench measures 20 runs against p50/p95 budgets", "RUNS = 20" in warm_deploy_bench and "P50_LIMIT_SECONDS = 10.0" in warm_deploy_bench and "P95_LIMIT_SECONDS = 60.0" in warm_deploy_bench)
check("dedicated nightly Docker runner invokes warm deploy qualification", "sovereign-perf-docker" in perf_deploy_workflow and "bench-deploy-warm.py" in perf_deploy_workflow and "schedule:" in perf_deploy_workflow)

# Static syntax/format checks for scripts and workflow documents.
for script in ("scripts/soak.sh", "scripts/soak-control.sh"):
    result = subprocess.run(["bash", "-n", str(ROOT / script)], capture_output=True, text=True)
    check(f"{script} bash syntax", result.returncode == 0)
for script in ("scripts/check-soak-resource-budgets.py", "scripts/test-soak-resource-budgets.py", "scripts/bench-deploy-warm.py"):
    result = subprocess.run([sys.executable, "-m", "py_compile", str(ROOT / script)], capture_output=True, text=True)
    check(f"{script} Python syntax", result.returncode == 0)

try:
    import yaml  # type: ignore
    for workflow in (".github/workflows/ci.yml", ".github/workflows/perf.yml", ".github/workflows/soak.yml", ".github/workflows/perf-deploy.yml"):
        # YAML 1.1 treats the GitHub `on` key as boolean; load syntax only.
        yaml.safe_load(read(workflow))
        check(f"{workflow} YAML parses", True)
except ImportError:
    check("PyYAML installed for workflow syntax validation", False)
except Exception as exc:  # noqa: BLE001
    check(f"workflow YAML parse ({exc})", False)

failed = [name for name, passed in checks if not passed]
for name, passed in checks:
    print(f"{'PASS' if passed else 'FAIL'}: {name}")
print(f"P20 static verification: {len(checks) - len(failed)}/{len(checks)} passed")
if failed:
    print("Failed checks:", file=sys.stderr)
    for name in failed:
        print(f"  - {name}", file=sys.stderr)
    raise SystemExit(1)
