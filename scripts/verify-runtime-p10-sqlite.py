#!/usr/bin/env python3
"""Exercise P10 SQLite migrations and critical fencing/boot-recovery SQL."""
from pathlib import Path
import hashlib
import sqlite3
import uuid

ROOT = Path(__file__).resolve().parents[1]
MIGRATIONS = ROOT / "crates/sovereign-storage-sqlite/migrations"
conn = sqlite3.connect(":memory:")
conn.execute("PRAGMA foreign_keys=ON")
for filename in (
    "0043_runtime_workload.sql",
    "0044_runtime_hosts_and_process_identity.sql",
    "0045_runtime_launch_intents.sql",
    "0046_runtime_launch_boot_identity.sql",
    "0047_runtime_assignment_guards.sql",
):
    conn.executescript((MIGRATIONS / filename).read_text())
    print(f"PASS migration {filename}")

workload_id, tenant_id, app_id, deployment_id, host_id = [uuid.uuid4() for _ in range(5)]
spec = '{"schema_version":"v1"}'
spec_hash = hashlib.sha256(spec.encode()).hexdigest()
boot_a = "00000000-0000-4000-8000-000000000001"
boot_b = "00000000-0000-4000-8000-000000000002"
attempt_id = str(uuid.uuid4())
conn.execute(
    "INSERT INTO runtime_workload (workload_id,tenant_id,app_id,deployment_id,host_id,desired_state,observed_state,generation,fencing_token,spec_json,spec_sha256,cgroup_name,created_at,updated_at) VALUES (?,?,?,?,?,'running','unknown',1,0,?,?,?,?,?)",
    (workload_id.bytes, tenant_id.bytes, app_id.bytes, deployment_id.bytes, host_id.bytes, spec, spec_hash, f"workload-{workload_id.hex}", 10, 10),
)
conn.execute(
    "INSERT INTO runtime_host (host_id,node_identity,boot_id,status,architecture,agent_version,cpu_capacity_millis,memory_capacity_bytes,pids_capacity,controllers_json,capabilities_json,isolation_classes_json,labels_json,host_generation,heartbeat_at,created_at,updated_at) VALUES (?,?,?,'active','amd64','test',2000,2147483648,2048,'[\"cpu\",\"memory\",\"pids\"]','[]','[]','{}',1,10,10,10)",
    (host_id.bytes, "a" * 64, boot_a),
)
conn.execute(
    "INSERT INTO runtime_workload_assignment VALUES (?,?,?,?,?,?,?,?)",
    (workload_id.bytes, host_id.bytes, 1, 1, 1000, 536870912, 256, 10),
)
# The DB trigger is a second line of defense behind the Rust admission
# transaction: no writer can over-reserve a host or assign a stale generation.
second_workload_id = uuid.uuid4()
conn.execute(
    "INSERT INTO runtime_workload (workload_id,tenant_id,app_id,deployment_id,host_id,desired_state,observed_state,generation,fencing_token,spec_json,spec_sha256,cgroup_name,created_at,updated_at) VALUES (?,?,?,?,NULL,'running','unknown',1,0,?,?,?,?,?)",
    (second_workload_id.bytes, uuid.uuid4().bytes, uuid.uuid4().bytes, uuid.uuid4().bytes, spec, spec_hash, f"workload-{second_workload_id.hex}", 10, 10),
)
try:
    conn.execute("INSERT INTO runtime_workload_assignment VALUES (?,?,?,?,?,?,?,?)", (second_workload_id.bytes, host_id.bytes, 1, 1, 1500, 1, 1, 12))
except sqlite3.IntegrityError as error:
    assert "CPU reservation capacity exceeded" in str(error)
    print("PASS storage trigger prevents CPU over-reservation")
else:
    raise SystemExit("FAIL over-capacity host assignment was accepted")
try:
    conn.execute("INSERT INTO runtime_workload_assignment VALUES (?,?,?,?,?,?,?,?)", (second_workload_id.bytes, host_id.bytes, 2, 1, 100, 1, 1, 12))
except sqlite3.IntegrityError:
    print("PASS storage trigger rejects stale workload generation")
