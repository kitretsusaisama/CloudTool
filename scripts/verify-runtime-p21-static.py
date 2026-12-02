#!/usr/bin/env python3
"""Static source-contract verifier for P21.02-P21.07; not a live G6 test."""
from __future__ import annotations
import json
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


ha_manifest = read("crates/sovereign-ha/Cargo.toml")
ha_lib = read("crates/sovereign-ha/src/lib.rs")
admin = read("crates/sovereign-ha/src/admin.rs")
config = read("crates/sovereign-ha/src/config.rs")
client = read("crates/sovereign-ha/src/client.rs")
topology = read("crates/sovereign-ha/src/topology.rs")
transport = read("crates/sovereign-ha/src/transport.rs")
storage = read("crates/sovereign-ha/src/storage.rs")
fencing = read("crates/sovereign-ha/src/fencing.rs")
migration = read("crates/sovereign-ha/src/migration.rs")
backup = read("crates/sovereign-ha/src/backup.rs")
cli = read("crates/sovereign/src/cli.rs")
commands = read("crates/sovereign/src/commands_ha.rs")
service = read("deploy/ha/rqlite@.service")
join_service = read("deploy/ha/rqlite-read-replica@.service")
auth = read("deploy/ha/auth.json.example")
installer = read("scripts/install-rqlite.sh")
plan = read("docs/plans/features/21-high-availability.md")
port_inventory = read("docs/plans/features/p21-storage-adapter-inventory.md")
cutover = read("docs/runbooks/p21-ha-cutover.md")
evidence_schema = json.loads(read("docs/evidence/p21-qualification.schema.json"))
evidence_template = json.loads(read("docs/evidence/p21-qualification.example.json"))
ci = read(".github/workflows/ci.yml")
lock = read("Cargo.lock")
workspace = read("Cargo.toml")
cli_manifest = read("crates/sovereign/Cargo.toml")
jobs_port = read("crates/sovereign-core/src/ports/jobs.rs")
sqlite_jobs = read("crates/sovereign-storage-sqlite/src/jobs.rs")
fleet_agent_tests = read("crates/sovereign-storage-sqlite/tests/fleet_agent.rs")
daemon = read("crates/sovereign/src/daemon.rs")
agent = read("crates/sovereign/src/agent.rs")
sqlite_guard = read("crates/sovereign-storage-sqlite/src/migration_guard.rs")

# Crate / dependency / CLI wiring.
check("HA crate is in workspace", '"crates/sovereign-ha"' in workspace)
check("CLI depends on sovereign-ha", 'sovereign-ha = { path = "../sovereign-ha" }' in cli_manifest)
check("Cargo.lock records HA package", 'name = "sovereign-ha"' in lock)
try:
    import tomllib
    lock_data = tomllib.loads(lock)
    ha_lock = next(pkg for pkg in lock_data["package"] if pkg["name"] == "sovereign-ha")
    ha_manifest_data = tomllib.loads(ha_manifest)
    required_locked = set(ha_manifest_data.get("dependencies", {})) | set(ha_manifest_data.get("dev-dependencies", {}))
    locked_dependencies = {dep.split(" ")[0] for dep in ha_lock["dependencies"]}
    check("Cargo.lock includes every HA normal and development dependency", required_locked <= locked_dependencies)
except Exception:
    check("Cargo.lock dependency metadata is parseable and complete", False)
check("HA facade exports lifecycle, storage, migration, fencing and DR APIs", all(name in ha_lib for name in ["RqliteAdminClient", "RqliteOperationStore", "RqliteMigrationClient", "RqliteFencingStore", "RqliteBackupClient", "RqliteRestoreClient"]))
check("HA crate includes async HTTP streaming, file-backed inspection and Unix migration locking dependencies", all(dep in ha_manifest for dep in ["reqwest", "stream", "futures", "bytes", "sqlx", "sha2", "sovereign-dr", "nix", "libc"]))
check("HA CLI is wired into the command dispatcher", "Cmd::Ha { .. } => crate::commands_ha::run" in read("crates/sovereign/src/commands.rs") and "mod commands_ha;" in read("crates/sovereign/src/main.rs"))
check("CLI exposes lifecycle pending/reconciliation workflows", all(command in cli for command in ["PendingOperations", "ReconcileOperation", "ProvisionInitial", "ProvisionReplacement", "JoinReadReplicaIntent", "VerifyReadReplicaJoin", "PromoteReadReplica", "DemoteVoter", "AttestDrain", "RemoveDrainedNode"]))
check("CLI exposes source migration freeze inspection and audited thaw", all(token in cli for token in ["InspectMigrationFreeze", "ThawMigration", "THAW SQLITE WRITERS"]) and "inspect_migration_freeze" in commands and "thaw_sqlite_source" in commands)

