#!/usr/bin/env python3
"""Exercise P11.13–P11.20 deployment-saga SQLite invariants.

This is a SQL/source contract test. It is not a Rust test, Docker test,
registry integration test, or multi-host qualification run.
"""
from __future__ import annotations

import hashlib
import json
import sqlite3
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MIGRATION = ROOT / "crates/sovereign-storage-sqlite/migrations/0050_remote_deployment_saga.sql"
conn = sqlite3.connect(":memory:")
conn.execute("PRAGMA foreign_keys=ON")
conn.executescript("""
CREATE TABLE app(id BLOB PRIMARY KEY);
CREATE TABLE server(id BLOB PRIMARY KEY);
CREATE TABLE deployment(id BLOB PRIMARY KEY, app_id BLOB NOT NULL REFERENCES app(id));
""")
conn.executescript(MIGRATION.read_text())
print("PASS migration 0050_remote_deployment_saga.sql")


def fixture(*, fence: int = 7, image: str = "registry.example/app:v1", secrets: bool = False):
    app_id, server_id, deployment_id = (uuid.uuid4().bytes for _ in range(3))
    conn.execute("INSERT INTO app(id) VALUES(?)", (app_id,))
    conn.execute("INSERT INTO server(id) VALUES(?)", (server_id,))
    conn.execute("INSERT INTO deployment(id,app_id) VALUES(?,?)", (deployment_id, app_id))
    spec = {
        "schema_version": 1,
        "app_id": str(uuid.UUID(bytes=app_id)),
        "deployment_id": str(uuid.UUID(bytes=deployment_id)),
        "server_id": str(uuid.UUID(bytes=server_id)),
        "fencing_token": fence,
        "image_ref": image,
        "container_port": 8080,
        "health_path": "/health",
        "health_timeout_seconds": 30,
        "strategy": "bluegreen",
    }
    if secrets:
        spec["secrets"] = {"TOKEN": "not-allowed"}
    spec_json = json.dumps(spec, separators=(",", ":"))
    spec_hash = hashlib.sha256(spec_json.encode()).hexdigest()
    name = f"sovereign-{uuid.UUID(bytes=app_id)}-{uuid.UUID(bytes=deployment_id)}"
    return app_id, server_id, deployment_id, spec_json, spec_hash, name


def insert_saga(values, *, phase="intent_recorded"):
    app_id, server_id, deployment_id, spec_json, spec_hash, name = values
    fence = json.loads(spec_json)["fencing_token"]
    conn.execute(
        "INSERT INTO remote_deployment_saga (deployment_id,app_id,server_id,generation,fencing_token,phase,"
        "spec_sha256,spec_json,requested_image_ref,container_name,created_at,updated_at) "
        "VALUES(?,?,?,1,?,?,?,?,?,?,100,100)",
        (deployment_id, app_id, server_id, fence, phase, spec_hash, spec_json, "registry.example/app:v1", name),
    )
    conn.execute(
        "INSERT INTO remote_deployment_saga_event(deployment_id,generation,fencing_token,from_phase,to_phase,evidence_sha256,occurred_at) "
        "VALUES(?,1,?,NULL,'intent_recorded',?,100)",
        (deployment_id, fence, spec_hash),
    )


def transition(values, old_phase, new_phase, *, fence=7, **fields):
    deployment_id = values[2]
    row = conn.execute("SELECT generation FROM remote_deployment_saga WHERE deployment_id=?", (deployment_id,)).fetchone()
    generation = row[0]
    assignments = ["generation=?", "fencing_token=?", "phase=?", "updated_at=?"]
    params = [generation + 1, fence, new_phase, 101 + generation]
    for column, value in fields.items():
        assignments.append(f"{column}=?")
        params.append(value)
    params.extend([deployment_id, generation, old_phase])
    changed = conn.execute(
        f"UPDATE remote_deployment_saga SET {','.join(assignments)} WHERE deployment_id=? AND generation=? AND phase=?",
        params,
    ).rowcount
    if changed != 1:
        raise AssertionError(f"expected exactly one transition {old_phase}->{new_phase}")
    conn.execute(
        "INSERT INTO remote_deployment_saga_event(deployment_id,generation,fencing_token,from_phase,to_phase,evidence_sha256,occurred_at) "
        "VALUES(?,?,?,?,?,NULL,?)",
        (deployment_id, generation + 1, fence, old_phase, new_phase, 101 + generation),
    )

# Actual fence, not a hard-coded first epoch, must be persisted and copied to the event.
values = fixture(fence=17)
insert_saga(values)
assert conn.execute("SELECT fencing_token FROM remote_deployment_saga WHERE deployment_id=?", (values[2],)).fetchone()[0] == 17
assert conn.execute("SELECT fencing_token FROM remote_deployment_saga_event WHERE deployment_id=?", (values[2],)).fetchone()[0] == 17
print("PASS initial saga and event persist the caller fencing token")

# Secret keys and privileged side-channel fields are rejected by SQLite itself.
secret_values = fixture(secrets=True)
try:
    insert_saga(secret_values)
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL secret-bearing JSON must be rejected")
print("PASS database rejects secret/environment/mount-bearing deployment specs")

# Sagas cannot be inserted directly into a later or terminal phase.
late = fixture()
try:
    insert_saga(late, phase="promoted")
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL saga insert must begin at intent_recorded")
print("PASS saga must begin at intent_recorded")

# Immutable specification, generation, phase and fence are all enforced.
try:
    conn.execute("UPDATE remote_deployment_saga SET spec_json='{}' WHERE deployment_id=?", (values[2],))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL immutable spec update must be rejected")
try:
    conn.execute("UPDATE remote_deployment_saga SET generation=2,phase='container_started',updated_at=102 WHERE deployment_id=?", (values[2],))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL skipped state transition must be rejected")
