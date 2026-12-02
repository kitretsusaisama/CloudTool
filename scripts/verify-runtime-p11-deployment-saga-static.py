#!/usr/bin/env python3
"""Static source contracts for P11.13–P11.20; not a Rust/runtime test."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CHECKS = [
    ("typed secret-free deployment spec is versioned", "crates/sovereign-core/src/domain/remote_deployment.rs", "pub struct RemoteDeploySpec"),
    ("deployment spec rejects unknown fields", "crates/sovereign-core/src/domain/remote_deployment.rs", "#[serde(deny_unknown_fields)]"),
    ("canonical spec hash is calculated", "crates/sovereign-core/src/domain/remote_deployment.rs", "pub fn sha256(&self)"),
    ("container identity is app/deployment canonical", "crates/sovereign-core/src/domain/remote_deployment.rs", "sovereign_core_container_name"),
    ("promotion remains unreachable from health verification", "crates/sovereign-core/src/domain/remote_deployment.rs", "HealthVerified => matches!(next, Compensating | NeedsOperator)"),
    ("promoted legacy state can only be parked", "crates/sovereign-core/src/domain/remote_deployment.rs", "Promoted => matches!(next, NeedsOperator)"),
    ("Rust unit test matches the blocked promotion graph", "crates/sovereign-core/src/domain/remote_deployment.rs", "fn phase_graph_allows_effect_progress_and_compensation_but_blocks_remote_promotion()"),
    ("migration persists actual fencing token", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", ".bind(new.fencing_token)"),
    ("saga create and initial event use one transaction", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "let mut tx = pool.begin().await?;"),
    ("saga transitions use generation compare-and-set", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "WHERE deployment_id=? AND generation=? AND fencing_token<=?"),
    ("compensation requires observed proof", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "compensated requires stop, remove, and absence evidence"),
    ("image-only compensation cannot claim no external effect", "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs", "compensated after image pull requires exact retained-image and workload-absence evidence"),
    ("remote deploy handler documents its pre-effect park", "crates/sovereign/src/daemon_jobs.rs", "records the complete typed deployment intent, then parks"),
    ("remote deploy handler does not enqueue a deployment agent command", "crates/sovereign/src/daemon_jobs.rs", "does NOT enqueue the old"),
    ("remote deploy parks with explicit blocker reason", "crates/sovereign/src/daemon_jobs.rs", "remote_deployment_effects_not_enabled"),
    ("compensated deployment is reported as terminal failure", "crates/sovereign/src/daemon_jobs.rs", "remote deployment saga was compensated"),
    ("remote rollback fails closed", "crates/sovereign/src/daemon_jobs.rs", "remote rollback is disabled: remote upstream proxy and effect-verified compensation"),
    ("recovery scan is bounded", "crates/sovereign/src/daemon_jobs.rs", "list_recoverable_remote_deployment_sagas(500)"),
    ("stale ambiguous effects are parked, not replayed", "crates/sovereign/src/daemon_jobs.rs", "ambiguous_effect_requires_operator"),
    ("recovery job is registered with cadence", "crates/sovereign/src/daemon_jobs.rs", "Cadence::every(job_kind::REMOTE_DEPLOY_RECOVER, 60)"),
    ("database blocks promotion states", "crates/sovereign-storage-sqlite/migrations/0050_remote_deployment_saga.sql", "OR (NEW.phase IN ('promoted','committed'))"),
    ("compensation booleans require JSON true rather than numeric one", "crates/sovereign-storage-sqlite/migrations/0050_remote_deployment_saga.sql", "json_type(NEW.compensation_evidence_json, '$.stopped')"),
    ("database rejects secret and mount fields", "crates/sovereign-storage-sqlite/migrations/0050_remote_deployment_saga.sql", "'ciphertext','mounts','mount','binds','bind','volumes','volume','credentials'"),
    ("G3 acceptance matrix is documented", "docs/runtime/P11-deployment-saga.md", "Required Linux G3 matrix — not run"),
    ("public fleet status remains partial", "README.md", "Fleet management | Partial"),
]
failed = []
for label, relative, needle in CHECKS:
    path = ROOT / relative
    if not path.is_file() or needle not in path.read_text():
        print(f"FAIL {label}")
        failed.append(label)
    else:
        print(f"PASS {label}")
if failed:
    raise SystemExit(f"{len(failed)} P11 deployment-saga source invariants failed")
print(f"PASS {len(CHECKS)} P11 deployment-saga source invariants")

# Inspect the handler implementation rather than trusting its explanatory comment.
daemon_jobs = (ROOT / "crates/sovereign/src/daemon_jobs.rs").read_text()
start = daemon_jobs.index("impl JobHandler for RemoteDeployHandler")
end = daemon_jobs.index("pub struct RemoteDeployRecoveryHandler", start)
remote_deploy_impl = daemon_jobs[start:end]
for forbidden in (".enqueue_command(", "job_kind::DEPLOY_REMOTE", "AgentCommand {"):
    if forbidden in remote_deploy_impl:
        raise SystemExit(f"FAIL remote deploy handler contains unsafe agent dispatch: {forbidden}")
print("PASS RemoteDeployHandler contains no agent command dispatch call")

receipt_guard = (ROOT / "crates/sovereign-storage-sqlite/migrations/0053_remote_deployment_receipt_phase_guard.sql").read_text()
assert "CREATE TRIGGER remote_deployment_saga_job_lease_guard" in receipt_guard
assert "j.fencing_token = NEW.fencing_token" in receipt_guard
assert "j.lease_expires_at > CAST(strftime('%s','now') AS INTEGER)" in receipt_guard
assert "CREATE TRIGGER remote_deployment_saga_receipt_phase_guard" in receipt_guard
assert "CREATE TRIGGER remote_deployment_step_receipt_canonical_step_key" in receipt_guard
assert "WHEN NEW.step_key != NEW.kind" in receipt_guard
assert "PRIMARY KEY (deployment_id, step_key)" in (ROOT / "crates/sovereign-storage-sqlite/migrations/0052_remote_deployment_identity_and_step_receipts.sql").read_text()
assert "NEW.phase = 'container_created'" in receipt_guard
assert "NEW.phase = 'health_verified'" in receipt_guard
print("PASS database requires canonical immutable receipts for deployment effect phases and receipt inserts")
