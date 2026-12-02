#!/usr/bin/env python3
"""P19 robustness source-contract verifier; this is not a Rust build or E2E test."""
from __future__ import annotations

import json
import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks: list[tuple[str, bool]] = []

def check(name: str, condition: bool) -> None:
    checks.append((name, bool(condition)))

def read(rel: str) -> str:
    return (ROOT / rel).read_text(encoding="utf-8")

# 19.4 — typed errors, request IDs, and normalized HTTP error envelopes.
error = read("crates/sovereign-core/src/error.rs")
problem = read("crates/sovereign/src/problem.rs")
request_id = read("crates/sovereign/src/request_id.rs")
api_json = read("crates/sovereign/src/api_json.rs")
exit_rs = read("crates/sovereign/src/exit.rs")
daemon = read("crates/sovereign/src/daemon.rs")
check("typed Overloaded, Unsupported and SchemaTooNew errors exist", all(x in error for x in ["Overloaded", "Unsupported", "SchemaTooNew"]))
check("pool timeouts map to storage overload", "PoolTimedOut" in error and 'capacity: "storage"' in error)
check("stable error code, status and retryability mapping exist", all(x in error for x in ["pub fn code(", "pub fn http_status(", "pub fn retryable("]))
check("RFC 9457 problem response emits application/problem+json", 'application/problem+json' in problem and 'pub fn problem_response' in problem)
check("internal problem details are sanitized", '"internal error"' in problem and "internal_error_details_are_withheld" in problem)
check("retryable responses carry Retry-After", "header::RETRY_AFTER" in problem and "retry_after_secs" in problem)
check("SchemaTooNew problem has recovery guidance", "Restore a verified pre-migration snapshot" in problem)
check("request ids validate syntax and bound length", "valid_request_id" in request_id and "8..=64" in request_id)
check("request ids are echoed and exposed to the inner tracing layer", 'headers_mut().insert("x-request-id"' in request_id and 'headers_mut().insert("x-request-id"' in request_id and "TraceLayer" in daemon and "x-request-id" in daemon)
check("ApiJson wraps Axum JSON rejection as validation", "FromRequest" in api_json and "Err(rejection)" in api_json and "AppError::Validation" in api_json)
check("daemon normalizes legacy API errors and bypasses JSON-RPC MCP", "problem_contract_middleware" in daemon and '"/mcp"' in daemon)
check("daemon installs request-id middleware", "request_id::request_id_middleware" in daemon)
check("exit codes are append-only and retain legacy 0-6", all(x in exit_rs for x in ["Success = 0", "Generic = 1", "Unavailable = 6", "Refused = 7", "Unsupported = 8"]))
check("CLI exposes stable AppExit error mapping", "pub fn for_error" in exit_rs and "AppError::Overloaded" in exit_rs)
output = read("crates/sovereign/src/output.rs")
job_cli = read("crates/sovereign/src/commands_job.rs")
check("CLI JSON envelope exhaustively maps appended Refused and Unsupported exit codes", 'AppExit::Refused => "forbidden"' in output and 'AppExit::Unsupported => "unsupported"' in output)
check("job CLI uses typed AppError-to-exit mapping for storage failures", "AppExit::for_error(&e)" in job_cli and "Envelope::<serde_json::Value>::err_app" in job_cli)
check("typed CLI error mapping covers schema refusal and transient rate limits", "AppError::SchemaTooNew" in exit_rs and "AppError::RateLimited" in exit_rs and "AppExit::Unavailable" in exit_rs)

