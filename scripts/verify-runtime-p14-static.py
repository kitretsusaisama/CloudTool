#!/usr/bin/env python3
"""P14 developer-experience source/contract verification.

This is deliberately a static and SQLite contract check. It does not claim
Rust compilation, child-process runtime qualification, or a live daemon test.
"""
from __future__ import annotations

import json
import re
import sqlite3
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CHECKS: list[str] = []


def read(rel: str) -> str:
    path = ROOT / rel
    if not path.is_file():
        raise AssertionError(f"missing required file: {rel}")
    return path.read_text(encoding="utf-8")


def require(name: str, condition: bool) -> None:
    if not condition:
        raise AssertionError(name)
    CHECKS.append(name)


# P14.1 — linked failure reports, explain and watch history.
deploy = read("crates/sovereign-core/src/use_cases/deploy.rs")
job_writer = read("crates/sovereign-core/src/ports/jobs.rs")
watch = read("crates/sovereign/src/commands_deploy.rs")
explain = read("crates/sovereign/src/commands_explain.rs")
migration = read("crates/sovereign-storage-sqlite/migrations/0041_failure_report.sql")
require("deploy emits built/resolved/started/healthy checkpoints", all(f'"step": "{step}"' in deploy or f'"step": "{step}"' in read("crates/sovereign/src/daemon_jobs.rs") for step in ("built", "resolved", "started", "healthy")))
require("progress checkpoints are fenced", "save_checkpoint(self.job_id, self.fencing_token" in job_writer)
require("progress history is bounded", "history.len() > 16" in job_writer and "drain(0..history.len() - 16)" in job_writer)
require("watch emits unseen history entries", "entries.iter().skip(history_cursor)" in watch and "history_cursor = entries.len()" in watch)
require("watch durations use durable monotonic elapsed milliseconds", 'entry.get("elapsed_ms")' in watch and 'elapsed_ms as f64 / 1000.0' in watch)
require("progress upgrade preserves elapsed offset from older receipts", 'current.created_at.as_secs()' in job_writer and '1000' in job_writer)
require("progress history deduplicates each step across retries", 'history.iter()' in job_writer and 'already_recorded' in job_writer)
require("watch propagates job-read failures", "cannot read deployment progress" in watch and "Ok(None)" in watch)
require("explain resolves deployment and job links", "get_deployment_by_job_id(job_id)" in explain and "get_job(jid).await" in explain)
require("explain does not suppress storage errors", ".ok().flatten()" not in explain)
require("failure persistence fallback is not silently discarded", "failure report could not be persisted" in deploy and "failed to persist deployment failure transition" in deploy)
require("deployment diagnostics redact even short secret values", '.filter(|value| !value.is_empty())' in deploy and 'redact_and_bound_failure("x", &["x".to_string()])' in deploy)
require("migration links job and validates failure JSON", "ADD COLUMN job_id BLOB REFERENCES job(id) ON DELETE SET NULL" in migration and "json_valid(failure_json)" in migration)
domain_deployment = read("crates/sovereign-core/src/domain/deployment.rs")
proto = read("crates/sovereign-proto/src/lib.rs")
daemon = read("crates/sovereign/src/daemon.rs")
openapi = json.loads(read("crates/sovereign/openapi.json"))
require("deployment row decode propagates job/failure column errors", 'row.try_get("job_id")?' in domain_deployment and 'row.try_get("failure_json")?' in domain_deployment)
require("dashboard wire DTO carries optional job and failure", "pub job_id: Option<String>" in proto and "pub failure: Option<DeployFailureSummary>" in proto)
require("dashboard handler serializes structured failure", "sovereign_proto::DeployFailureSummary" in daemon and "failure.class.as_str()" in daemon)
require("OpenAPI documents linked deployment failures", "job_id" in openapi["components"]["schemas"]["DeploySummary"]["properties"] and "DeployFailureSummary" in openapi["components"]["schemas"])
# The job handler records `resolved` once before invoking the use case. Later
# phases must advance in order and must not append a second `resolved` event.
handler = read("crates/sovereign/src/daemon_jobs.rs")
require("watch history starts with one resolved checkpoint", handler.count('"step": "resolved"') == 1 and deploy.count('"step": "resolved"') == 0)
require("NewDeployment constructors do not contain DeployRequest-only progress", "progress: None" not in "\n".join(re.findall(r"NewDeployment\s*\{.*?\}", "\n".join(p.read_text(encoding="utf-8") for p in ROOT.glob("crates/**/*.rs")), re.S)))

