#!/usr/bin/env python3
"""Exercise P11 fleet credential, protocol, and acknowledgement SQL contracts."""
from pathlib import Path
import sqlite3
import uuid

ROOT = Path(__file__).resolve().parents[1]
MIG = ROOT / "crates/sovereign-storage-sqlite/migrations/0039_fleet_credential.sql"
conn = sqlite3.connect(":memory:")
conn.execute("PRAGMA foreign_keys=ON")
# Minimal predecessor schema required by migration 0039. The migration itself
# is executed verbatim; the following statements mirror the SQL adapter.
conn.executescript("""
CREATE TABLE server (id BLOB PRIMARY KEY, status TEXT NOT NULL, role TEXT NOT NULL DEFAULT 'agent', agent_version TEXT, last_seen INTEGER NOT NULL);
CREATE TABLE join_token (token TEXT PRIMARY KEY, consumed_at INTEGER);
CREATE TABLE job (id BLOB PRIMARY KEY);
INSERT INTO server(id,status,last_seen) VALUES (x'01','provisioning',0);
""")
conn.executescript(MIG.read_text())
print("PASS migration 0039_fleet_credential.sql")
server_id = b"\x01"
now = 1000

def put_credential(kind: str, token_hash: str, expires: int | None = None) -> None:
    conn.execute(
        "INSERT INTO server_credential(id,server_id,kind,secret_hash,created_at,expires_at) VALUES(?,?,?,?,?,?)",
        (uuid.uuid4().bytes, server_id, kind, token_hash, now, expires),
    )
    conn.commit()

def exchange(enroll_hash: str, agent_hash: str, at: int, protocol: int) -> bool:
    conn.execute("BEGIN IMMEDIATE")
    try:
        consumed = conn.execute(
            "UPDATE server_credential SET consumed_at=? WHERE secret_hash=? AND kind='enroll' "
            "AND consumed_at IS NULL AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?) "
            "AND EXISTS (SELECT 1 FROM server s WHERE s.id=server_credential.server_id "
            "AND s.status NOT IN ('draining','drained','removed') AND s.role IN ('agent','canary'))",
            (at, enroll_hash, at),
        ).rowcount
        if consumed != 1:
            conn.rollback()
            return False
        sid = conn.execute("SELECT server_id FROM server_credential WHERE secret_hash=?", (enroll_hash,)).fetchone()[0]
        if sid != server_id:
            raise ValueError("server mismatch")
        conn.execute("UPDATE server_credential SET revoked_at=? WHERE server_id=? AND kind='agent' AND revoked_at IS NULL", (at, sid))
        conn.execute(
            "INSERT INTO server_credential(id,server_id,kind,secret_hash,created_at,expires_at,consumed_at,revoked_at,last_used_at,agent_version) "
            "VALUES(?,?,'agent',?,?,NULL,NULL,NULL,?,'agent-test')",
            (uuid.uuid4().bytes, sid, agent_hash, at, at),
        )
        updated = conn.execute(
            "UPDATE server SET status=CASE WHEN status IN ('provisioning','unreachable') THEN 'healthy' ELSE status END, "
            "agent_version=COALESCE('agent-test',agent_version), protocol_version=?, last_seen=? "
            "WHERE id=? AND status NOT IN ('draining','drained','removed') AND role IN ('agent','canary')",
            (protocol, at, sid),
        ).rowcount
        if updated != 1:
            raise ValueError("server no longer eligible")
        conn.commit()
        return True
    except Exception:
        conn.rollback()
        raise

# Successful exchange and rotation.
put_credential("enroll", "e" * 64, now + 60)
put_credential("agent", "a" * 64)
assert exchange("e" * 64, "b" * 64, now, 1)
assert conn.execute("SELECT consumed_at FROM server_credential WHERE secret_hash=?", ("e" * 64,)).fetchone()[0] == now
assert conn.execute("SELECT revoked_at FROM server_credential WHERE secret_hash=?", ("a" * 64,)).fetchone()[0] == now
assert conn.execute("SELECT status,protocol_version FROM server WHERE id=?", (server_id,)).fetchone() == ("healthy", 1)
print("PASS single-use enrollment exchange + old agent credential revocation + activation")
assert not exchange("e" * 64, "c" * 64, now, 1)
assert conn.execute("SELECT COUNT(*) FROM server_credential WHERE secret_hash=?", ("c" * 64,)).fetchone()[0] == 0
print("PASS consumed enrollment cannot be replayed")

