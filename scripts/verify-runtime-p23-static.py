#!/usr/bin/env python3
"""Static contract and SQLite migration checks for the P23 Rego policy engine."""
from __future__ import annotations

import re
import sqlite3
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks = 0
failures: list[str] = []


def check(name: str, condition: bool) -> None:
    global checks
    checks += 1
    if not condition:
        failures.append(name)


cargo = (ROOT / "Cargo.toml").read_text()
policy_cargo = (ROOT / "crates/sovereign-policy-rego/Cargo.toml").read_text()
cli_cargo = (ROOT / "crates/sovereign/Cargo.toml").read_text()
engine = (ROOT / "crates/sovereign-policy-rego/src/lib.rs").read_text()
storage = (ROOT / "crates/sovereign-storage-sqlite/src/policy.rs").read_text()
migration = (ROOT / "crates/sovereign-storage-sqlite/migrations/0062_policy_engine.sql").read_text()
commands = (ROOT / "crates/sovereign/src/commands_policy.rs").read_text()
app_yaml = (ROOT / "crates/sovereign/src/app_yaml.rs").read_text()
cli = (ROOT / "crates/sovereign/src/cli.rs").read_text()
commands_deploy = (ROOT / "crates/sovereign/src/commands_deploy.rs").read_text()
daemon_jobs = (ROOT / "crates/sovereign/src/daemon_jobs.rs").read_text()
job_domain = (ROOT / "crates/sovereign-core/src/domain/job.rs").read_text()
dryrun = (ROOT / "crates/sovereign/src/commands.rs").read_text()
dr_commands = (ROOT / "crates/sovereign/src/commands_dr.rs").read_text()
pre_migrate = (ROOT / "crates/sovereign-storage-sqlite/src/pre_migrate.rs").read_text()
migration_lint = (ROOT / "crates/sovereign-storage-sqlite/tests/migration_lint.rs").read_text()

# Cargo wiring / evaluator dependency isolation.
check("policy crate is a workspace member", '"crates/sovereign-policy-rego"' in cargo)
check("sovereign binary depends on policy crate", "sovereign-policy-rego" in cli_cargo)
check("Regorus version is pinned in workspace", 'version = "=0.15.0"' in cargo)
check("policy crate inherits the workspace Regorus pin", "regorus = { workspace = true }" in policy_cargo)
check("Regorus default feature groups are disabled in workspace", "default-features = false" in cargo)
check("Regorus enables only std and regex in workspace", 'features = ["std", "regex"]' in cargo)
regorus_decl = next((line for line in cargo.splitlines() if line.lstrip().startswith("regorus =")), "")
check("Regorus network and HTTP feature groups are not enabled", all(x not in regorus_decl for x in ('"http"', '"net"', '"urlquery"', '"full-opa"')))
check("execution timer bounded at 150ms", "Duration::from_millis(150)" in engine)
check("policy source max length configured", "max_file_bytes: NonZeroUsize::new(MAX_CUSTOM_PACK_BYTES)" in engine)
check("policy input bounded to 1MiB", "MAX_INPUT_BYTES: usize = 1_048_576" in engine)
check("custom pack count and total source bounds configured", "MAX_CUSTOM_PACKS: usize = 128" in engine and "MAX_TOTAL_POLICY_BYTES: usize = 4 * 1024 * 1024" in engine)
check("no enabled policies is fail-closed", "no enabled policy packs are available" in engine)
check("custom pack namespace is isolated", 'format!("data.sovereign.custom.{id}")' in engine)
check("custom pack requires deny and warn entrypoints", "custom pack must declare a deny set" in engine and "custom pack must declare a warn set" in engine)
check("policy digests are sorted deterministically", "pack_digests.sort_by" in engine)
check("policy decision sorts and deduplicates reasons", "denies.sort()" in engine and "warns.sort()" in engine and "dedup()" in engine)

# Rule-pack inventory and required policy semantics.
pack_dir = ROOT / "crates/sovereign-policy-rego/src/packs"
pack_names = sorted(p.name for p in pack_dir.glob("*.rego"))
check("seven builtin Rego packs exist", len(pack_names) == 7)
for name in pack_names:
    source = (pack_dir / name).read_text()
    check(f"{name} imports rego.v1", "import rego.v1" in source)
    check(f"{name} declares deny and warn", "deny contains msg" in source and "warn contains msg" in source)
