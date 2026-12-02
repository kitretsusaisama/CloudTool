#!/usr/bin/env python3
"""P15 preview-environment source and SQLite contract verifier.

This verifies source invariants and applies the real preview migrations to an
isolated SQLite database. It does not replace Rust compilation or live GitHub,
OCI-builder, Docker, proxy, and daemon qualification.
"""
from __future__ import annotations

import json
import sqlite3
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


preview_domain = read("crates/sovereign-core/src/domain/preview.rs")
preview_usecase = read("crates/sovereign-core/src/use_cases/preview.rs")
storage_port = read("crates/sovereign-core/src/ports/storage.rs")
sqlite_preview = read("crates/sovereign-storage-sqlite/src/preview.rs")
sqlite_tests = read("crates/sovereign-storage-sqlite/tests/preview_storage.rs")
handler = read("crates/sovereign/src/daemon_jobs.rs")
domain_storage = read("crates/sovereign-storage-sqlite/src/domain.rs")
webhook = read("crates/sovereign/src/webhook.rs")
commands = read("crates/sovereign/src/commands_preview.rs")
command_dispatch = read("crates/sovereign/src/commands.rs")
rbac = read("crates/sovereign-core/src/rbac.rs")
cli = read("crates/sovereign/src/cli.rs")
openapi = json.loads(read("crates/sovereign/openapi.json"))
llms = read("crates/sovereign/llms.txt")
readme = read("README.md")
plan = read("docs/plans/features/15-preview-environments.md")

# P15.1 — domain model, immutable per-preview consent, bounded DNS names,
# database admission and optimistic transition guards.
require("preview lifecycle has explicit six-state model", all(f"{name}" in preview_domain for name in ("Pending", "Building", "Live", "Failed", "Destroying", "Destroyed")))
require("failed rows retain capacity until teardown", "pub fn occupies_capacity" in preview_domain and "Self::Failed" in preview_domain and "p.status.occupies_capacity()" in preview_usecase and "p.status.occupies_capacity()" in commands)
require("per-preview secret consent is persisted separately from policy", "pub with_secrets: bool" in preview_domain and "with_secrets" in sqlite_preview and "preview.with_secrets" in preview_usecase)
require("built revision is distinct from desired revision", "pub built_commit_sha: Option<String>" in preview_domain and "built_commit_sha" in sqlite_preview)
require("preview creation is a single atomic capacity admission", "INSERT INTO preview_environment" in sqlite_preview and "SELECT p.max_live" in sqlite_preview and "e.status IN ('pending','building','live','failed')" in sqlite_preview)
require("sync update checks enabled policy and capacity atomically", "update_preview_revision" in sqlite_preview and "p.enabled = 1" in sqlite_preview and "status NOT IN ('destroying','destroyed')" in sqlite_preview)
require("preview build checkpoint compares desired commit", "set_preview_build" in sqlite_preview and "commit_sha IS ?" in sqlite_preview and "built_commit_sha" in sqlite_preview)
require("live publication compares desired and built commit", "mark_preview_live" in sqlite_preview and "commit_sha IS ? AND built_commit_sha IS ?" in sqlite_preview)
require("terminal lifecycle cannot be reversed by normal status update", "status = 'destroying' AND ? IN ('destroying','destroyed')" in sqlite_preview and "status = 'destroyed' AND ? = 'destroyed'" in sqlite_preview)
require("legacy commit mutation also respects teardown fence", "WHERE id = ? AND status NOT IN ('destroying','destroyed')" in sqlite_preview and "preview is missing or teardown already owns its lifecycle" in sqlite_preview)
require("terminal lifecycle cannot be reversed by stub storage", "terminal_transition_allowed" in read("crates/sovereign-core/src/use_cases/test_store.rs"))
require("verified parent domain policy is required before routing", "add_preview_domain_from_wildcard" in storage_port and "add_preview_domain_from_wildcard" in preview_usecase)
require("inherited preview domain does not copy parent token", "verification_token, verified_at" in domain_storage and "NULL, ?, ?, ?, ?, ?" in domain_storage)
require("inherited route insert is atomically fenced by preview lifecycle", "INSERT INTO domain" in domain_storage and "WHERE EXISTS (SELECT 1 FROM preview_environment p" in domain_storage and "p.status NOT IN ('destroying', 'destroyed')" in domain_storage and "inserted.rows_affected() != 1" in domain_storage)
require("active branch has database uniqueness including teardown", "uq_preview_open_branch" in read("crates/sovereign-storage-sqlite/migrations/0042_preview_environment.sql") and "'destroying'" in read("crates/sovereign-storage-sqlite/migrations/0042_preview_environment.sql"))
require("DNS naming validates label grammar and total hostname", "is_ascii" in preview_domain and "253" in preview_domain and "63" in preview_domain)

