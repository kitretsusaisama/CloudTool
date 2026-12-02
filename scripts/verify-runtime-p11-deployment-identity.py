#!/usr/bin/env python3
"""Exercise P11.25f receipt-gated saga phase transitions and identity constraints.

This is a SQLite migration/trigger exercise plus source contracts. It is not
Rust compilation, live-agent execution, or production deployment qualification.
"""
from __future__ import annotations

import hashlib
import json
import sqlite3
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MIGRATIONS = ROOT / "crates/sovereign-storage-sqlite/migrations"
conn = sqlite3.connect(":memory:")
conn.execute("PRAGMA foreign_keys=ON")
conn.executescript("""
CREATE TABLE app(id BLOB PRIMARY KEY);
CREATE TABLE server(id BLOB PRIMARY KEY);
CREATE TABLE deployment(id BLOB PRIMARY KEY, app_id BLOB NOT NULL REFERENCES app(id), job_id BLOB);
CREATE TABLE job(
    id BLOB PRIMARY KEY,
    fencing_token INTEGER NOT NULL,
    state TEXT NOT NULL,
    lease_expires_at INTEGER,
    updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE agent_command(
    id BLOB PRIMARY KEY,
    server_id BLOB NOT NULL REFERENCES server(id),
    job_id BLOB NOT NULL REFERENCES job(id),
    fencing_token INTEGER NOT NULL,
    step_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    params_json TEXT NOT NULL,
    state TEXT NOT NULL,
    result_json TEXT
);
""")
conn.executescript((MIGRATIONS / "0050_remote_deployment_saga.sql").read_text())


def uid():
    value = uuid.uuid4()
    return value, value.bytes


def canonical(blob: bytes) -> str:
    return str(uuid.UUID(bytes=blob))


def digest(raw: str) -> str:
    return hashlib.sha256(raw.encode()).hexdigest()

now = int(time.time())
# Legacy schema-v1 rows must retain the runtime identity represented by their
# original fencing token, rather than receiving the new-column default of 1.
legacy_app, legacy_app_b = uid()
legacy_server, legacy_server_b = uid()
legacy_deploy, legacy_deploy_b = uid()
legacy_job, legacy_job_b = uid()
conn.execute("INSERT INTO app(id) VALUES(?)", (legacy_app_b,))
conn.execute("INSERT INTO server(id) VALUES(?)", (legacy_server_b,))
conn.execute("INSERT INTO job(id,fencing_token,state,lease_expires_at) VALUES(?,17,'running',?)", (legacy_job_b, now + 300))
conn.execute("INSERT INTO deployment(id,app_id,job_id) VALUES(?,?,?)", (legacy_deploy_b, legacy_app_b, legacy_job_b))
legacy_spec = {
    "schema_version": 1, "app_id": canonical(legacy_app_b),
    "deployment_id": canonical(legacy_deploy_b), "server_id": canonical(legacy_server_b),
    "fencing_token": 17, "image_ref": "registry.example/legacy:v1", "container_port": 8080,
    "health_path": "/health", "health_timeout_seconds": 30, "strategy": "bluegreen",
}
legacy_spec_json = json.dumps(legacy_spec, separators=(",", ":"))
legacy_spec_hash = digest(legacy_spec_json)
legacy_name = f"sovereign-{canonical(legacy_app_b)}-{canonical(legacy_deploy_b)}"
conn.execute(
    "INSERT INTO remote_deployment_saga(deployment_id,app_id,server_id,generation,fencing_token,phase,"
    "spec_sha256,spec_json,requested_image_ref,container_name,created_at,updated_at) "
    "VALUES(?,?,?,1,17,'intent_recorded',?,?,?,?,?,?)",
    (legacy_deploy_b, legacy_app_b, legacy_server_b, legacy_spec_hash, legacy_spec_json,
     "registry.example/legacy:v1", legacy_name, now, now),
)
conn.execute(
    "INSERT INTO remote_deployment_saga_event(deployment_id,generation,fencing_token,from_phase,to_phase,evidence_sha256,occurred_at) "
    "VALUES(?,1,17,NULL,'intent_recorded',?,?)", (legacy_deploy_b, legacy_spec_hash, now),
)
conn.executescript((MIGRATIONS / "0052_remote_deployment_identity_and_step_receipts.sql").read_text())
conn.executescript((MIGRATIONS / "0053_remote_deployment_receipt_phase_guard.sql").read_text())
assert conn.execute("SELECT deployment_fence FROM remote_deployment_saga WHERE deployment_id=?", (legacy_deploy_b,)).fetchone() == (17,)
print("PASS migration 0052 preserves schema-v1 deployment identity fences")