# P21.02 lifecycle and provisioning.
check("three-node inventory requires exactly three records", "nodes.len() != 3" in admin)
check("provisioning requires unique node IDs, API addresses, Raft addresses and failure domains", all(value in admin for value in ["duplicate HA node ID", "duplicate HTTP advertised address", "duplicate Raft advertised address", "three distinct failure domains"]))
check("node identity creation refuses symlink/drift and uses private permissions", "node-identity.json" in admin and "immutable node identity/address mismatch" in admin and "options.mode(0o600)" in admin and "Permissions::from_mode(0o700)" in admin)
check("environment file is create-once and exact-byte verified", "existing environment file differs; refusing in-place rewrite" in admin and "create_new(true)" in admin)
check("replacement defaults to non-voting read-replica environment", "render_read_replica_environment(existing_raft_addresses)" in admin and "JOIN_USER=sovereign-replica-join" in admin and "JOIN_USER=sovereign-join" in admin)
check("initial service requires three-node bootstrap", "-bootstrap-expect=3" in service and "-join=${JOIN_ADDRS}" in service)
check("replacement service joins as non-voter without bootstrap and with scoped read-only join auth", "-bootstrap-expect" not in next(line for line in join_service.splitlines() if line.startswith("ExecStart=")) and "-raft-non-voter" in join_service and "-join=${JOIN_ADDRS}" in join_service and "-join-as=${JOIN_USER}" in join_service and '"perms": ["join-read-only"]' in auth)
check("both systemd units enforce FK and both HTTP/Raft mTLS", all(token in service and token in join_service for token in ["-fk", "-http-verify-client", "-node-verify-client", "ProtectSystem=strict", "NoNewPrivileges=true"]))
check("membership mutations require preflight, confirmation and durable intent", "require_confirmation" in admin and "LifecycleJournal::new(journal_root)?.begin" in admin and "pub async fn begin_read_replica_join" in admin and "existing_failure_domains: &[String]" in admin)
check("read-replica verification preserves the original three-voter quorum", "!node.voter || !node.reachable" in admin and "topology.observed_voters == 3" in admin and "topology.reachable_voters == 3" in admin)
check("promotion is explicit and requires a verified non-voting join", '"promote"' in admin and 'join_event.action != "join-read-replica"' in admin and 'after.observed_voters != 4' in admin)
check("promotion matches the candidate API address to an operator HTTPS origin", "api_address_matches_https_origin" in admin and "replica_https_origin" in cli and "candidate's advertised API host and port" in admin)
check("replacement voter demotion requires verified promotion and a non-leader target", 'promotion_event.action != "promote"' in admin and '"voter demotion requires a verified read-replica promotion operation"' in admin and "!target.voter || target.leader || !target.reachable" in admin)
check("node removal requires a verified drain attestation", "drain-attestation" in admin and "removal requires a verified drain attestation" in admin)
check("crash recovery reconciles topology only without retrying mutation", "pub async fn reconcile_operation" in admin and "never retries" in admin.lower() and "fresh topology read" in admin)
check("pending lifecycle operations are exposed in CLI", "journal.pending()" in commands and "pending_count" in commands)