# P15.2 — convergent up/down job lifecycle and real deploy reuse.
require("preview up/down handlers are registered", "PREVIEW_UP" in handler and "PREVIEW_DOWN" in handler and "PreviewHandler" in handler)
require("preview up converges to down after teardown wins", "PreviewStatus::Destroying" in handler and "PreviewStatus::Destroyed" in handler and "execute_preview_down" in handler)
require("preview inspect storage failures remain retryable", '"inspect preview storage: {e}"' in handler)
require("preview up uses the shared deploy use case", "deploy::start_deploy" in preview_usecase or "start_deploy" in preview_usecase)
require("preview down fails closed on teardown effects", "execute_preview_down" in preview_usecase and "?" in preview_usecase and "delete_secret" in preview_usecase)
require("down on destroyed preview is a no-op", "if preview.status == PreviewStatus::Destroyed {\n        return Ok(());\n    }" in preview_usecase)
require("preview secrets are copied only after explicit consent", "if preview.with_secrets" in preview_usecase and "Zeroizing" in preview_usecase)
require("Git build requires configured source and OCI builder", "base application has no configured Git source" in handler and "ports::build::BuildPort" in handler and "branch preview requires a configured OCI build engine" in handler)
require("Git checkout verifies commit and supports abbreviated SHA", "fetch_checkout" in handler and "resolve_commit" in handler and "starts_with(&requested_lower)" in handler)
require("deploy key is restricted to exact configured repository", "exact configured repository" in handler and "key_secret_ref" in handler)
require("build checkout uses private temporary directory and cleanup", "mode(0o700)" in handler and "struct PreviewCheckout" in handler and "PreviewCheckout(root.clone())" in handler)
require("build subpath rejects symlink/path escape", "canonicalize(&candidate)" in handler and "starts_with(&root_canonical)" in handler)
require("preview image reference is digest qualified", "sha256:" in handler and "image_ref" in handler)
require("reaper scheduled every 15 minutes with bounded batch", "Cadence::every(job_kind::PREVIEW_REAP, 900)" in handler and "PREVIEW_REAP" in handler and "due.into_iter().take(32)" in handler)
require("reaper enqueues down jobs rather than deleting records", "preview.down" in handler and "submit_job" in handler)
require("reaper preserves expiry-first output ordering", "let mut to_destroy = Vec::new()" in preview_usecase and "if seen.insert(p.id)" in preview_usecase and "to_destroy.into_iter().collect()" not in preview_usecase)
require("reaper schedules stale destroying rows for reconciliation", "p.status == PreviewStatus::Destroying" in preview_usecase and "teardown exceeded recovery grace" in preview_usecase)
require("reaper defers to active prior teardown jobs", "retrying_interrupted_teardown" in handler and "previous_job.state.is_terminal()" in handler)
require("reaper retry key is anchored to previous job for crash-safe enqueue", '"preview-down:{}:reap:{}"' in handler and "prev.job_id.map(|id| id.to_string())" in handler)