try:
    conn.execute("UPDATE remote_deployment_saga SET deployment_fence=18 WHERE deployment_id=?", (legacy_deploy_b,))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL deployment identity fence must be immutable")
print("PASS deployment identity fence is immutable")

# New schema-v2 deployment: deployment_fence is stable at 3 while job fencing
# advances from 21 to 22 during a reclaimed attempt.
app, app_b = uid()
server, server_b = uid()
deploy, deploy_b = uid()
job, job_b = uid()
conn.execute("INSERT INTO app(id) VALUES(?)", (app_b,))
conn.execute("INSERT INTO server(id) VALUES(?)", (server_b,))
conn.execute("INSERT INTO job(id,fencing_token,state,lease_expires_at) VALUES(?,21,'running',?)", (job_b, now + 300))
conn.execute("INSERT INTO deployment(id,app_id,job_id) VALUES(?,?,?)", (deploy_b, app_b, job_b))
spec = {
    "schema_version": 2, "app_id": canonical(app_b), "deployment_id": canonical(deploy_b),
    "server_id": canonical(server_b), "deployment_fence": 3,
    "image_ref": "registry.example/app:v1", "container_port": 8080,
    "health_path": "/health", "health_timeout_seconds": 30, "strategy": "bluegreen",
}
spec_json = json.dumps(spec, separators=(",", ":"))
spec_hash = digest(spec_json)
name = f"sovereign-{canonical(app_b)}-{canonical(deploy_b)}"
conn.execute(
    "INSERT INTO remote_deployment_saga(deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,"
    "spec_sha256,spec_json,requested_image_ref,container_name,created_at,updated_at) "
    "VALUES(?,?,?,1,21,3,'intent_recorded',?,?,?,?,?,?)",
    (deploy_b, app_b, server_b, spec_hash, spec_json, "registry.example/app:v1", name, now, now),
)
conn.execute(
    "INSERT INTO remote_deployment_saga_event(deployment_id,generation,fencing_token,from_phase,to_phase,evidence_sha256,occurred_at) "
    "VALUES(?,1,21,NULL,'intent_recorded',?,?)", (deploy_b, spec_hash, now),
)
assert conn.execute("SELECT fencing_token,deployment_fence FROM remote_deployment_saga WHERE deployment_id=?", (deploy_b,)).fetchone() == (21, 3)
print("PASS deployment identity fence is independent of the mutable job-attempt fence")

kind = "deploy.image_pull"
step = kind
params_json = json.dumps({"context": {"spec_sha256": spec_hash}}, separators=(",", ":"))
result = {
    "receipt_schema_version": 1, "step": kind, "app_id": canonical(app_b),
    "deployment_id": canonical(deploy_b), "server_id": canonical(server_b),
    "deployment_fence": 3, "spec_sha256": spec_hash,
    "requested_image_ref": "registry.example/app:v1",
    "pinned_image_ref": "registry.example/app@sha256:" + "a" * 64,
}
result_json = json.dumps(result, separators=(",", ":"))
command_id = uuid.uuid4().bytes
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json) "
    "VALUES(?,?,?,?,?,?,?,'acked',?)",
    (command_id, server_b, job_b, 21, step, kind, params_json, result_json),
)
receipt_values = (
    deploy_b, app_b, step, server_b, 3, spec_hash, kind, digest(params_json),
    command_id, job_b, 21, result_json, digest(result_json), now,
)
insert_receipt = (
    "INSERT INTO remote_deployment_step_receipt(deployment_id,app_id,step_key,server_id,deployment_fence,"
    "spec_sha256,kind,params_sha256,command_id,job_id,job_fencing_token,result_json,result_sha256,recorded_at) "
    "VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(deployment_id,step_key) DO NOTHING"
)
conn.execute(insert_receipt, receipt_values)
row = conn.execute(
    "SELECT app_id,server_id,deployment_fence,spec_sha256,kind,params_sha256,command_id,job_fencing_token "
    "FROM remote_deployment_step_receipt WHERE deployment_id=? AND step_key=?", (deploy_b, step),
).fetchone()
assert row == (app_b, server_b, 3, spec_hash, kind, digest(params_json), command_id, 21)
print("PASS receipt requires the exact live-lease acknowledged command and immutable deployment identity")