# If the generated token hash collides with another credential, the insert
# fails and the enroll-token consumption/old-token revocation roll back.
put_credential("enroll", "d" * 64, now + 60)
try:
    exchange("d" * 64, "b" * 64, now + 1, 1)  # duplicate unique secret_hash
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL duplicate hash exchange should fail")
assert conn.execute("SELECT consumed_at FROM server_credential WHERE secret_hash=?", ("d" * 64,)).fetchone()[0] is None
assert conn.execute("SELECT revoked_at FROM server_credential WHERE secret_hash=?", ("b" * 64,)).fetchone()[0] is None
print("PASS failed credential insert rolls back enrollment consumption and credential revocation")

# Draining hosts cannot enroll.
conn.execute("UPDATE server SET status='draining' WHERE id=?", (server_id,))
conn.commit()
put_credential("enroll", "f" * 64, now + 60)
assert not exchange("f" * 64, "f" * 64, now + 2, 1)
assert conn.execute("SELECT consumed_at FROM server_credential WHERE secret_hash=?", ("f" * 64,)).fetchone()[0] is None
print("PASS draining host cannot enroll")

# Non-agent roles cannot consume enrollment credentials.
conn.execute("UPDATE server SET status='provisioning',role='control_plane' WHERE id=?", (server_id,))
conn.commit()
put_credential("enroll", "g" * 64, now + 60)
assert not exchange("g" * 64, "h" * 64, now + 3, 1)
assert conn.execute("SELECT consumed_at FROM server_credential WHERE secret_hash=?", ("g" * 64,)).fetchone()[0] is None
print("PASS ineligible server role cannot enroll")

# An enrollment token expires at the exact expiry instant.
conn.execute("UPDATE server SET role='agent' WHERE id=?", (server_id,))
conn.commit()
put_credential("enroll", "i" * 64, now + 60)
assert not exchange("i" * 64, "j" * 64, now + 60, 1)
assert conn.execute("SELECT consumed_at FROM server_credential WHERE secret_hash=?", ("i" * 64,)).fetchone()[0] is None
print("PASS enrollment token is expired at its exact expiry instant")

# Heartbeat protocol is persisted; a mismatch can be gated by command poll.
conn.execute("UPDATE server SET status='healthy',protocol_version=2,last_seen=? WHERE id=?", (now + 10, server_id))
conn.commit()
assert conn.execute("SELECT protocol_version FROM server WHERE id=?", (server_id,)).fetchone()[0] == 2
print("PASS heartbeat protocol mismatch is persisted")

# Command acknowledgements are accepted only once from dispatched state.
job_id = uuid.uuid4().bytes
command_id = uuid.uuid4().bytes
conn.execute("INSERT INTO job(id) VALUES(?)", (job_id,))
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,kind,params_json,state,created_at) VALUES(?,?,?,?,?,'{}','pending',?)",
    (command_id, server_id, job_id, 0, "deploy", now),
)
ack_sql = "UPDATE agent_command SET state='acked',acked_at=?,result_json='{}' WHERE id=? AND server_id=? AND fencing_token=? AND state='dispatched'"
assert conn.execute(ack_sql, (now + 1, command_id, server_id, 0)).rowcount == 0
conn.execute("UPDATE agent_command SET state='dispatched',dispatched_at=? WHERE id=? AND state='pending'", (now, command_id))
assert conn.execute(ack_sql, (now + 1, command_id, server_id, 0)).rowcount == 1
assert conn.execute("UPDATE agent_command SET state='failed',acked_at=? WHERE id=? AND server_id=? AND fencing_token=? AND state='dispatched'", (now + 2, command_id, server_id, 0)).rowcount == 0
assert conn.execute("SELECT state FROM agent_command WHERE id=?", (command_id,)).fetchone()[0] == "acked"
print("PASS command ack requires dispatched state and terminal outcome cannot be overwritten")

# Drain must expire only work that has not crossed the dispatch boundary. A
# dispatched row may already have caused an external effect and remains ackable.
second_job_id = uuid.uuid4().bytes
pending_id = uuid.uuid4().bytes
inflight_id = uuid.uuid4().bytes
conn.execute("INSERT INTO job(id) VALUES(?)", (second_job_id,))
for cid, state in ((pending_id, "pending"), (inflight_id, "dispatched")):
    conn.execute(
        "INSERT INTO agent_command(id,server_id,job_id,fencing_token,kind,params_json,state,created_at) VALUES(?,?,?,?,?,'{}',?,?)",
        (cid, server_id, second_job_id, 1 if state == "dispatched" else 0, "deploy", state, now + 10),
    )