# P15.3 — signed PR events, repo authorization, delivery inbox and idempotent
# dispatch. Push dispatch remains in its separate branch.
require("PR webhook requires HMAC even if auto-deploy is off", 'event_header == Some("pull_request")' in webhook and "WEBHOOK_HMAC_SECRET is required" in webhook)
require("X-GitHub-Event selects parser and rejects header/body mismatch", 'event_header == Some("pull_request")' in webhook and "pull_request payload delivered with push event header" in webhook)
require("unknown PR action is accepted and ignored", "IgnoredPullRequest" in webhook and "pull_request action {action} ignored" in webhook)
require("PR base repository and configured Git source are checked", "configured Git source" in webhook and "git_source" in webhook and "base_branch" in webhook)
require("inbox binds delivery ID to raw payload hash", "payload_hash" in webhook and "insert_event(\"github\", delivery_id, &payload_hash" in webhook)
require("same delivery ID with different body is rejected", "previously used with a different payload" in webhook)
require("incomplete inbox delivery can be retried", "if job_id.is_some()" in webhook and "rather than losing the provider retry" in webhook)
require("open and synchronize use stable per-preview SHA idempotency", 'preview-up:{}:{}' in webhook)
require("close uses stable per-preview idempotency", 'preview-down:{}' in webhook)
require("preview webhook inserts row and attaches durable job", "create_preview" in webhook and "attach_job(\"github\"" in webhook)
require("webhook preserves separate push and PR payload branches", "WebhookPayload::GitHubPush" in webhook and "WebhookPayload::PullRequest" in webhook)

# P15.4 — CLI, policy lifecycle, reaper and exact RBAC inventory.
require("preview enable validates owned verified suffix", "is_verified()" in commands and "different app" in commands)
require("preview create requires configured Git source for branch build", "get_git_source" in commands and "branch-based previews require a configured git source" in commands)
require("preview CLI create has capacity check and persisted job", "occupies_capacity()" in commands and "create_preview" in commands and "submit_job" in commands)
require("disable destroy-now enqueues every open preview", "destroy_now" in commands and "list_previews" in commands and "PREVIEW_DOWN" in commands)
require("preview list exposes structured failure report", "failure" in commands and "failure.code" in commands)
require("mutating preview CLI operations have canonical dry-run payload", all(f'PreviewCmd::{name}' in command_dispatch for name in ("Enable", "Disable", "Create", "Destroy")) and '"operation": "preview.' in command_dispatch)
require("preview create/destroy actions are in exhaustive RBAC set", "PreviewCreate" in rbac and "PreviewDestroy" in rbac and "Action::ALL" in rbac and "assert_exact_scope" in rbac)
require("preview list uses app-list action in role contract", "AppList" in rbac and "preview_rbac_is_exact" in rbac or "AppList" in rbac and "READONLY_SCOPE" in rbac)
require("CLI defines all preview commands", all(name in cli for name in ("Enable", "Disable", "Create", "List", "Destroy")))
require("OpenAPI contains preview failure and environment DTOs", "PreviewEnvironmentSummary" in openapi["components"]["schemas"] and "PreviewFailureReport" in openapi["components"]["schemas"])
require("operator documentation covers preview operations and PR signatures", "sovereign preview enable" in readme and "pull_request" in llms and "preview create" in llms)
require("plan now identifies P15 baseline as historical", "Pre-P15 baseline snapshot" in plan)

# Apply the real P15 migrations in order to a populated minimal pre-P15 DB.
db = sqlite3.connect(":memory:")
db.execute("PRAGMA foreign_keys=ON")
db.executescript("CREATE TABLE app (id BLOB PRIMARY KEY); CREATE TABLE job (id BLOB PRIMARY KEY);")
app_id = bytes.fromhex("00000000000000000000000000000001")
db.execute("INSERT INTO app(id) VALUES (?)", (app_id,))
for migration_name in (
    "0042_preview_environment.sql",
    "0058_preview_failure_report.sql",
    "0059_preview_secret_consent.sql",
    "0060_preview_capacity_and_expiry_guards.sql",
    "0061_preview_built_revision.sql",
):
    db.executescript(read(f"crates/sovereign-storage-sqlite/migrations/{migration_name}"))
require("all P15 migrations apply to an existing app/job schema", "built_commit_sha" in {row[1] for row in db.execute("PRAGMA table_info(preview_environment)")})