# The database must also enforce the canonical semantic key independently of
# application validation. Use the legacy deployment, which has no receipt yet,
# and a fully acknowledged command whose custom key matches the attempted row.
legacy_kind = "deploy.image_pull"
legacy_custom_key = "custom-image-step"
legacy_result = {
    "receipt_schema_version": 1, "step": legacy_kind,
    "app_id": canonical(legacy_app_b), "deployment_id": canonical(legacy_deploy_b),
    "server_id": canonical(legacy_server_b), "deployment_fence": 17,
    "spec_sha256": legacy_spec_hash, "requested_image_ref": "registry.example/legacy:v1",
    "pinned_image_ref": "registry.example/legacy@sha256:" + "c" * 64,
}
legacy_result_json = json.dumps(legacy_result, separators=(",", ":"))
legacy_params_json = json.dumps({"context": {"spec_sha256": legacy_spec_hash}}, separators=(",", ":"))
legacy_command_id = uuid.uuid4().bytes
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json) "
    "VALUES(?,?,?,?,?,?,?,'acked',?)",
    (legacy_command_id, legacy_server_b, legacy_job_b, 17, legacy_custom_key, legacy_kind, legacy_params_json, legacy_result_json),
)
try:
    conn.execute(insert_receipt, (
        legacy_deploy_b, legacy_app_b, legacy_custom_key, legacy_server_b, 17, legacy_spec_hash, legacy_kind,
        digest(legacy_params_json), legacy_command_id, legacy_job_b, 17, legacy_result_json,
        digest(legacy_result_json), now + 1,
    ))
except sqlite3.IntegrityError as exc:
    assert "canonical operation kind" in str(exc), str(exc)
else:
    raise SystemExit("FAIL database accepted a noncanonical logical step key")
print("PASS database rejects noncanonical step keys even when command and receipt keys match")

# The database phase guard accepts only the matching canonical receipt. A
# caller cannot advance the saga by inventing a digest or runtime identity.
pinned = result["pinned_image_ref"]
conn.execute(
    "UPDATE remote_deployment_saga SET generation=2,fencing_token=21,phase='image_resolved',"
    "pinned_image_ref=?,updated_at=? WHERE deployment_id=? AND generation=1",
    (pinned, now + 1, deploy_b),
)
try:
    conn.execute(
        "UPDATE remote_deployment_saga SET generation=3,fencing_token=21,phase='image_pulled',"
        "pinned_image_ref=?,updated_at=? WHERE deployment_id=? AND generation=2",
        ("registry.example/app@sha256:" + "b" * 64, now + 2, deploy_b),
    )
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL saga phase guard accepted a digest different from the acknowledged image-pull receipt")
conn.execute(
    "UPDATE remote_deployment_saga SET generation=3,fencing_token=21,phase='image_pulled',"
    "pinned_image_ref=?,updated_at=? WHERE deployment_id=? AND generation=2",
    (pinned, now + 3, deploy_b),
)
try:
    conn.execute(
        "UPDATE remote_deployment_saga SET generation=4,fencing_token=21,phase='container_created',"
        "container_id='unverified-container',host_port=32000,updated_at=? WHERE deployment_id=? AND generation=3",
        (now + 4, deploy_b),
    )
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL saga phase guard accepted container creation without a matching worker receipt")
print("PASS database phase guard requires matching immutable receipts and rejects mismatched/unreceipted effects")

# A reclaimed attempt uses a new command ID and job fence but reuses the same
# semantic receipt key. It must not replace the first accepted receipt.
conn.execute("UPDATE job SET fencing_token=22,lease_expires_at=? WHERE id=?", (now + 3000, job_b))

# Construct further real acknowledged receipts for the same immutable saga.
# The database guard accepts exact create/start/health effects and binds every
# phase to the result's precise runtime identity and published endpoint.
def insert_effect_receipt(step_kind: str, effect_result: dict) -> None:
    effect_params = json.dumps({"context": {"spec_sha256": spec_hash}, "pinned_image_ref": pinned}, separators=(",", ":"))
    effect_result_json = json.dumps(effect_result, separators=(",", ":"))
    effect_command_id = uuid.uuid4().bytes
    conn.execute(
        "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json) "
        "VALUES(?,?,?,?,?,?,?,'acked',?)",
        (effect_command_id, server_b, job_b, 22, step_kind, step_kind, effect_params, effect_result_json),
    )
    conn.execute(insert_receipt, (
        deploy_b, app_b, step_kind, server_b, 3, spec_hash, step_kind, digest(effect_params),
        effect_command_id, job_b, 22, effect_result_json, digest(effect_result_json), now + 10,
    ))