# Execute the exact migration against a minimal pre-P14 SQLite schema.
db = sqlite3.connect(":memory:")
db.execute("PRAGMA foreign_keys=ON")
db.executescript("""
CREATE TABLE job (id BLOB PRIMARY KEY);
CREATE TABLE deployment (id BLOB PRIMARY KEY, status TEXT NOT NULL);
INSERT INTO deployment(id, status) VALUES (X'00000000000000000000000000000001', 'failed');
""")
db.executescript(migration)
columns = {row[1] for row in db.execute("PRAGMA table_info(deployment)")}
require("SQLite migration adds job_id and failure_json", {"job_id", "failure_json"}.issubset(columns))
job_id = bytes.fromhex("00000000000000000000000000000002")
db.execute("INSERT INTO job(id) VALUES (?)", (job_id,))
db.execute("UPDATE deployment SET job_id=?, failure_json=? WHERE id=X'00000000000000000000000000000001'", (job_id, json.dumps({"step": "healthy", "code": "health_timeout"})))
require("SQLite migration persists linked job and valid failure JSON", db.execute("SELECT job_id, json_valid(failure_json) FROM deployment").fetchone() == (job_id, 1))
try:
    db.execute("UPDATE deployment SET failure_json='not-json'")
    raise AssertionError("SQLite accepted malformed failure JSON")
except sqlite3.IntegrityError:
    require("SQLite migration rejects malformed failure JSON", True)
db.execute("DELETE FROM job WHERE id=?", (job_id,))
require("SQLite job deletion nulls linked deployment job_id", db.execute("SELECT job_id FROM deployment").fetchone() == (None,))

# P14.2 — daemon-free dev loop, observable watcher errors and process cleanup.
dev = read("crates/sovereign/src/commands_dev.rs")
require("dev loop has watcher debounce", "DEV_RESTART_DEBOUNCE" in dev and "sleep(DEV_RESTART_DEBOUNCE)" in dev)
require("watcher reports event-stream errors", "development file watcher reported an error" in dev)
require("watcher failures stop the loop and fail the command", "event_running.store(false, Ordering::SeqCst)" in dev and "watcher_failure_result(&watcher_failure)" in dev and 'eprintln!("sovereign dev: {detail}")' in dev)
require("watcher registration failures are surfaced", "failed to initialize file watcher" in dev and "failed to watch" in dev)
require("process group configured", "process_group(0)" in dev and "CREATE_NEW_PROCESS_GROUP" in dev)
require("process group cleanup uses TERM and KILL", "Signal::SIGTERM" in dev and "Signal::SIGKILL" in dev)
require("child termination has the documented five-second grace", "DEV_CHILD_TERM_GRACE: Duration = Duration::from_secs(5)" in dev)
require("child process group has a termination regression test", "shutdown_terminates_the_entire_child_process_group" in dev)
require("non-zero dev child exit fails the command", 'return Err(AppError::Upstream(format!("development process exited with {status}")))' in dev)
require("Ctrl+C interrupts wait-for-file-change", "wait_for_reload_or_shutdown" in dev and "wait_for_shutdown(running)" in dev)
require("locked vault warning names login and incomplete environment", "child environment is incomplete" in dev and "sovereign login" in dev)
require("Windows process tree cleanup", 'taskkill' in dev and '"/T"' in dev)
require("health probe is loopback-only", 'http://127.0.0.1:{port}{path}' in dev)
require("dev output redacts child output", "redact_text(&line, &values)" in dev and "redact_text(&line, &redactions)" in dev)
require("dev redacts even short secret values", '.filter(|value| !value.is_empty())' in dev and 'redact_text("x", &["x".to_string()])' in dev)
require("secret failures are explicit and safe", "warnings" in dev and "PROTECTED_ENV_KEYS" in dev)