db.execute("INSERT INTO preview_policy(app_id, enabled, domain_suffix, max_live, ttl_hours, with_secrets, updated_at) VALUES (?,1,'previews.example.com',2,24,0,1)", (app_id,))

def insert_preview(pid: int, branch: str, host: str, status: str = "pending", expiry: int | None = 3600, with_secrets: int = 0, failure: str | None = None) -> None:
    db.execute(
        "INSERT INTO preview_environment(id,base_app_id,source,branch,hostname,status,created_at,updated_at,expires_at,failure_json,with_secrets) VALUES(?,?, 'cli',?,?,?,?,?,?,?,?)",
        (pid.to_bytes(16, "big"), app_id, branch, host, status, 1, 1, expiry, failure, with_secrets),
    )

insert_preview(2, "feature-a", "feature-a.previews.example.com")
require("preview policy and normal preview row insert", db.execute("SELECT count(*) FROM preview_environment").fetchone()[0] == 1)
try:
    insert_preview(3, "feature-a", "feature-a2.previews.example.com")
    raise AssertionError("SQLite accepted duplicate active branch")
except sqlite3.IntegrityError:
    require("SQLite enforces one active preview per branch", True)

# Failed status still occupies one of two policy slots. A separate second
# branch consumes the other slot; the third insert is rejected by the exact
# atomic INSERT..SELECT predicate used by the adapter.
db.execute("UPDATE preview_environment SET status='failed', failure_json=? WHERE id=?", (json.dumps({"step":"built","code":"unknown"}), (2).to_bytes(16, "big")))
insert_preview(4, "feature-b", "feature-b.previews.example.com")
try:
    # This is the storage adapter's admission predicate, including failed rows.
    admitted = db.execute(
        "SELECT (SELECT p.max_live FROM preview_policy p WHERE p.app_id=? AND p.enabled=1) > (SELECT count(*) FROM preview_environment e WHERE e.base_app_id=? AND e.status IN ('pending','building','live','failed'))",
        (app_id, app_id),
    ).fetchone()[0]
    require("failed preview consumes admission capacity", admitted == 0)
except sqlite3.Error as exc:
    raise AssertionError(f"capacity predicate failed: {exc}")

try:
    insert_preview(5, "no-expiry", "no-expiry.previews.example.com", expiry=None)
    raise AssertionError("SQLite accepted open preview without TTL")
except sqlite3.IntegrityError:
    require("SQLite rejects non-destroyed preview without finite TTL", True)

try:
    insert_preview(6, "bad-secrets", "bad-secrets.previews.example.com", with_secrets=2)
    raise AssertionError("SQLite accepted non-boolean secret consent")
except sqlite3.IntegrityError:
    require("SQLite restricts per-preview secret consent to boolean", True)

try:
    insert_preview(7, "bad-failure", "bad-failure.previews.example.com", failure="not-json")
    raise AssertionError("SQLite accepted invalid failure JSON")
except sqlite3.IntegrityError:
    require("SQLite rejects malformed structured failure records", True)

# Reopening a destroyed branch is permitted by the partial unique index.
db.execute("UPDATE preview_environment SET status='destroyed' WHERE id=?", ((2).to_bytes(16, "big"),))
insert_preview(8, "feature-a", "feature-a-reopened.previews.example.com")
require("destroyed branch may be reopened", db.execute("SELECT count(*) FROM preview_environment WHERE branch='feature-a'").fetchone()[0] == 2)

# The trigger enforces the expiry rule on updates as well as inserts.
try:
    db.execute("UPDATE preview_environment SET expires_at=NULL WHERE id=?", ((8).to_bytes(16, "big"),))
    raise AssertionError("SQLite allowed an open preview to lose its TTL")
except sqlite3.IntegrityError:
    require("SQLite rejects removal of TTL from an open preview", True)

print(f"P15 static/SQLite qualification: {len(CHECKS)}/{len(CHECKS)} checks passed")
for name in CHECKS:
    print(f"  PASS {name}")
print("NOTE: source/SQLite checks do not compile Rust or execute live GitHub, OCI, Docker, proxy, daemon, or scheduled-reaper flows.")