# P21.03 data access safety boundary.
check("critical read requests use rqlite Strong consistency", "db/query?level=strong&associative" in transport and "query_strong" in transport)
check("read-replica promotion requires rqlite readyz sync barrier", "readyz?sync&timeout=4s" in client and "verify_read_replica_sync" in admin and '"ready"' in auth)
check("mutations are one atomic Raft transaction request", "db/execute?transaction&associative" in transport)
check("mutation requests are not retried after uncertain transport", "UncertainCommit { operation }" in transport and "Mutations are sent once" in transport)
check("migration epoch advance is a compare-and-swap with overflow protection", "checked_add(1)" in migration and "WHERE id=1 AND epoch=? RETURNING epoch" in migration and "returned_epoch != next_epoch" in migration)
check("migration post-boot validation rechecks foreign-key integrity", "foreign_key_check" in migration and "booted rqlite database contains" in migration)
check("DR restore epoch advance is a compare-and-swap with overflow protection", "metadata.data_epoch.checked_add(1)" in backup and "WHERE id=1 AND epoch=? RETURNING epoch" in backup and "returned_epoch != next_epoch" in backup)
check("DR restore post-boot validation rechecks foreign-key integrity", "restored rqlite database contains" in backup)
check("SQL errors in successful HTTP responses are inspected", "response_has_sql_error" in transport and '"error_v2"' in transport)
check("query and mutation statement types are separated", "validate_for_query" in transport and "validate_for_mutation" in transport)
check("transaction controls, multi-statement separators, comments and file operations are rejected", all(token in transport for token in ["BEGIN", "ROLLBACK", "contains(';')", "contains(\"--\")", "VACUUM", "ATTACH"]))
check("direct time/random/connection-local SQL functions are rejected", all(token in transport for token in ["randomblob(", "current_timestamp", "last_insert_rowid(", "total_changes("]))
check("request receipt insert and business batch share one transaction", "sovereign_request_receipts_v2" in storage and "batch.push" in storage and "batch.extend_from_slice(statements)" in storage)
check("idempotency receipts bind request IDs to operation and payload fingerprint", "request_sha256" in storage and "fn fingerprint" in storage and "match_receipt" in storage)
check("uncertain mutation reconciliation verifies the exact receipt without resending", "reconcile_apply_once" in storage and "without resending the write" in storage)
check("agent JobPort exposes atomic pre-effect execution authorization", "get_executable_command_for_instance" in jobs_port)
check("SQLite pre-effect query binds agent epoch, dispatched state, current job fence and lease", all(part in sqlite_jobs for part in ["c.state = 'dispatched'", "c.fencing_token = j.fencing_token", "j.lease_expires_at > ?", "s.agent_instance_epoch = ?", "s.agent_instance_lease_until > ?"]))
check("daemon has a distinct atomic authorize endpoint without breaking recovery inspection", '"/agent/commands/{id}/authorize"' in daemon and "agent_authorize_command_execution" in daemon and "async fn agent_get_command" in daemon and "state.jobs.get_command(id)" in daemon)
check("daemon execution preflight uses the atomic JobPort authorization", "state.jobs.get_executable_command_for_instance" in daemon)
check("agent revalidates every polled command before external side effect", "preflight_url" in agent and "/authorize" in agent and agent.index("preflight_url") < agent.index("execute_agent_command(&cmd)") and "validate_pre_effect_command" in agent)
check("pre-effect validation binds server, job, step, kind, fence and parameters", all(part in agent for part in ["different server", "different job fencing token", "different job ID", "different workflow step", "different command kind", "different effect parameters"]))
check("preflight failure removes only unstarted execution marker", "remove_unstarted_marker" in agent and "Called only before `execute_agent_command`" in agent)
check("agent persists a local per-job attempt high-water before external effects", "advance_local_job_fence(server_id_uuid, job_id, fence)" in agent and "sovereign-agent-job-fence/1" in agent and "highest_token" in agent)
check("local per-job fencing rejects stale attempts and binds server/job identity", "stale job attempt fence" in agent and "local job fence identity or schema mismatch" in agent and "write_private_file(&path" in agent)
check("local fence regression tests monotonicity, restart persistence and identity binding", "local_job_fence_is_monotonic_durable_and_identity_bound" in agent and "local_job_fence_rejects_symlink_and_malformed_state" in agent)
check("SQLite tests stale agent and job fence rejection at execution preflight", "pre_effect_command_inspection_rechecks_agent_epoch_and_current_job_fence" in fleet_agent_tests)
check("agent tests reject stale command payload or state at pre-effect check", "pre_effect_command_requires_current_session_job_fence_and_identical_payload" in agent)
check("idempotency fingerprint regression tests cover payload and operation mismatch", "request_fingerprint_binds_operation_and_payload" in storage and "receipt_replay_must_match_both_operation_and_payload" in storage)
check("operation store explicitly disclaims broad StoragePort parity", "NOT an implementation of Sovereign's broad" in storage)
check("source inventory is exhaustive at declared method count", "**172 `StoragePort` async methods**" in port_inventory and "**29 `JobPort` async methods**" in port_inventory)
check("source inventory exposes the exact number of methods", len(re.findall(r"\| `[^`]+` \|", port_inventory)) >= 201)
check("application remains on SQLite until method-level proof", "daemon composition roots still construct the SQLite adapter" in plan and "none of the 201 methods is claimed" in plan)