expired = conn.execute(
    "UPDATE agent_command SET state='expired' WHERE server_id=? AND state='pending'",
    (server_id,),
).rowcount
assert expired == 1
assert conn.execute("SELECT state FROM agent_command WHERE id=?", (pending_id,)).fetchone()[0] == "expired"
assert conn.execute("SELECT state FROM agent_command WHERE id=?", (inflight_id,)).fetchone()[0] == "dispatched"
has_inflight = conn.execute(
    "SELECT EXISTS(SELECT 1 FROM agent_command WHERE server_id=? AND state='dispatched')",
    (server_id,),
).fetchone()[0]
assert has_inflight == 1
conn.execute("UPDATE agent_command SET state='acked' WHERE id=?", (inflight_id,))
has_inflight_after_ack = conn.execute(
    "SELECT EXISTS(SELECT 1 FROM agent_command WHERE server_id=? AND state='dispatched')",
    (server_id,),
).fetchone()[0]
assert has_inflight_after_ack == 0
print("PASS drain expiry does not erase dispatched/in-flight acknowledgement path")
print("PASS decommission query blocks until dispatched commands settle")
print("PASS P11 SQLite contract exercises")

# Delivery lease: a poll response can be lost after the dispatch CAS commits.
# The same command ID becomes pollable after 30s, and a competing poller still
# cannot win the claim until that lease expires.
lease_migration = ROOT / "crates/sovereign-storage-sqlite/migrations/0048_agent_command_delivery_lease.sql"
conn.executescript(lease_migration.read_text())
lease_job = uuid.uuid4().bytes
lease_cmd = uuid.uuid4().bytes
conn.execute("INSERT INTO job(id) VALUES(?)", (lease_job,))
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,kind,params_json,state,created_at) VALUES(?,?,?,?,?,'{}','pending',?)",
    (lease_cmd, server_id, lease_job, 4, "log.fetch", now + 100,)
)
conn.commit()
assert conn.execute(
    "SELECT COUNT(*) FROM agent_command WHERE id=? AND (state='pending' OR (state='dispatched' AND delivery_lease_until<=?))",
    (lease_cmd, now + 100),
).fetchone()[0] == 1
first_claim = conn.execute(
    "UPDATE agent_command SET state='dispatched',dispatched_at=COALESCE(dispatched_at,?),delivery_lease_until=?,delivery_count=delivery_count+1 WHERE id=? AND (state='pending' OR (state='dispatched' AND delivery_lease_until<=?))",
    (now + 100, now + 130, lease_cmd, now + 100),
).rowcount
assert first_claim == 1
assert conn.execute(
    "SELECT COUNT(*) FROM agent_command WHERE id=? AND state='dispatched' AND delivery_lease_until<=?",
    (lease_cmd, now + 129),
).fetchone()[0] == 0
assert conn.execute(
    "UPDATE agent_command SET state='dispatched',dispatched_at=COALESCE(dispatched_at,?),delivery_lease_until=?,delivery_count=delivery_count+1 WHERE id=? AND (state='pending' OR (state='dispatched' AND delivery_lease_until<=?))",
    (now + 101, now + 131, lease_cmd, now + 101),
).rowcount == 0
assert conn.execute(
    "SELECT COUNT(*) FROM agent_command WHERE id=? AND state='dispatched' AND delivery_lease_until<=?",
    (lease_cmd, now + 130),
).fetchone()[0] == 1
assert conn.execute(
    "UPDATE agent_command SET state='dispatched',dispatched_at=COALESCE(dispatched_at,?),delivery_lease_until=?,delivery_count=delivery_count+1 WHERE id=? AND (state='pending' OR (state='dispatched' AND delivery_lease_until<=?))",
    (now + 130, now + 160, lease_cmd, now + 130),
).rowcount == 1
assert conn.execute("SELECT delivery_count FROM agent_command WHERE id=?", (lease_cmd,)).fetchone()[0] == 2
conn.execute(
    "UPDATE agent_command SET state='acked',acked_at=?,delivery_lease_until=0 WHERE id=? AND state='dispatched'",
    (now + 140, lease_cmd),
)
assert conn.execute(
    "SELECT COUNT(*) FROM agent_command WHERE id=? AND (state='pending' OR (state='dispatched' AND delivery_lease_until<=?))",
    (lease_cmd, now + 999),
).fetchone()[0] == 0
assert conn.execute("SELECT delivery_lease_until FROM agent_command WHERE id=?", (lease_cmd,)).fetchone()[0] == 0
print("PASS lost poll response re-delivers same command ID only after delivery lease expiry")
print("PASS terminal ack clears the delivery lease and prevents further redelivery")