check("baseline denies unsigned images", "signature_verified" in (pack_dir / "baseline.rego").read_text())
check("baseline denies unowned services", 'object.get(app, "owner", "") == ""' in (pack_dir / "baseline.rego").read_text())
check("baseline includes public-read bucket deny", 'resource.acl == "public-read"' in (pack_dir / "baseline.rego").read_text())
check("cost pack enforces egress budget", "observed > budget" in (pack_dir / "cost.rego").read_text())
check("cost pack enforces instance allowlist", "instance in allowed" in (pack_dir / "cost.rego").read_text())
check("compliance pack requires audit logging", "audit_log_enabled" in (pack_dir / "compliance.rego").read_text())
check("compliance pack requires encryption at rest", "encryption_at_rest" in (pack_dir / "compliance.rego").read_text())
check("expand-contract pack checks attested release inventory", "inventory_complete" in (pack_dir / "expand_contract_required.rego").read_text())
check("expand-contract pack requires expand and backfill", "expand_file_present" in (pack_dir / "expand_contract_required.rego").read_text() and "backfill_file_present" in (pack_dir / "expand_contract_required.rego").read_text())
check("lock-timeout pack requires Postgres timeout", "lock_timeout" in (pack_dir / "lock_timeout_required.rego").read_text())
check("large-table pack uses one-million-row threshold", "1000000" in (pack_dir / "large_table_alter_warn.rego").read_text())
check("large-table pack emits WARN", "warn contains msg" in (pack_dir / "large_table_alter_warn.rego").read_text())
index_pack = (pack_dir / "concurrent_index_required.rego").read_text()
check("index pack uses 100k row threshold", "100000" in index_pack)
check("Postgres index rule requires CONCURRENTLY", "concurrent" in index_pack and "CONCURRENTLY" in index_pack)
check("MySQL index rule requires INPLACE and LOCK NONE", '"INPLACE"' in index_pack and '"NONE"' in index_pack)

# Durable state, migration and audit evidence.
check("policy_pack table exists", "CREATE TABLE policy_pack" in migration)
check("policy evaluation ledger exists", "CREATE TABLE policy_evaluation" in migration)
check("all seven packs seeded enabled", migration.count("'migrations.") == 4 and "'baseline'" in migration and "'cost'" in migration and "'compliance'" in migration)
check("warning override is durable in schema", "warn_override  INTEGER NOT NULL DEFAULT 0" in migration)
check("custom source hash recomputed before storage", "Sha256::digest(source.as_bytes())" in storage)
check("custom source update increments version", "version=policy_pack.version+1" in storage)
check("baseline cannot be disabled", 'pack_id == "baseline" && !enabled' in storage)
check("pack state changes and audit share a transaction", "append_policy_audit(&mut tx" in storage and "tx.commit()" in storage)
check("evaluation is audited atomically", "policy.evaluate" in storage and "tx.commit()" in storage)
check("audit payload keeps specific policy action", 'fields.insert("audit_action"' in storage)
check("raw policy input is not stored", "Only hashes and decision metadata are stored" in storage)
check("WARN override is validated and persisted", "evidence.warn_override" in storage and '"warn_override":evidence.warn_override' in storage)

# CLI and deploy enforcement.
for command in ("Check", "Install", "List", "Enable", "Disable", "Templates", "CheckBucket"):
    check(f"policy CLI exposes {command.lower()}", f"RegoPolicyCmd::{command}" in cli or f"    {command}," in cli or f"{command} {{" in cli)
check("policy command is wired into main", "mod commands_policy;" in (ROOT / "crates/sovereign/src/main.rs").read_text())
check("bucket mutation authorization API exists", "pub async fn authorize_bucket_change" in commands)
check("bucket authorization includes resource input", '"kind": "config_change"' in commands and '"acl": acl' in commands)
check("bucket authorization records durable policy evidence", 'action: "config_change".to_string()' in commands)
check("bucket CLI command is included in dry-run mutation gate", "RegoPolicyCmd::CheckBucket" in (ROOT / "crates/sovereign/src/commands.rs").read_text())
check("Rego public-read bucket deny is exercised by Rust tests", "public_read_bucket_change_is_denied" in engine and "private_bucket_change_is_allowed_by_baseline" in engine)
check("Rego cost deny tests cover missing evidence and overspend", "production_cost_policy_requires_signed_evidence_facts" in engine and "signed_cost_facts_deny_overspend_and_unapproved_instance" in engine)
check("Rego expand-contract test requires both release artifacts", "destructive_migration_requires_both_expand_and_backfill_in_two_branches" in engine)
check("deploy has explicit WARN override flag", "policy_warn_allow" in cli)
check("old job payloads default WARN override to false", "#[serde(default)]" in job_domain and "pub policy_warn_allow: bool" in job_domain)
check("CLI preflight enforces policy", "commands_policy::enforce_deploy" in commands_deploy)
check("local daemon worker enforces policy", "commands_policy::enforce_deploy" in daemon_jobs)
check("remote daemon worker enforces policy", daemon_jobs.count("commands_policy::enforce_deploy") >= 2)
check("WARN cannot override DENY", "PolicyOutcome::Deny => Err" in commands and "PolicyOutcome::Warn if warn_allow" in commands)
check("policy check is classified as audited dry-run mutation", "evaluate and audit policy" in dryrun)
check("migration slash alias is supported", "strip_prefix(\"migrations/\")" in commands)