# 19.2 — verified pre-migration snapshot and exact history lint.
pre = read("crates/sovereign-storage-sqlite/src/pre_migrate.rs")
storage = read("crates/sovereign-storage-sqlite/src/lib.rs")
lint = read("crates/sovereign-storage-sqlite/tests/migration_lint.rs")
check("migration snapshot runs before SQLx migration", "pre_migrate::snapshot_if_needed(&pool, path).await?" in storage and storage.index("pre_migrate::snapshot_if_needed") < storage.index("Self::from_pool(pool).await?"))
check("snapshot validates schema head even when snapshots are disabled", "current > MIGRATION_HEAD" in pre and "if !enabled || current >= MIGRATION_HEAD" in pre)
check("newer schema produces typed refusal", "AppError::SchemaTooNew" in pre)
check("pre-migration snapshot checks conservative free space", "checked_mul(2)" in pre and "SNAPSHOT_RESERVE_BYTES" in pre and "free_bytes(parent)" in pre)
check("snapshot uses VACUUM INTO and integrity_check", "VACUUM INTO" in pre and "PRAGMA integrity_check" in pre)
check("snapshot is owner-only and fsynced before migration", "Permissions::from_mode(0o600)" in pre and "file.sync_all()" in pre and "File::open(parent)?.sync_all()" in pre)
check("legacy populated databases without migration ledger are snapshotted", "pre-ledger tables" in pre and "populated_database_without_sqlx_ledger" in pre)
check("snapshot opt-out still tests newer-schema refusal", "snapshot_opt_out_does_not_bypass_newer_schema_refusal" in pre)
check("snapshot pruning is constrained to own filename grammar", "prune_snapshots" in pre and "pre-migrate-v" in pre and "metadata.is_file()" in pre)
check("migration lint checks exact SHA-256 grandfathering", "REBUILD_ALLOWLIST" in lint and "sha256" in lint)
check("migration lint rejects destructive DDL and foreign-key pragma", all(x in lint for x in ["DROP TABLE", "DROP COLUMN", "RENAME TO", "PRAGMA FOREIGN_KEYS"]))
check("migration lint rejects malformed filenames and duplicate versions", "NNNN_snake_case.sql" in lint and "duplicate migration version" in lint)
check("migration lint locks actual head and historical gaps", "const HEAD: i64 = 62" in lint and "HISTORICAL_GAPS" in lint)
check("migration lint has destructive/pragma negative tests", "linter_rejects_a_new_destructive_migration" in lint and "linter_rejects_pragma_foreign_keys_outside_historical_exceptions" in lint)
check("pre-migration unit tests cover snapshot privacy and disabled snapshot guard", "populated_database_without_sqlx_ledger_is_snapshotted_as_version_zero" in pre and "snapshot_opt_out_does_not_bypass_newer_schema_refusal" in pre)

# 19.3 — admission, bounded queue, body limits and disk pause.
admission = read("crates/sovereign/src/admission.rs")
jobs = read("crates/sovereign-storage-sqlite/src/jobs.rs")
orchestrator = read("crates/sovereign-core/src/use_cases/orchestrator.rs")
disk = read("crates/sovereign-core/src/use_cases/disk.rs")
metrics = read("crates/sovereign-core/src/use_cases/metrics.rs")
commands_daemon = read("crates/sovereign/src/commands_daemon.rs")
check("admission has independent operator/webhook/MCP/auth/stream classes", all(f"pub {x}: usize" in admission for x in ["operator", "webhook", "mcp", "auth_agent", "streams"]))
check("admission configuration parses bounded environment values", "pub fn from_env()" in admission and "SOVEREIGN_ADMISSION_WAIT_MS" in admission)
check("admission returns bounded overload and records rejection metric", "AppError::Overloaded" in admission and "sovereign_admission_rejected_total" in admission)
check("stream permit is retained until response body consumption", "hold_permit_for_response" in admission and "body.into_data_stream()" in admission)
check("stream permit lifecycle and admission saturation have unit tests", "stream_permit_is_held_until_the_body_is_consumed" in admission and "acquire_rejects_after_bounded_wait" in admission)
check("queue admission checks idempotency before counting live jobs", jobs.index("let duplicate_exists") < jobs.index("let live: i64") and "capacity: \"jobs\"" in jobs)
check("queue cap is configurable and validated", "SOVEREIGN_MAX_LIVE_JOBS" in storage and "1_000_000" in storage)
check("queue-full retry regression test exists", "global_live_job_cap_refuses_before_insert_but_preserves_idempotent_retry" in storage)
check("engine disk guard runs before materialize and fill_pool", "self.status.disk_low.store(low" in orchestrator and orchestrator.index("self.status.disk_low.store(low") < orchestrator.index("self.materialize(now") and "report.disk_low = true" in orchestrator)
check("engine disk guard still reaps and settles before pausing", orchestrator.index("self.reap(now") < orchestrator.index("self.status.disk_low.store(low"))
check("disk free-space probe reports unknown on unsupported platforms", "statvfs" in disk and "None" in disk and "cfg(not(unix))" in disk)
check("disk-low metric is registered in the closed metric registry", '"sovereign_engine_disk_low"' in metrics)
check("admission rejection metric is registered in the closed metric registry", '"sovereign_admission_rejected_total"' in metrics)
check("daemon installs per-route admission and bounded route body limits", "admission::admit" in daemon and "webhook_body_bytes" in daemon and "api_body_bytes" in daemon and "1024 * 1024" in daemon)
check("daemon removes old global concurrency cap", "ConcurrencyLimitLayer" not in daemon)
check("engine knobs are strictly parsed at startup", "SOVEREIGN_ENGINE_TICK_MS" in commands_daemon and "SOVEREIGN_ENGINE_MIN_FREE_MB" in commands_daemon)