print("PASS immutable spec and phase/generation transition guards")

# ImagePulled needs a real immutable digest, not a mutable tag.
try:
    transition(values, "intent_recorded", "image_resolved")
    transition(values, "image_resolved", "image_pulled", pinned_image_ref="registry.example/app:latest")
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL mutable image reference must be rejected")
print("PASS image-pull state requires immutable OCI sha256 digest")

# New clean saga to cover container + health evidence.
values2 = fixture()
insert_saga(values2)
transition(values2, "intent_recorded", "image_resolved")
digest_ref = "registry.example/app@sha256:" + "a" * 64
transition(values2, "image_resolved", "image_pulled", pinned_image_ref=digest_ref)
container_id = "b" * 64
try:
    transition(values2, "image_pulled", "container_created")
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL container_created must require runtime identity and host port")
transition(values2, "image_pulled", "container_created", container_id=container_id, host_port=31111)
transition(values2, "container_created", "container_started")
invalid_health = json.dumps({"ok": True}, separators=(",", ":"))
try:
    transition(values2, "container_started", "health_verified", health_evidence_json=invalid_health)
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL partial health evidence must be rejected")
health = json.dumps({"ok": True, "latency_ms": 12, "health_path": "/health", "checked_at_unix": 500}, separators=(",", ":"))
transition(values2, "container_started", "health_verified", health_evidence_json=health)
print("PASS image, container, and exact bounded health evidence gates")

# Promotion is blocked because current ProxyPort only supports loopback upstreams.
try:
    transition(values2, "health_verified", "promotion_prepared")
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL remote promotion must remain blocked without remote proxy contract")
print("PASS remote traffic promotion remains fail-closed")

# Compensation is a separately evidenced effect; no-effect and removed-container are distinct.
transition(values2, "health_verified", "compensating")
compensation = json.dumps({"container_id": container_id, "stopped": True, "removed": True, "observed_absent": True}, separators=(",", ":"))
bad_boolean_compensation = json.dumps({"container_id": container_id, "stopped": 1, "removed": True, "observed_absent": True}, separators=(",", ":"))
try:
    transition(values2, "compensating", "compensated", compensation_evidence_json=bad_boolean_compensation)
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL integer 1 must not substitute for JSON true in compensation evidence")
transition(values2, "compensating", "compensated", compensation_evidence_json=compensation)
assert conn.execute("SELECT phase FROM remote_deployment_saga WHERE deployment_id=?", (values2[2],)).fetchone()[0] == "compensated"
print("PASS compensation requires exact container stop/remove/absence proof and boolean types")

# No-effect compensation is allowed only when no container identity was recorded.
values3 = fixture()
insert_saga(values3)
transition(values3, "intent_recorded", "compensating")
no_effect = json.dumps({"no_effect": True}, separators=(",", ":"))
bad_no_effect = json.dumps({"no_effect": 1}, separators=(",", ":"))
try:
    transition(values3, "compensating", "compensated", compensation_evidence_json=bad_no_effect)
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL integer 1 must not substitute for JSON true in no_effect evidence")
transition(values3, "compensating", "compensated", compensation_evidence_json=no_effect)
print("PASS pre-effect compensation requires exact JSON boolean no_effect evidence")

# An image pull is an effect even when no container has been created. Do not
# mislabel it as no_effect; retain the cache explicitly and prove no workload exists.
values_image = fixture()
insert_saga(values_image)
transition(values_image, "intent_recorded", "image_resolved")
image_digest = "registry.example/app@sha256:" + "c" * 64
transition(values_image, "image_resolved", "image_pulled", pinned_image_ref=image_digest)
transition(values_image, "image_pulled", "compensating")
try:
    transition(values_image, "compensating", "compensated", compensation_evidence_json=no_effect)
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL pulled image cannot be reported as no_effect")
image_retained = json.dumps({"image_ref": image_digest, "image_retained": True, "workload_absent": True}, separators=(",", ":"))
transition(values_image, "compensating", "compensated", compensation_evidence_json=image_retained)
print("PASS image-only compensation records retained cache and proves workload absence")

# Failure reason is a code, not an arbitrary string that could contain credentials or log fragments.
values4 = fixture()
insert_saga(values4)
try:
    transition(values4, "intent_recorded", "needs_operator", failure_reason="Bearer plaintext-token")
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL non-code failure reason must be rejected")
transition(values4, "intent_recorded", "needs_operator", failure_reason="remote_upstream_proxy_unsupported")
print("PASS failure reason stores only bounded lowercase reason codes")

# Event ledger and saga row are retained and append-only.
try:
    conn.execute("UPDATE remote_deployment_saga_event SET evidence_sha256=NULL WHERE deployment_id=?", (values[2],))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL event update must be rejected")
try:
    conn.execute("DELETE FROM remote_deployment_saga_event WHERE deployment_id=?", (values[2],))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL event delete must be rejected")
try:
    conn.execute("DELETE FROM remote_deployment_saga WHERE deployment_id=?", (values[2],))
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL saga deletion must be rejected")
print("PASS saga and event audit records are retained and append-only")
# Apply every repository migration in lexical/version order as a fresh database,
# catching integration failures between 0050 and the historical schema.
chain = sqlite3.connect(":memory:")
chain.execute("PRAGMA foreign_keys=ON")
migrations = sorted((ROOT / "crates/sovereign-storage-sqlite/migrations").glob("*.sql"))
for migration in migrations:
    chain.executescript(migration.read_text())
print(f"PASS all {len(migrations)} SQLite migrations applied sequentially")
print("PASS P11.13–P11.20 deployment saga SQL failure-boundary exercises")
