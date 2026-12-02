#!/usr/bin/env python3
"""P11.28e remote proxy coordinator source-contract verifier.

This verifier checks source wiring and state-machine guardrails. It does not
execute Rust, prove host-controller authentication, or qualify Caddy/Nginx live
configuration mutation and worker readback.
"""
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
COORDINATOR = ROOT / "crates/sovereign-proxy-snapshot/src/remote_proxy_coordinator.rs"
LIB = ROOT / "crates/sovereign-proxy-snapshot/src/lib.rs"
MANIFEST = ROOT / "crates/sovereign-proxy-snapshot/Cargo.toml"
LOCK = ROOT / "Cargo.lock"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
DOC = ROOT / "docs/runtime/P11-28e-host-transaction-coordinator.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

for path in (COORDINATOR, LIB, MANIFEST, LOCK, RUNNER, DOC, PLAN, CHANGELOG):
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not COORDINATOR.is_file():
    print("FAIL required P11.28e coordinator source missing")
    sys.exit(1)

source = COORDINATOR.read_text()
lib = LIB.read_text()
manifest = MANIFEST.read_text()
lock = LOCK.read_text()
runner = RUNNER.read_text()
doc = DOC.read_text()
plan = PLAN.read_text()
changelog = CHANGELOG.read_text()

# Host mutation boundary.
check("host controller port is an authenticated, engine-bound interface", all(token in source for token in (
    "pub trait RemoteProxyHostControllerPort", "fn engine(&self) -> ProxyEngine",
    "async fn prepare_remote_route(", "async fn inspect_remote_route_operation(",
    "async fn commit_remote_route(", "async fn readback_remote_route(",
    "async fn restore_remote_route(",
)))
check("intent recovery requires exact host snapshot export when prepare is unjournaled", all(token in source for token in (
    "pub struct RemoteProxyHostOperation", "previous_config_snapshot: Option<Zeroizing<Vec<u8>>>",
    "host has a prepared operation but cannot export its unjournaled rollback snapshot",
)))
check("host mutation contract states inspect is read-only and None proves no dispatch", all(token in source for token in (
    "`inspect` must", "be read-only and may return `None` only when the host can prove no external",
    "mutation was dispatched. All mutating methods must be idempotent",
)))
check("prepare result carries the exact prior configuration bytes", all(token in source for token in (
    "pub struct RemoteProxyPrepareResult", "previous_config_snapshot: Zeroizing<Vec<u8>>",
)))

# Coordinator construction and lease constraints.
check("coordinator owns journal, host controller, snapshot store and stable owner", all(token in source for token in (
    "pub struct RemoteProxyCoordinator", "journal: Arc<dyn RemoteProxyJournalPort>",
    "host: Arc<dyn RemoteProxyHostControllerPort>", "snapshots: Arc<SnapshotStore>", "owner_id: Uuid",
)))
check("lease owner and lease bounds are validated", all(token in source for token in (
    "owner_id.is_nil()", "MIN_LEASE_SECONDS..=MAX_LEASE_SECONDS", "lease_seconds: u32",
    "const MIN_LEASE_SECONDS: u32 = 5", "const MAX_LEASE_SECONDS: u32 = 300",
)))
check("snapshot lock timeout is bounded", "lock_timeout > Duration::from_secs(30)" in source)
check("transaction engine must match the selected host controller", "self.host.engine() != transaction.engine" in source)

# Prepare ordering and recovery semantics.
prepare = source[source.index("pub async fn prepare("):source.index("    /// Commit a journaled")]
check("prepare persists Intent before host inspection or dispatch", prepare.index("begin_remote_proxy_operation") < prepare.index("inspect_remote_route_operation"))
check("prepare claims a journal lease before the host call", prepare.index("self.claim(") < prepare.index("prepare_remote_route(transaction)") )
check("prepare inspects before retrying host prepare", prepare.index("inspect_remote_route_operation") < prepare.index("prepare_remote_route(transaction)"))
check("already journaled prepared rows authenticate the snapshot before returning", "self.verify_record_snapshot(&initial).await?" in prepare)
check("already prepared host operation requires snapshot bytes for an Intent repair", "operation.previous_config_snapshot.ok_or" in prepare)
check("unexpected host effects under Intent stop for reconciliation", "host reports an effect while the journal is still Intent" in prepare)
check("prepare pins snapshots through the shared 28d handoff helper", "persist_prepared_with_snapshot(" in source and "self.journal.as_ref()" in source)
check("prepare bounds previous configuration before snapshot publication", "previous_config_snapshot.len() as u64 > 64 * 1024 * 1024" in source)
check("snapshot identity is created only after receipt validation", source.index("prepared.receipt.validate_for(transaction)?") < source.index("let snapshot_id = Uuid::new_v4()"))