# 19.1 — compile-out fault points and runtime recovery rules.
faults = read("crates/sovereign-faults/src/lib.rs")
root_cargo = tomllib.loads(read("Cargo.toml"))
core_cargo = tomllib.loads(read("crates/sovereign-core/Cargo.toml"))
sovereign_cargo = tomllib.loads(read("crates/sovereign/Cargo.toml"))
rollback = read("crates/sovereign-core/src/use_cases/rollback.rs")
webhook = read("crates/sovereign/src/webhook.rs")
backup = read("crates/sovereign-core/src/use_cases/backup.rs")
check("fault crate is a workspace member", "crates/sovereign-faults" in root_cargo["workspace"]["members"])
check("fault-injection feature is off by default and compile-out no-op", "default = []" in read("crates/sovereign-faults/Cargo.toml") and "#[cfg(not(feature = \"fault-injection\"))]" in faults and "#[inline(always)]" in faults)
check("fault injection parser supports bounded pause and crash actions", "SOVEREIGN_FAULT_AT" in faults and "pause:" in faults and "Action::Crash" in faults and "ms.min(600_000)" in faults)
check("core and CLI expose explicit opt-in fault-injection features", "fault-injection" in core_cargo["features"] and "fault-injection" in sovereign_cargo["features"])
points = {
    "deploy.after_lease": ("crates/sovereign-core/src/use_cases/deploy.rs", "DEPLOY_AFTER_LEASE"),
    "deploy.after_container_create": ("crates/sovereign-core/src/use_cases/deploy.rs", "DEPLOY_AFTER_CREATE"),
    "deploy.after_health": ("crates/sovereign-core/src/use_cases/deploy.rs", "DEPLOY_AFTER_HEALTH"),
    "deploy.after_route_push": ("crates/sovereign-core/src/use_cases/deploy.rs", "DEPLOY_AFTER_ROUTE_PUSH"),
    "deploy.after_settle": ("crates/sovereign-core/src/use_cases/deploy.rs", "DEPLOY_AFTER_SETTLE"),
    "rollback.after_stop": ("crates/sovereign-core/src/use_cases/rollback.rs", "ROLLBACK_AFTER_STOP"),
    "rollback.after_pointer": ("crates/sovereign-core/src/use_cases/rollback.rs", "ROLLBACK_AFTER_POINTER"),
    "webhook.after_inbox_insert": ("crates/sovereign/src/webhook.rs", "WEBHOOK_AFTER_INBOX"),
    "job.after_checkpoint": ("crates/sovereign-core/src/use_cases/orchestrator.rs", "JOB_AFTER_CHECKPOINT"),
    "backup.after_snapshot": ("crates/sovereign-core/src/use_cases/backup.rs", "BACKUP_AFTER_SNAPSHOT"),
}
for name, (source, constant) in points.items():
    check(f"fault point is declared and called: {name}", name in faults and constant in read(source) and "sovereign_faults::at" in read(source))
deploy = read("crates/sovereign-core/src/use_cases/deploy.rs")
check("deploy settlement fault fires after durable lease-release attempt", deploy.index("release_deploy_lease") < deploy.index("DEPLOY_AFTER_SETTLE"))
check("container ownership labels and exact image gate adoption", "io.sovereign.deployment_id" in deploy and "observed.image != pinned" in deploy)
check("container creation requires authoritative not-found; unsupported inspection fails closed", "Ok(None) =>" in deploy and "Err(AppError::Unsupported(_)) =>" in deploy and "cannot safely create or adopt" in deploy and "Ok(None) | Err(AppError::Unsupported(_))" not in deploy)
check("container recovery starts only Created/Exited and rejects unsafe states", "container_needs_start" in deploy and "State::Created | State::Exited" in deploy and "State::Paused | State::Removing | State::Dead | State::Unknown" in deploy)
check("container lifecycle recovery test covers safe and unsafe states", "container_recovery_starts_only_created_or_exited_containers" in deploy)
check("Docker runtime implements authoritative container inspection", "inspect_container" in read("crates/sovereign-runtime-docker/src/lib.rs"))
check("fault injection subprocess test isolates process abort", (ROOT / "crates/sovereign-faults/tests/fault_process.rs").exists() and "crash_action_aborts_only_the_child_process" in read("crates/sovereign-faults/tests/fault_process.rs"))
ci = read(".github/workflows/ci.yml")
check("CI runs P12-P19 source verifiers", all(f"verify-runtime-p{phase}-static.py" in ci for phase in [12, 13, 14, 15, 16, 17, 18, 19]))
check("CI runs fault-injection child-process test", "cargo test --locked -p sovereign-faults --features fault-injection --test fault_process" in ci)

# Static qualification / package integrity meta checks.
check("P19 plan exists", (ROOT / "docs/plans/features/19-robustness.md").exists())
check("P19 code does not claim live process crash matrix is complete", "process-kill" in read("docs/plans/features/19-robustness.md").lower())

failed = [name for name, passed in checks if not passed]
for name, passed in checks:
    print(("PASS " if passed else "FAIL ") + name)
print(f"\nP19 static verification: {len(checks)-len(failed)}/{len(checks)} checks passed")
if failed:
    raise SystemExit(1)