# P14.4 — single AppError taxonomy and canonical dry-run payload.
output = read("crates/sovereign/src/output.rs")
problem = read("crates/sovereign/src/problem.rs")
daemon = read("crates/sovereign/src/daemon.rs")
core_error = read("crates/sovereign-core/src/error.rs")
commands = read("crates/sovereign/src/commands.rs")
require("CLI JSON error codes come from AppError::code", "code: error.code().to_string()" in output and "retryable: error.retryable()" in output)
require("HTTP problem and CLI share AppError taxonomy", "err.code()" in problem and "error.code()" in output)
require("API legacy errors pass through RFC 9457 normalizer", "problem_contract_middleware" in daemon and "crate::problem::problem_response(&error, &request_id)" in daemon)
require("API normalizer maps 429 to stable retryable error", "StatusCode::TOO_MANY_REQUESTS => Some(AppError::RateLimited" in daemon and 'Self::RateLimited { .. } => \"rate_limited\"' in core_error)
require("dry-run request is versioned", '"schema_version": 1' in commands)
require("deploy dry-run declares local transport", '"transport": "local"' in commands and '"operation": "deployment.submit"' in commands)
require("dry-run test checks secret-free request", "deploy_dry_run_exposes_canonical_local_request_without_secrets" in commands)

# P14.3 — nextest, contributor script, CI shard and upgrade gates.
nextest = read(".config/nextest.toml")
script = read("scripts/dev-check.sh")
ci = read(".github/workflows/ci.yml")
contributing = read("CONTRIBUTING.md")
llms = read("crates/sovereign/llms.txt")
require("nextest quick excludes Docker and runtime E2E", "default-filter = 'not test(/docker/) and not test(/runtime_e2e/) '" in nextest or "default-filter = 'not test(/docker/) and not test(/runtime_e2e/)'" in nextest)
require("dev-check requires nextest rather than silently falling back", "cargo-nextest is required" in script and "falling back to cargo test" not in script)
require("dev-check reports pass and failure duration", "PASS  %s (%ss)" in script and "FAIL  %s (%ss, exit=%s)" in script)
require("CI has four nextest shards", "shard: [1, 2, 3, 4]" in ci and "--partition slice:${{ matrix.shard }}/4" in ci)
require("CI retains unsharded cargo test", "cargo test --workspace --locked" in ci)
require("CI invokes documented dev-loop", "./scripts/dev-check.sh --full" in ci)
require("CI has explicit upgrade drill", "--test upgrade_drill --locked" in ci)
require("CI installs and runs cargo-deny and cargo-audit", "tool: cargo-deny" in ci and "tool: cargo-audit" in ci and "cargo deny --locked check" in ci and "cargo audit --file Cargo.lock" in ci)
require("CONTRIBUTING documents nextest and dev-loop", ".config/nextest.toml" in contributing and "scripts/dev-check.sh" in contributing)
require("llms documents watch, explain and local dev", "deploy --app web --watch" in llms and "sovereign explain" in llms and "sovereign dev" in llms)

# YAML syntax, when PyYAML is available. GitHub's `on:` key is parsed by
# YAML 1.1 as a boolean; syntax validation is still what matters here.
try:
    import yaml  # type: ignore
    yaml.safe_load(ci)
    CHECKS.append("CI workflow YAML parses")
except ImportError:
    pass

print(f"P14 static qualification: {len(CHECKS)}/{len(CHECKS)} checks passed")
for name in CHECKS:
    print(f"  PASS {name}")
print("NOTE: these checks do not compile Rust or execute live process/daemon tests.")