else:
    raise SystemExit("FAIL stale workload generation assignment was accepted")
try:
    conn.execute("INSERT INTO runtime_workload_assignment VALUES (?,?,?,?,?,?,?,?)", (second_workload_id.bytes, host_id.bytes, 1, 2, 100, 1, 1, 12))
except sqlite3.IntegrityError:
    print("PASS storage trigger rejects stale host generation")
else:
    raise SystemExit("FAIL stale host generation assignment was accepted")
conn.execute("INSERT INTO runtime_workload_assignment VALUES (?,?,?,?,?,?,?,?)", (second_workload_id.bytes, host_id.bytes, 1, 1, 500, 100, 10, 12))
try:
    conn.execute("DELETE FROM runtime_workload_assignment WHERE workload_id=?", (second_workload_id.bytes,))
except sqlite3.IntegrityError:
    print("PASS storage trigger blocks premature assignment release")
else:
    raise SystemExit("FAIL live workload assignment was released")
conn.execute("UPDATE runtime_workload SET desired_state='stopped',observed_state='stopped' WHERE workload_id=?", (second_workload_id.bytes,))
assert conn.execute("DELETE FROM runtime_workload_assignment WHERE workload_id=?", (second_workload_id.bytes,)).rowcount == 1
print("PASS terminal empty workload can release its assignment")
# SQLite fires BEFORE INSERT for ON CONFLICT DO UPDATE; the INSERT capacity
# guard must not double-count the existing row before the UPDATE guard runs.
conn.execute("INSERT INTO runtime_workload_assignment VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(workload_id) DO UPDATE SET host_id=excluded.host_id,workload_generation=excluded.workload_generation,host_generation=excluded.host_generation,cpu_millis=excluded.cpu_millis,memory_bytes=excluded.memory_bytes,pids_count=excluded.pids_count,assigned_at=excluded.assigned_at", (workload_id.bytes, host_id.bytes, 1, 1, 1200, 536870912, 256, 13))
assert conn.execute("SELECT cpu_millis FROM runtime_workload_assignment WHERE workload_id=?", (workload_id.bytes,)).fetchone()[0] == 1200
print("PASS assignment upsert does not double-count its previous reservation")

conn.execute(
    "UPDATE runtime_workload SET observed_state='creating',launch_attempt_id=?,launch_attempt_generation=1,launch_attempt_fence=1,launch_started_at=11,launch_attempt_boot_id=? WHERE workload_id=?",
    (attempt_id, boot_a, workload_id.bytes),
)
assert conn.execute("SELECT launch_attempt_boot_id FROM runtime_workload").fetchone()[0] == boot_a
try:
    conn.execute("UPDATE runtime_workload SET launch_attempt_boot_id=NULL WHERE workload_id=?", (workload_id.bytes,))
except sqlite3.IntegrityError:
    print("PASS launch-attempt tuple is all-or-nothing")
else:
    raise SystemExit("FAIL partial launch-attempt tuple accepted")

# This mirrors the guarded abort transition in host_registry.rs. The attempt
# can be closed only with current workload/host generation, boot, owner and fence.
conn.execute(
    "UPDATE runtime_workload SET lease_owner='worker',lease_expires_at=50,fencing_token=1 WHERE workload_id=?",
    (workload_id.bytes,),
)
abort_sql = """UPDATE runtime_workload SET observed_state='failed',runtime_pid=NULL,runtime_start_time=NULL,runtime_boot_id=NULL,runtime_pid_namespace_inode=NULL,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,restart_count=restart_count+1,next_restart_at=?,last_exit_at=?,failure_code=?,updated_at=? WHERE workload_id=? AND desired_state='running' AND generation=? AND launch_attempt_generation=? AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND launch_attempt_id=? AND launch_attempt_fence=? AND launch_attempt_boot_id=? AND runtime_pid IS NULL AND restart_count<9223372036854775807 AND EXISTS (SELECT 1 FROM runtime_host h WHERE h.host_id=? AND h.host_generation=? AND h.boot_id=? AND h.status IN ('active','draining')) AND EXISTS (SELECT 1 FROM runtime_workload_assignment a WHERE a.workload_id=runtime_workload.workload_id AND a.host_id=? AND a.host_generation=?)"""
params = (20, 15, "launch_interrupted", 15, workload_id.bytes, 1, 1, host_id.bytes, "worker", 1, 15, attempt_id, 1, boot_a, host_id.bytes, 1, boot_a, host_id.bytes, 1)
assert conn.execute(abort_sql, params).rowcount == 1
assert conn.execute("SELECT observed_state,restart_count,next_restart_at,launch_attempt_boot_id FROM runtime_workload").fetchone() == ("failed", 1, 20, None)
print("PASS launch abort is generation/attempt/fence/host-boot bound")