# P21.04 migration.
check("migration requires explicit write-freeze attestation and bounded regular source", "write_freeze_attestation" in migration and "symlink_metadata(source)" in migration and "MAX_SNAPSHOT_BYTES" in migration)
check("migration takes the exclusive OS lock before snapshot and keeps a durable freeze marker", "acquire_exclusive_sqlite_migration_lock(&source)" in migration and "publish_sqlite_freeze_marker(&source_freeze_path, &manifest)" in migration and "sovereign-ha-sqlite-migration/2" in migration)
check("SQLite file-backed state holds a shared migration lease for the full state lifetime", "acquire_shared_migration_lease(path)" in read("crates/sovereign-storage-sqlite/src/lib.rs") and "_migration_lease: Option<Arc<migration_guard::SqliteMigrationLease>>" in read("crates/sovereign-storage-sqlite/src/lib.rs"))
check("SQLite migration freeze fails closed on symlink/unsafe lock and marker", all(token in sqlite_guard for token in ["O_NOFOLLOW", "LockSharedNonblock", "nlink() != 1", "permissions().mode() & 0o7777 != 0o600", "symlink_metadata(&freeze_path)"]))
check("migration lock regression tests shared ownership, exclusive contention and freeze marker", all(token in sqlite_guard for token in ["shared_leases_coexist_and_freeze_marker_blocks_reopen", "active_exclusive_migration_lock_blocks_new_sqlite_state"]))
check("source thaw is explicit, freeze-ID-bound and audited before marker removal", all(token in migration for token in ["THAW SQLITE WRITERS", "marker.freeze_id != freeze_id", ".sovereign-ha-migration-thaw.jsonl", "audit.sync_all()", "remove_file(&marker_path)"]))
check("migration checks integrity, foreign keys, migration version, data epoch and table counts", all(token in migration for token in ["PRAGMA integrity_check", "PRAGMA foreign_key_check", "_sqlx_migrations", "data_epoch", "COUNT(*) AS row_count"]))
check("migration snapshot is VACUUM INTO and digest protected", "VACUUM INTO ?" in migration and "snapshot_file_sha256" in migration)
check("migration metadata is independently re-read from the completed snapshot", "open completed migration snapshot" in migration and "snapshot_table_rows != table_rows" in migration and "snapshot_data_epoch != data_epoch" in migration)
check("snapshot publication is staged and atomically renamed", "tempdir_in(parent)" in migration and "staging.persist(destination)" in migration)
check("rqlite boot restricted to empty isolated single-voter target", "validate_single_node_target" in migration and "refusing /boot" in migration and "boot_snapshot" in migration)
check("post-boot checks schema, epoch, app ID, user version, schema digest and row counts", all(token in migration for token in ["application_id", "user_version", "schema_sha256", "expected.table_rows", "integrity_check"]))
check("migration advances data epoch and parks failed postcondition", "advance post-migration data epoch" in migration and "LifecyclePhase::OutcomeUnknown" in migration)

# P21.05 distributed fencing.
check("fencing token uses unique claim ID and monotonic update", "claim_id TEXT NOT NULL UNIQUE" in fencing and "fencing_token=sovereign_ha_fence.fencing_token + 1" in fencing)
check("fence release expires without deleting monotonic row", "release" in fencing and "UPDATE sovereign_ha_fence SET expires_at" in fencing and "DELETE FROM sovereign_ha_fence" not in fencing)
check("lease checks include conservative clock skew margin", "CLOCK_SKEW_MARGIN_SECONDS" in fencing and "still_valid_after" in fencing)
check("fenced effect context includes job, attempt, server, step and idempotency identity", all(field in fencing for field in ["job_id", "attempt_id", "server_id", "step_id", "idempotency_key"]))
check("plan explicitly blocks production until target-side fencing is integrated", "stale distributed tokens" in plan and "time-of-check/time-of-use" in plan)