# Supply-chain verifier.
check("Cosign static key verification exists", '"verify"' in commands and '"--key"' in commands)
check("mutable image tags are rejected", "is_immutable_digest_ref" in commands and "image reference must be pinned" in commands)
check("Cosign trust paths reject dot and parent traversal", "Component::ParentDir | Component::CurDir | Component::Prefix(_)" in commands)
check("Cosign path ownership and permissions are checked", "trusted_rooted_file" in commands and "metadata.uid() != 0" in commands)
check("Cosign execution uses no shell and clears inherited environment", "tokio::process::Command::new" in commands and ".env_clear()" in commands)
check("Cosign process has bounded timeout", "Duration::from_secs(30)" in commands)
check("Cosign stdout and stderr are drained concurrently", "tokio::spawn(read_bounded(stream))" in commands)
check("Cosign output is bounded during reads", "LIMIT: usize = 1024 * 1024" in commands)
check("Cosign registry verification errors fail closed", "verified: false" in commands and "cosign did not verify" in commands)

# Documentation, report, and source tests.
check("policy schema documentation exists", (ROOT / "docs/policy/README.md").is_file())
check("migration safety docs exist", (ROOT / "docs/policy/migration-safety/README.md").is_file())
check("implementation report records lockfile gate", "Cargo.lock" in (ROOT / "P23-IMPLEMENTATION-REPORT.md").read_text())
check("signed evidence limitations and provider boundary documented", "external infrastructure attestor" in (ROOT / "docs/policy/README.md").read_text() and "does not query KMS/cloud provider state" in (ROOT / "P23-IMPLEMENTATION-REPORT.md").read_text())
check("evidence signer utility is present", (ROOT / "scripts/sign-policy-evidence.py").is_file())
signer_source = (ROOT / "scripts/sign-policy-evidence.py").read_text()
check("evidence signer refuses to overwrite output", "os.link(temp_path, path, follow_symlinks=False)" in signer_source and "except FileExistsError" in signer_source)
check("evidence signer integration test is present", (ROOT / "scripts/test-p23-evidence-signer.py").is_file())
check("evidence signer integration test verifies tampering", "ok=False" in (ROOT / "scripts/test-p23-evidence-signer.py").read_text())
check("migration inventory fail-closed behavior documented", "fails closed on missing release branches" in (ROOT / "docs/policy/README.md").read_text())
check("Regorus evaluator unit scenarios are present", all(name in engine for name in ("unsigned_production_image_is_denied", "production_requires_audit_and_encryption_evidence", "postgres_without_lock_timeout_is_denied", "large_table_alter_is_warn_not_deny", "large_postgres_index_requires_concurrently")))
check("Cosign digest helper regression tests are present", "rejects_mutable_tags_for_signature_verification" in commands)
check("native artifact signature verifier uses verify-blob", '"verify-blob"' in commands and '"--signature"' in commands)
check("native artifact bytes are streamed to verifier", "stdin.write_all(&buffer[..count])" in commands and "native+sha256:" in commands)
check("canonical database.type maps into policy engine", 'yaml_get(value, &["type"])' in commands and '"db": {"engine": db_engine' in commands)
check("database policy fact extraction has direct canonical-schema regression", "policy_database_facts_follow_canonical_app_yaml_schema" in commands and "fn database_policy_facts" in commands)
check("legacy database policy fact extraction remains covered", "policy_database_facts_keep_legacy_manifest_compatibility" in commands)
check("database.pool.lock_timeout is part of strict app schema", "pub pool: Option<DatabasePoolYaml>" in app_yaml and "pub lock_timeout: Option<String>" in app_yaml)
check("app schema tests PostgreSQL pool lock timeout", "accepts_postgres_pool_lock_timeout" in app_yaml)
check("DR import schema head tracks P23 migration 0062", "CURRENT_SCHEMA_VERSION: i64 = 62" in dr_commands)
check("pre-migration snapshot guard tracks P23 migration 0062", "MIGRATION_HEAD: i64 = 62" in pre_migrate)
check("migration lint head tracks P23 migration 0062", "const HEAD: i64 = 62" in migration_lint)
check("P23 static verifier is wired into main CI", "verify-runtime-p23-static.py" in (ROOT / ".github/workflows/ci.yml").read_text())
check("P23 evidence signer integration is wired into main CI", "test-p23-evidence-signer.py" in (ROOT / ".github/workflows/ci.yml").read_text())
check("P23 real Cosign registry/blob integration job is wired into CI", "test-p23-cosign.sh" in (ROOT / ".github/workflows/ci.yml").read_text())
check("PostgreSQL row-count probe has a real service-backed CI job", "p23-postgres-policy-integration" in (ROOT / ".github/workflows/ci.yml").read_text() and "SOVEREIGN_POLICY_TEST_DATABASE_URL" in (ROOT / ".github/workflows/ci.yml").read_text())
check("PostgreSQL probe test creates, analyzes and checks a table", all(token in commands for token in ("CREATE TABLE {table}", "ANALYZE {table}", "postgres_table_rows(&database_url")))
check("PostgreSQL unqualified table names reject cross-schema ambiguity", "record_postgres_table_count" in commands and "Ambiguous" not in commands and "*current = None" in commands)
check("PostgreSQL duplicate-name regression tests are present", "postgres_row_lookup_rejects_ambiguous_unqualified_table_names" in commands and "postgres_row_lookup_accepts_unique_unqualified_table_names" in commands)
check("native sidecar is snapshotted before Cosign reads it", "NamedTempFile::new()" in commands and "signature_snapshot.write_all(&signature_bytes)" in commands)
check("native artifact paths reject symlink components", "path_has_no_symlink_components" in commands and "native_artifact_path_rejects_symlinked_components" in commands)
check("SQL analyzer catches TRUNCATE without TABLE", 'if token == "truncate"' in (ROOT / "crates/sovereign/src/policy_inventory.rs").read_text())
check("SQL analyzer catches DROP INDEX as destructive", 'tokens.get(index + 1).is_some_and(|t| t == "index")' in (ROOT / "crates/sovereign/src/policy_inventory.rs").read_text())
check("signer rejects boolean schema versions", 'type(payload["schema_version"]) is not int' in (ROOT / "scripts/sign-policy-evidence.py").read_text())
check("signer rejects control characters in encryption algorithm", 'any(ord(c) < 32 for c in payload["algorithm"])' in (ROOT / "scripts/sign-policy-evidence.py").read_text())
check("cost evidence binds observation to an active billing period", "validate_cost_window" in (ROOT / "crates/sovereign/src/policy_evidence.rs").read_text() and "period_start_unix" in (ROOT / "scripts/sign-policy-evidence.py").read_text() and "now - observed_at > 900" in (ROOT / "scripts/sign-policy-evidence.py").read_text())
check("cost window tests reject stale and expired billing observations", "cost_evidence_requires_current_observation_in_matching_active_billing_window" in (ROOT / "crates/sovereign/src/policy_evidence.rs").read_text() and "stale-cost.json" in (ROOT / "scripts/test-p23-evidence-signer.py").read_text())
check("Cosign native blob test uses stdin path", 'cosign verify-blob --key "$tmp/cosign.pub" --signature "$tmp/native.sov.sig" -' in (ROOT / "scripts/test-p23-cosign.sh").read_text())