# A Creating record without PID identity is still tied to the boot that minted
# its attempt; a new boot can clear it and mint a new fence.
new_attempt = str(uuid.uuid4())
conn.execute(
    "UPDATE runtime_workload SET observed_state='creating',launch_attempt_id=?,launch_attempt_generation=1,launch_attempt_fence=3,launch_started_at=21,launch_attempt_boot_id=?,lease_owner='recover',lease_expires_at=60,fencing_token=3 WHERE workload_id=?",
    (new_attempt, boot_a, workload_id.bytes),
)
conn.execute("UPDATE runtime_host SET boot_id=?,host_generation=2,heartbeat_at=30 WHERE host_id=?", (boot_b, host_id.bytes))
stale_heartbeat = conn.execute("UPDATE runtime_host SET heartbeat_at=31 WHERE host_id=? AND boot_id=? AND host_generation=?", (host_id.bytes, boot_a, 1))
assert stale_heartbeat.rowcount == 0
print("PASS stale heartbeat from previous host boot is rejected")
reboot_sql = """UPDATE runtime_workload SET observed_state=CASE WHEN desired_state='stopped' THEN 'stopped' ELSE 'orphaned' END,runtime_pid=NULL,runtime_start_time=NULL,runtime_boot_id=NULL,runtime_pid_namespace_inode=NULL,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,fencing_token=fencing_token+1,lease_owner=NULL,lease_expires_at=NULL,updated_at=? WHERE workload_id=? AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND ((runtime_boot_id IS NOT NULL AND runtime_boot_id<>?) OR (launch_attempt_boot_id IS NOT NULL AND launch_attempt_boot_id<>?)) AND EXISTS (SELECT 1 FROM runtime_host h WHERE h.host_id=? AND h.boot_id=? AND h.host_generation=?) AND fencing_token<9223372036854775807"""
assert conn.execute(reboot_sql, (35, workload_id.bytes, host_id.bytes, "recover", 3, 35, boot_b, boot_b, host_id.bytes, boot_b, 2)).rowcount == 1
assert conn.execute("SELECT observed_state,launch_attempt_id,launch_attempt_boot_id,lease_owner FROM runtime_workload").fetchone() == ("orphaned", None, None, None)
print("PASS reboot invalidates pre-boot Creating attempt even without recorded PID")

# A desired-stopped workload remains stopped when previous-boot identity clears.
conn.execute("UPDATE runtime_workload SET desired_state='stopped',observed_state='running',runtime_pid=123,runtime_start_time=456,runtime_boot_id=?,runtime_pid_namespace_inode=789,lease_owner='stopper',lease_expires_at=80,fencing_token=5 WHERE workload_id=?", (boot_a, workload_id.bytes))
assert conn.execute(reboot_sql, (40, workload_id.bytes, host_id.bytes, "stopper", 5, 40, boot_b, boot_b, host_id.bytes, boot_b, 2)).rowcount == 1
assert conn.execute("SELECT observed_state,runtime_pid,desired_state FROM runtime_workload").fetchone() == ("stopped", None, "stopped")
print("PASS reboot does not restart a stopped workload")

# Process identity tuple trigger blocks PID-only evidence.
try:
    conn.execute("UPDATE runtime_workload SET runtime_pid=77 WHERE workload_id=?", (workload_id.bytes,))
except sqlite3.IntegrityError:
    print("PASS process identity tuple is all-or-nothing")
else:
    raise SystemExit("FAIL partial process identity accepted")

print("PASS P10 SQLite migration and failure-boundary exercises")