container_name = name
container_id = "container-identity-verified"
host_port = 32000
insert_effect_receipt("deploy.container_create", {
    "receipt_schema_version": 1, "step": "deploy.container_create", "app_id": canonical(app_b),
    "deployment_id": canonical(deploy_b), "server_id": canonical(server_b), "deployment_fence": 3,
    "spec_sha256": spec_hash, "container_id": container_id, "container_name": container_name,
    "host_port": host_port, "state": "created", "created": True, "adopted_existing": False,
    "image_ref": pinned,
})
insert_effect_receipt("deploy.container_start", {
    "receipt_schema_version": 1, "step": "deploy.container_start", "app_id": canonical(app_b),
    "deployment_id": canonical(deploy_b), "server_id": canonical(server_b), "deployment_fence": 3,
    "spec_sha256": spec_hash, "container_id": container_id, "container_name": container_name,
    "host_port": host_port, "started": True, "already_running": False, "restart_count": 0,
})
insert_effect_receipt("deploy.health_verify", {
    "receipt_schema_version": 1, "step": "deploy.health_verify", "app_id": canonical(app_b),
    "deployment_id": canonical(deploy_b), "server_id": canonical(server_b), "deployment_fence": 3,
    "spec_sha256": spec_hash, "container_id": container_id, "container_name": container_name,
    "host_port": host_port, "healthy": True, "health_path": "/health", "latency_ms": 12,
    "restart_count": 0, "image_ref": pinned,
})
conn.execute(
    "UPDATE remote_deployment_saga SET generation=4,fencing_token=22,phase='container_created',"
    "container_id=?,host_port=?,updated_at=? WHERE deployment_id=? AND generation=3",
    (container_id, host_port, now + 5, deploy_b),
)
conn.execute(
    "UPDATE remote_deployment_saga SET generation=5,fencing_token=22,phase='container_started',updated_at=? "
    "WHERE deployment_id=? AND generation=4",
    (now + 6, deploy_b),
)
health_evidence = json.dumps({"ok": True, "latency_ms": 12, "health_path": "/health", "checked_at_unix": now + 6}, separators=(",", ":"))
try:
    conn.execute(
        "UPDATE remote_deployment_saga SET generation=6,fencing_token=22,phase='health_verified',"
        "health_evidence_json=?,updated_at=? WHERE deployment_id=? AND generation=5",
        (json.dumps({"ok": True, "latency_ms": 13, "health_path": "/health", "checked_at_unix": now + 6}), now + 7, deploy_b),
    )
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL health phase accepted evidence that differs from the worker health receipt")
conn.execute(
    "UPDATE remote_deployment_saga SET generation=6,fencing_token=22,phase='health_verified',"
    "health_evidence_json=?,updated_at=? WHERE deployment_id=? AND generation=5",
    (health_evidence, now + 8, deploy_b),
)
assert conn.execute("SELECT phase,container_id,host_port FROM remote_deployment_saga WHERE deployment_id=?", (deploy_b,)).fetchone() == ("health_verified", container_id, host_port)
print("PASS database accepts exact container create/start and health receipts, and rejects mismatched health latency")

retry_command_id = uuid.uuid4().bytes
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json) "
    "VALUES(?,?,?,?,?,?,?,'acked',?)",
    (retry_command_id, server_b, job_b, 22, step, kind, params_json, result_json),
)
conn.execute(insert_receipt, (
    deploy_b, app_b, step, server_b, 3, spec_hash, kind, digest(params_json),
    retry_command_id, job_b, 22, result_json, digest(result_json), now + 1,
))
row_retry = conn.execute(
    "SELECT command_id,job_fencing_token FROM remote_deployment_step_receipt WHERE deployment_id=? AND step_key=?",
    (deploy_b, step),
).fetchone()
assert row_retry == (command_id, 21), row_retry
print("PASS cross-attempt replay reuses the first immutable semantic receipt")

# A command for the wrong workflow step cannot back a receipt.
wrong_id = uuid.uuid4().bytes
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json) "
    "VALUES(?,?,?,?,?,?,?,'acked',?)",
    (wrong_id, server_b, job_b, 22, "wrong-step", kind, params_json, result_json),
)
try:
    conn.execute(insert_receipt, (
        deploy_b, app_b, "another-step", server_b, 3, spec_hash, kind, digest(params_json),
        wrong_id, job_b, 22, result_json, digest(result_json), now + 2,
    ))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL command step key mismatch must be rejected")
print("PASS database rejects receipts backed by a different command step key")