# Per-server agent instance fencing: only one live process may own a registered
# server. A later process takes over only after expiry and increments the epoch.
instance_migration = ROOT / "crates/sovereign-storage-sqlite/migrations/0049_agent_instance_lease.sql"
conn.executescript(instance_migration.read_text())
conn.execute("UPDATE server SET status='healthy', agent_instance_id=NULL, agent_instance_epoch=0, agent_instance_lease_until=0 WHERE id=?", (server_id,))
conn.commit()
first_instance = str(uuid.uuid4())
second_instance = str(uuid.uuid4())
claim_sql = (
    "UPDATE server SET agent_instance_epoch=CASE WHEN agent_instance_id=? AND agent_instance_lease_until>? THEN agent_instance_epoch ELSE agent_instance_epoch+1 END, "
    "agent_instance_id=?, agent_instance_lease_until=? WHERE id=? AND status IN ('healthy','unreachable') "
    "AND (agent_instance_id IS NULL OR agent_instance_lease_until<=? OR agent_instance_id=?)"
)
assert conn.execute(claim_sql, (first_instance, now + 200, first_instance, now + 320, server_id, now + 200, first_instance)).rowcount == 1
first_epoch = conn.execute("SELECT agent_instance_epoch FROM server WHERE id=?", (server_id,)).fetchone()[0]
assert first_epoch == 1
assert conn.execute(claim_sql, (second_instance, now + 201, second_instance, now + 321, server_id, now + 201, second_instance)).rowcount == 0
print("PASS only one live agent instance can claim a server")

renew_sql = (
    "UPDATE server SET agent_instance_lease_until=? WHERE id=? AND agent_instance_id=? AND agent_instance_epoch=? "
    "AND agent_instance_lease_until>? AND status IN ('healthy','unreachable','draining')"
)
assert conn.execute(renew_sql, (now + 330, server_id, first_instance, first_epoch, now + 210)).rowcount == 1
assert conn.execute(claim_sql, (second_instance, now + 329, second_instance, now + 451, server_id, now + 329, second_instance)).rowcount == 0
assert conn.execute(claim_sql, (second_instance, now + 331, second_instance, now + 451, server_id, now + 331, second_instance)).rowcount == 1
second_epoch = conn.execute("SELECT agent_instance_epoch FROM server WHERE id=?", (server_id,)).fetchone()[0]
assert second_epoch == 2
# Even the same process UUID must receive a new epoch after its lease expires.
assert conn.execute(claim_sql, (second_instance, now + 451, second_instance, now + 571, server_id, now + 451, second_instance)).rowcount == 1
reclaimed_epoch = conn.execute("SELECT agent_instance_epoch FROM server WHERE id=?", (server_id,)).fetchone()[0]
assert reclaimed_epoch == second_epoch + 1
second_epoch = reclaimed_epoch
assert conn.execute("SELECT EXISTS(SELECT 1 FROM server WHERE id=? AND agent_instance_id=? AND agent_instance_epoch=? AND agent_instance_lease_until>?)", (server_id, second_instance, 2, now + 452)).fetchone()[0] == 0
print("PASS expired lease reclamation with the same instance ID still advances epoch")
assert conn.execute(
    "SELECT EXISTS(SELECT 1 FROM server WHERE id=? AND agent_instance_id=? AND agent_instance_epoch=? AND agent_instance_lease_until>?)",
    (server_id, first_instance, first_epoch, now + 332),
).fetchone()[0] == 0
print("PASS lease takeover increments epoch and invalidates the previous process")