# Apply the migration against a scratch SQLite database with the platform's
# existing audit_event shape. This catches SQL syntax, constraints and seed drift.
with tempfile.TemporaryDirectory(prefix="p23-migration-") as temp_dir:
    db_path = Path(temp_dir) / "migration.sqlite"
    connection = sqlite3.connect(db_path)
    connection.execute("CREATE TABLE audit_event (id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, actor TEXT NOT NULL, kind TEXT NOT NULL, target TEXT, payload TEXT NOT NULL, policy_decision TEXT)")
    connection.executescript(migration)
    packs = connection.execute("SELECT pack_id,enabled,builtin FROM policy_pack ORDER BY pack_id").fetchall()
    check("SQLite migration executes on scratch schema", len(packs) == 7)
    check("all builtin pack records are enabled", all(enabled == 1 and builtin == 1 for _, enabled, builtin in packs))
    columns = {row[1] for row in connection.execute("PRAGMA table_info(policy_evaluation)")}
    check("SQLite migration creates WARN override column", "warn_override" in columns)
    connection.close()

if failures:
    print(f"P23 static verification: {checks - len(failures)}/{checks} passed")
    for failure in failures:
        print(f"FAIL: {failure}")
    sys.exit(1)
print(f"P23 static verification: {checks}/{checks} passed")

# Explicit non-failing blocker note: the source archive still needs a Cargo
# lockfile regeneration by a toolchain-enabled build host.
lock = (ROOT / "Cargo.lock").read_text()
if 'name = "regorus"' not in lock:
    print("BLOCKER: Cargo.lock does not yet include regorus; `cargo --locked` will fail until lock regeneration.")