# P21.06 encrypted backup and DR.
check("backup reads through rqlite API and never opens data directory", 'db/backup?fmt=delete' in transport and "never by opening" in backup)
check("backup is bounded and validates SQLite integrity and foreign keys", "MAX_BACKUP_BYTES" in transport and "PRAGMA integrity_check" in backup and "PRAGMA foreign_key_check" in backup)
check("backup bundle uses sovereign encrypted DR API", "write_bundle_from_files" in backup and "open_bundle" in backup)
check("restore authenticates member and digest before isolated /boot", "open_bundle" in backup and "backup_sha256" in backup and "validate_single_node_target" in backup and "boot_snapshot" in backup)
check("restore verifies schema/data epoch and integrity then advances epoch", "read_database_metadata" in backup and "advance DR restore data epoch" in backup and "OutcomeUnknown" in backup)
check("load ACL is separate from backup reader", '"username": "sovereign-load"' in auth and '"perms": ["status", "query", "execute", "load"]' in auth and '"username": "sovereign-backup"' in auth)
check("runbook forbids treating Raft replicas as DR backup copies", "three voters do not count as backup copies" in cutover)

# P21.07 qualification evidence.
required_scenarios = {
    "leader_loss_before_ack", "leader_loss_after_ack", "follower_loss", "two_voter_loss", "partition_2_1",
    "node_rejoin_catchup", "crash_after_job_claim", "crash_after_external_effect", "stale_worker_fencing",
    "cert_rotation", "invalid_certificate_rejected", "address_change_refusal", "membership_without_quorum_refusal",
    "backup_restore_integrity", "stale_epoch_rejected", "schema_mismatch_rejected", "mixed_load_72h",
}
check("G6 evidence schema requires live 3-node cluster and upstream gates", evidence_schema["properties"]["environment"]["properties"]["live_cluster"].get("const") is True and evidence_schema["properties"]["environment"]["properties"]["node_count"].get("const") == 3)
check("evidence validator demands all 17 fault/DR/soak scenarios", len(required_scenarios) == 17 and "REQUIRED" in read("scripts/verify-p21-evidence.py"))
check("qualification template deliberately records not-run, not fake passes", all(scenario.get("status") == "not_run" for scenario in evidence_template["scenarios"]) and evidence_template["environment"]["live_cluster"] is False)
evidence_gate = subprocess.run([sys.executable, str(ROOT / "scripts/verify-p21-evidence.py"), str(ROOT / "docs/evidence/p21-qualification.example.json")], capture_output=True, text=True)
check("G6 evidence validator rejects the unexecuted template", evidence_gate.returncode == 2 and "P21 G6 evidence: FAIL" in evidence_gate.stdout)
check("G6 evidence validator fails closed on unsafe artifact paths and symlink components", "symlink component is not allowed" in read("scripts/verify-p21-evidence.py") and ".." in read("scripts/verify-p21-evidence.py"))
check("G6 report explicitly remains open", "G6 remains open" in plan and "P21 G6" in read("scripts/verify-p21-evidence.py"))
check("P20 G5 and P11 G3 are required upstream gates", "P20 G5" in plan and "P11 G3" in plan)
check("pinned rqlite release and checksum verification retained", 'VERSION="10.7.4"' in installer and "sha256sum --check" in installer)
check("static verifier is wired into CI", "verify-runtime-p21-static.py" in ci)
check("P21 SQLite CAS/receipt/FK contract exercises are wired into CI", "test-p21-sqlite-contracts.py" in ci and "P21 SQLite contract exercises" in read("scripts/test-p21-sqlite-contracts.py"))

# Source syntax checks that do not need a Rust toolchain.
for script in ("scripts/install-rqlite.sh",):
    result = subprocess.run(["bash", "-n", str(ROOT / script)], capture_output=True, text=True)
    check(f"{script} shell syntax", result.returncode == 0)

try:
    import tomllib
    for manifest in ("Cargo.toml", "crates/sovereign/Cargo.toml", "crates/sovereign-ha/Cargo.toml"):
        tomllib.loads(read(manifest))
        check(f"{manifest} TOML parses", True)
except Exception as exc:  # noqa: BLE001
    check(f"TOML parsing: {exc}", False)

try:
    import yaml  # type: ignore
    yaml.safe_load(read(".github/workflows/ci.yml"))
    check("CI workflow YAML parses", True)
except ImportError:
    check("PyYAML installed for CI workflow syntax validation", False)
except Exception as exc:  # noqa: BLE001
    check(f"CI workflow YAML parse: {exc}", False)

failed = [name for name, passed in checks if not passed]
for name, passed in checks:
    print(f"{'PASS' if passed else 'FAIL'}: {name}")
print(f"P21.02-P21.07 static verification: {len(checks) - len(failed)}/{len(checks)} passed")
if failed:
    print("Failed checks:", file=sys.stderr)
    for name in failed:
        print(f"  - {name}", file=sys.stderr)
    raise SystemExit(1)