# Session identity/fence is included in the command-claim transaction and the
# acknowledgement CAS. A stale process may keep its bearer secret, but it can
# neither poll nor settle work after takeover.
lease_job_2 = uuid.uuid4().bytes
lease_cmd_2 = uuid.uuid4().bytes
conn.execute("INSERT INTO job(id) VALUES(?)", (lease_job_2,))
conn.execute(
    "INSERT INTO agent_command(id,server_id,job_id,fencing_token,kind,params_json,state,created_at,dispatched_at,delivery_lease_until) "
    "VALUES(?,?,?,?,?,'{}','dispatched',?,?,?)",
    (lease_cmd_2, server_id, lease_job_2, 7, "app.stop", now + 330, now + 330, now + 360),
)
conn.commit()
claim_session_sql = (
    "UPDATE server SET agent_instance_lease_until=agent_instance_lease_until WHERE id=? AND agent_instance_id=? "
    "AND agent_instance_epoch=? AND agent_instance_lease_until>? AND status='healthy'"
)
assert conn.execute(claim_session_sql, (server_id, first_instance, first_epoch, now + 332)).rowcount == 0
assert conn.execute(claim_session_sql, (server_id, second_instance, second_epoch, now + 332)).rowcount == 1
fenced_ack_sql = (
    "UPDATE agent_command SET state='acked',acked_at=?,delivery_lease_until=0 WHERE id=? AND server_id=? "
    "AND fencing_token=? AND state='dispatched' AND EXISTS (SELECT 1 FROM server WHERE id=? "
    "AND agent_instance_id=? AND agent_instance_epoch=? AND agent_instance_lease_until>? "
    "AND status IN ('healthy','unreachable','draining'))"
)
assert conn.execute(fenced_ack_sql, (now + 333, lease_cmd_2, server_id, 7, server_id, first_instance, first_epoch, now + 333)).rowcount == 0
assert conn.execute("SELECT state FROM agent_command WHERE id=?", (lease_cmd_2,)).fetchone()[0] == "dispatched"
assert conn.execute(fenced_ack_sql, (now + 334, lease_cmd_2, server_id, 7, server_id, second_instance, second_epoch, now + 334)).rowcount == 1
print("PASS stale agent instance cannot poll or acknowledge after takeover")

# P11.25 step-scoped command IDs: rebuild must preserve historical command
# identity in the legacy namespace while allowing multiple steps per job fence.
step_key_migration = ROOT / "crates/sovereign-storage-sqlite/migrations/0051_agent_command_step_key.sql"
legacy_rows_before = conn.execute(
    "SELECT id, job_id, fencing_token FROM agent_command ORDER BY created_at LIMIT 1"
).fetchone()
if legacy_rows_before is None:
    raise SystemExit("FAIL expected historical command row before step-key migration")
conn.executescript(step_key_migration.read_text())
assert conn.execute("SELECT step_key FROM agent_command WHERE id=?", (legacy_rows_before[0],)).fetchone()[0] == "legacy"
print("PASS P11.25 migration preserves historical command rows in legacy step namespace")

step_job = lease_job_2
step_fence = 7
for step_key, kind, params in (
    ("image-pull", "deploy.image_pull", '{"image":"registry.example/app@sha256:abc"}'),
    ("container-create", "deploy.container_create", '{"container_port":8080}'),
):
    conn.execute(
        "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,created_at) "
        "VALUES(?,?,?,?,?,?,?,'pending',?)",
        (uuid.uuid4().bytes, server_id, step_job, step_fence, step_key, kind, params, now + 400),
    )
conn.commit()
assert conn.execute(
    "SELECT COUNT(*) FROM agent_command WHERE job_id=? AND fencing_token=? AND step_key IN ('image-pull','container-create')",
    (step_job, step_fence),
).fetchone()[0] == 2
print("PASS same job fence can own independent durable command steps")

try:
    conn.execute(
        "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,created_at) "
        "VALUES(?,?,?,?,?,?,?,'pending',?)",
        (uuid.uuid4().bytes, server_id, step_job, step_fence, "image-pull", "deploy.image_pull", '{"image":"different"}', now + 401),
    )
except sqlite3.IntegrityError:
    pass
else:
    raise SystemExit("FAIL duplicate job/fence/step identity should be rejected")
conn.rollback()
print("PASS unique job/fence/step constraint prevents a second effect identity")

for invalid_step_key in ("", "A-bad", "space key", "../escape", ".edge", "edge-", "x" * 65):
    try:
        conn.execute(
            "INSERT INTO agent_command(id,server_id,job_id,fencing_token,step_key,kind,params_json,state,created_at) "
            "VALUES(?,?,?,?,?,?,?,'pending',?)",
            (uuid.uuid4().bytes, server_id, uuid.uuid4().bytes, 9, invalid_step_key, "deploy.test", "{}", now + 402),
        )
    except sqlite3.IntegrityError:
        conn.rollback()
    else:
        raise SystemExit(f"FAIL invalid step key accepted: {invalid_step_key!r}")
print("PASS SQLite rejects empty, oversized, uppercase, whitespace and path-like step keys")