# Even a correct command is rejected when its job lease expires.
conn.execute("UPDATE job SET lease_expires_at=? WHERE id=?", (now - 1, job_b))
try:
    conn.execute(
        "UPDATE remote_deployment_saga SET generation=7,fencing_token=22,phase='compensating',updated_at=? "
        "WHERE deployment_id=? AND generation=6",
        (now + 9, deploy_b),
    )
except sqlite3.IntegrityError as exc:
    assert "current live job lease" in str(exc), str(exc)
else:
    raise SystemExit("FAIL expired deployment job lease must not authorize a saga phase change")
print("PASS database rejects saga phase changes after the current job lease expires")
expired_id = uuid.uuid4().bytes
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json) "
    "VALUES(?,?,?,?,?,?,?,'acked',?)",
    (expired_id, server_b, job_b, 22, "health-check", "deploy.health_verify", params_json, result_json),
)
expired_result = dict(result, step="deploy.health_verify")
expired_json = json.dumps(expired_result, separators=(",", ":"))
try:
    conn.execute(insert_receipt, (
        deploy_b, app_b, "health-check", server_b, 3, spec_hash, "deploy.health_verify", digest(params_json),
        expired_id, job_b, 22, expired_json, digest(expired_json), now + 3,
    ))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL expired job lease must not authorize a deployment receipt")
print("PASS database rejects receipt insertion after job lease expiry")

# Immutable receipt retention.
try:
    conn.execute("UPDATE remote_deployment_step_receipt SET result_sha256=? WHERE deployment_id=? AND step_key=?", ("f" * 64, deploy_b, step))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL step receipts must be immutable")
try:
    conn.execute("DELETE FROM remote_deployment_step_receipt WHERE deployment_id=? AND step_key=?", (deploy_b, step))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL step receipts must be retained")
print("PASS step receipts are append-only and deletion-protected")

# Source contract: storage must compare all semantic fields on conflict and the
# exact command step key before accepting the durable receipt.
source = (ROOT / "crates/sovereign-storage-sqlite/src/remote_deployment_saga.rs").read_text()
for needle in [
    "command_step_key != new.step_key",
    "receipt.params_sha256 != new.params_sha256",
    "receipt.result_json != result_json",
    "receipt.kind != new.kind",
    "receipt.step_key != kind",
    "validate_phase_receipt(&current, &update, &receipt)?",
    "WHERE deployment_id=? AND kind=? AND step_key=kind",
    "UPDATE job SET updated_at=updated_at WHERE id=(SELECT job_id FROM deployment WHERE id=?)",
    "AND fencing_token=? AND state IN ('running','inspecting') AND lease_expires_at>?",
    "new.job_fencing_token < saga_job_fence",
    # Migration 0052 appends deployment_fence to the old saga table. SQLx
    # projections must therefore be explicit and ordered to each Rust model.
    "SELECT deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,\\\n         spec_sha256,spec_json,requested_image_ref,pinned_image_ref,container_name,container_id,host_port,",
    "SELECT app_id,deployment_id,step_key,server_id,deployment_fence,spec_sha256,kind,params_sha256,\\\n         command_id,job_id,job_fencing_token,result_json,result_sha256,recorded_at",
]:
    assert needle in source, f"missing source contract: {needle}"
print("PASS storage code rejects semantic receipt conflicts across attempts")
assert "SELECT * FROM remote_deployment_saga " not in source
assert "SELECT * FROM remote_deployment_saga WHERE" not in source
assert "SELECT * FROM remote_deployment_step_receipt" not in source
assert source.count("SELECT deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,") == 3
assert source.count("SELECT app_id,deployment_id,step_key,server_id,deployment_fence,spec_sha256,kind,params_sha256,") == 3
print("PASS all three saga and three receipt projections use explicit model ordering")
agent_tests = (ROOT / "crates/sovereign/src/agent_executor.rs").read_text()
assert "schema_v3_deployment_identity_survives_job_fence_reclamation" in agent_tests
assert "schema_v1_deployment_identity_remains_bound_to_its_legacy_fence" in agent_tests
storage_tests = (ROOT / "crates/sovereign-storage-sqlite/tests/remote_deployment_saga.rs").read_text()
assert "deployment_step_receipt_is_immutable_and_reused_after_job_reclaim" in storage_tests
assert "saga_cannot_advance_runtime_effect_phase_without_acknowledged_step_receipt" in storage_tests
assert "saga_phase_requires_current_live_attempt_but_reuses_prior_semantic_receipt" in storage_tests
print("PASS Rust regression tests are authored for receipt-gated phase changes, current-job fencing and cross-attempt receipt reuse")
print("PASS P11.25f receipt-gated phase, live-job fencing and canonical receipt SQLite exercises")