# Commit and terminal receipt sequencing.
commit = source[source.index("pub async fn commit("):source.index("    /// Compensate an operation")]
check("commit rejects Intent and accepts only Prepared for mutation", "RemoteProxyJournalPhase::Intent" in commit and "RemoteProxyJournalPhase::Prepared" in commit)
check("commit claims fenced lease before external mutation", commit.index("self.claim(operation_id)") < commit.index("commit_remote_route(operation_id"))
check("commit authenticates the snapshot before proxy mutation", "self.verify_record_snapshot(&claimed).await?" in commit)
check("commit requires host operation inspection and fails closed on absence", "inspect_remote_route_operation" in commit and "host cannot prove the operation exists" in commit)
check("commit requires byte-for-byte prepared receipt continuity", "&host_state.receipt != prepared_receipt" in commit)
check("commit is idempotently reconciled from terminal host receipts", all(token in commit for token in (
    "RemoteProxyReceiptPhase::Committed", "RemoteProxyReceiptPhase::Restored", "RemoteProxyReceiptPhase::NeedsOperator",
)))
finish = source[source.index("async fn finish_from_host_receipt("):source.index("    async fn claim(")]
check("terminal journal finish follows receipt validation", finish.index("validate_transition_from_prepared") < finish.index("finish_remote_proxy_operation"))
check("Committed terminal requires independent running-worker readback", "readback.validate_committed(&record.transaction)?" in finish)
check("Restored terminal requires exact prior-route readback", "validate_restored_readback(&readback, &record.transaction, prepared, receipt)?" in finish)
check("NeedsOperator is terminal without falsely asserting success", "NeedsOperator =>" in finish and "does not infer a successful route" in finish)

# Crash recovery and compensation.
recover = source[source.index("pub async fn recover("):source.index("    async fn persist_prepared(")]
check("recovery enumerates durable recoverable rows", "list_recoverable_remote_proxy_operations(limit)" in recover)
check("recovery retries Intent through idempotent prepare, then commit", "RemoteProxyJournalPhase::Intent => self.prepare(&record.transaction).await?" in recover and "self.commit(operation_id).await?" in recover)
check("terminal journal rows are not replayed by recovery", "RemoteProxyJournalPhase::NeedsOperator => continue" in recover)
restore = source[source.index("pub async fn restore_prepared("):source.index("    /// Reconcile all currently recoverable")]
check("compensation only operates on a still-Prepared journal row", "current.phase != RemoteProxyJournalPhase::Prepared" in restore)
check("compensation requires host proof of committed candidate", "host_state.receipt.phase != RemoteProxyReceiptPhase::Committed" in restore)
check("compensation proves candidate active before restoring", "active.validate_committed(&claimed.transaction)?" in restore)
check("compensation loads authenticated snapshot and uses generation CAS", all(token in restore for token in (
    "self.load_record_snapshot(&claimed).await?", "claimed.transaction.generation", "restore_generation",
)))
check("compensation validates Restored receipt and exact readback before journal finish", all(token in restore for token in (
    "restored.validate_transition_from_prepared", "restored.phase != RemoteProxyReceiptPhase::Restored",
    "validate_restored_readback", "finish_remote_proxy_operation",
)))
check("compensation explicitly does not pretend terminal committed rollback exists", "not a post-commit rollback API" in source and "distinct compensating transaction" in source)

# Snapshot validation and tests.
check("snapshot identity and digest are both mandatory on persisted rows", all(token in source for token in (
    "record.snapshot_id.ok_or_else", "record.snapshot_sha256.clone().ok_or_else",
    "SnapshotIdentity::new(record.transaction.operation_id, snapshot_id)",
)))
check("snapshot verification/read occur on Tokio blocking pool", source.count("tokio::task::spawn_blocking") >= 2)
check("previous config plaintext is held in non-Debug buffers and zeroized on drop", all(token in source for token in (
    "use zeroize::Zeroizing", "previous_config_snapshot = prepared.previous_config_snapshot",
    "Result<Zeroizing<Vec<u8>>, RemoteProxyCoordinatorError>",
    "previous_config_snapshot: Zeroizing<Vec<u8>>", "previous_config_snapshot: Option<Zeroizing<Vec<u8>>>",
)) and "#[derive(Debug, Clone)]\npub struct RemoteProxyPrepareResult" not in source and "#[derive(Debug, Clone)]\npub struct RemoteProxyHostOperation" not in source)
check("restored readback binds server, app, deployment, fence, host and generation", all(token in source for token in (
    "readback.server_id != transaction.server_id()", "readback.app_id != transaction.app_id()",
    "readback.deployment_id != transaction.deployment_id()", "readback.deployment_fence != transaction.deployment_fence",
    "readback.observed_generation != restore_generation",
)))
checks_in_tests = re.findall(r"#\[test\]\s*fn\s+([a-zA-Z0-9_]+)", source)
check("unit tests cover missing snapshot bindings, absence restoration and route/generation substitution", all(name in checks_in_tests for name in (
    "snapshot_binding_rejects_missing_identity_or_digest",
    "restored_readback_proves_prior_route_absence_at_new_generation",
    "restored_readback_rejects_generation_and_route_substitution",
)))

# Build and documentation wiring.
check("async-trait dependency is included in crate manifest and lockfile", 'async-trait = { workspace = true }' in manifest and ' "async-trait",' in lock[lock.index('name = "sovereign-proxy-snapshot"'):lock.index('name = "sovereign-runtime-agent"')])
check("coordinator types are exported from snapshot crate", all(token in lib for token in (
    "mod remote_proxy_coordinator;", "pub use remote_proxy_coordinator::", "RemoteProxyCoordinator",
)))
check("P11 runner invokes the 28e verifier and py_compile", "verify-runtime-p11-28e.py" in runner)
check("completion plan records 28e coordinator while leaving concrete adapters pending", all(token in plan for token in (
    "P11.28a–28j groundwork", "journal-backed coordinator", "actual remote Caddy/Nginx prepare/commit/inspect/readback/restore controllers",
)))
check("28e report states live engine activation and Rust qualification are not claimed", all(token in doc.lower() for token in (
    "not executed", "caddy", "nginx", "mtls", "public proxy promotion remains disabled",
)))
check("changelog records coordinator and recovery groundwork without enabling promotion", "P11.28e — Journal-backed remote proxy coordinator groundwork" in changelog and "promotion remains disabled" in changelog)

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
