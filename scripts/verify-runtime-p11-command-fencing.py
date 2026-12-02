#!/usr/bin/env python3
"""P11.25c source contracts for job-fenced agent command delivery."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks = [
    ("command selection joins current job fence", "crates/sovereign-storage-sqlite/src/jobs.rs", "j.fencing_token = c.fencing_token AND j.state IN ('running','inspecting')"),
    ("command selection requires live job lease", "crates/sovereign-storage-sqlite/src/jobs.rs", "AND j.lease_expires_at > ?"),
    ("command claim rechecks current job fence", "crates/sovereign-storage-sqlite/src/jobs.rs", "j.fencing_token = agent_command.fencing_token AND j.state IN ('running','inspecting')"),
    ("claim API documents job fence", "crates/sovereign-core/src/ports/jobs.rs", "fence exactly matches the job's current fence"),
    ("stale attempt delivery regression test", "crates/sovereign-storage-sqlite/tests/fleet_agent.rs", "stale_job_fence_commands_are_not_delivered_after_job_reclaim"),
    ("stale commands remain inert", "crates/sovereign-storage-sqlite/tests/fleet_agent.rs", "stale-fence command must not reach an agent"),
    ("current attempt command remains deliverable", "crates/sovereign-storage-sqlite/tests/fleet_agent.rs", "assert_eq!(current_delivery[0].id, current_id)"),
]
failed = []
for label, rel, needle in checks:
    path = ROOT / rel
    if not path.is_file() or needle not in path.read_text():
        print(f"FAIL {label}")
        failed.append(label)
    else:
        print(f"PASS {label}")
if failed:
    raise SystemExit(f"{len(failed)} P11.25c checks failed: {', '.join(failed)}")
print(f"PASS {len(checks)} P11.25c command-fencing source contracts")

storage_source = (ROOT / "crates/sovereign-storage-sqlite/src/jobs.rs").read_text()
select_start = storage_source.index('let rows = sqlx::query(\n            "SELECT c.id FROM agent_command c')
select_end = storage_source.index(".fetch_all(&mut *tx)", select_start)
select_block = storage_source[select_start:select_end]
assert select_block.count(".bind(") == 4, "SELECT bind count must match its four SQL placeholders"
print("PASS SELECT parameter bindings match all four ownership/lease placeholders")
update_start = storage_source.index("let changed = sqlx::query(\n                \"UPDATE agent_command SET state = 'dispatched'")
update_end = storage_source.index(".execute(&mut *tx)", update_start)
update_block = storage_source[update_start:update_end]
assert update_block.count(".bind(") == 10, "UPDATE bind count must match its ten SQL placeholders"
print("PASS UPDATE parameter bindings match all ten ownership/lease placeholders")

# Execute the same SQLite selection and row-claim predicates against a tiny
# relational fixture. This checks SQL syntax and the stale/current-fence result
# independently of the Rust integration test (which still needs cargo).
import sqlite3

conn = sqlite3.connect(":memory:")
conn.executescript("""
CREATE TABLE job(id BLOB PRIMARY KEY, fencing_token INTEGER NOT NULL, state TEXT NOT NULL, lease_expires_at INTEGER NOT NULL);
CREATE TABLE agent_command(
  id BLOB PRIMARY KEY, server_id BLOB NOT NULL, job_id BLOB NOT NULL,
  fencing_token INTEGER NOT NULL, state TEXT NOT NULL,
  delivery_lease_until INTEGER NOT NULL DEFAULT 0,
  dispatched_at INTEGER, delivery_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE server(
  id BLOB PRIMARY KEY, agent_instance_id TEXT NOT NULL,
  agent_instance_epoch INTEGER NOT NULL, agent_instance_lease_until INTEGER NOT NULL,
  status TEXT NOT NULL
);
""")
server_id = b"server-1"
instance_id = "agent-instance-1"
conn.execute("INSERT INTO server VALUES(?,?,?,?,?)", (server_id, instance_id, 7, 2000, "healthy"))
conn.execute("INSERT INTO job VALUES(?,?,?,?)", (b"job-1", 12, "running", 2000))
conn.execute("INSERT INTO agent_command VALUES(?,?,?,?,?,?,NULL,0)", (b"stale", server_id, b"job-1", 11, "pending", 0))
conn.execute("INSERT INTO agent_command VALUES(?,?,?,?,?,?,NULL,0)", (b"current", server_id, b"job-1", 12, "pending", 0))
selection_sql = (
    "SELECT c.id FROM agent_command c "
    "WHERE c.server_id = ? "
    "AND (c.state = 'pending' OR (c.state = 'dispatched' AND c.delivery_lease_until <= ?)) "
    "AND EXISTS (SELECT 1 FROM job j WHERE j.id = c.job_id "
    "AND j.fencing_token = c.fencing_token AND j.state IN ('running','inspecting') "
    "AND j.lease_expires_at > ?) "
    "ORDER BY c.created_at ASC LIMIT ?"
)
# The production query includes created_at ordering; supply the field in this
# focused fixture while preserving the exact predicate used by the adapter.
conn.execute("ALTER TABLE agent_command ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0")
selected = conn.execute(selection_sql, (server_id, 1000, 1000, 8)).fetchall()
assert selected == [(b"current",)], selected
claim_sql = (
    "UPDATE agent_command SET state = 'dispatched', dispatched_at = COALESCE(dispatched_at, ?), "
    "delivery_lease_until = ?, delivery_count = delivery_count + 1 "
    "WHERE id = ? AND server_id = ? "
    "AND (state = 'pending' OR (state = 'dispatched' AND delivery_lease_until <= ?)) "
    "AND EXISTS (SELECT 1 FROM job j WHERE j.id = agent_command.job_id "
    "AND j.fencing_token = agent_command.fencing_token AND j.state IN ('running','inspecting') "
    "AND j.lease_expires_at > ?) "
    "AND EXISTS (SELECT 1 FROM server WHERE id = ? AND agent_instance_id = ? "
    "AND agent_instance_epoch = ? AND agent_instance_lease_until > ? AND status = 'healthy')"
)
assert conn.execute(claim_sql, (1000, 1030, b"current", server_id, 1000, 1000, server_id, instance_id, 7, 1000)).rowcount == 1
assert conn.execute(claim_sql, (1000, 1030, b"stale", server_id, 1000, 1000, server_id, instance_id, 7, 1000)).rowcount == 0
assert conn.execute("SELECT state FROM agent_command WHERE id=?", (b"stale",)).fetchone() == ("pending",)
assert conn.execute("SELECT state FROM agent_command WHERE id=?", (b"current",)).fetchone() == ("dispatched",)
conn.execute("UPDATE job SET lease_expires_at=999 WHERE id=?", (b"job-1",))
expired_lease_id = b"lease-expired"
conn.execute("INSERT INTO agent_command VALUES(?,?,?,?,?,?,NULL,0,0)", (expired_lease_id, server_id, b"job-1", 12, "pending", 0))
expired_selection = conn.execute(selection_sql, (server_id, 1000, 1000, 8)).fetchall()
assert expired_selection == [], expired_selection
print("PASS SQLite execution: stale fence and expired lease remain inert; current-fence live-lease command dispatches")
