#!/usr/bin/env python3
"""P11.28b durable remote-proxy journal source and SQLite invariants.

This verifier executes migration 0054 against SQLite and checks the Rust
adapter/port source contracts. It is not Rust compilation or live proxy proof.
"""
from pathlib import Path
import hashlib
import sqlite3
import sys

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "crates/sovereign-core/src/ports/remote_proxy.rs"
PORTS = ROOT / "crates/sovereign-core/src/ports/mod.rs"
PROXY = ROOT / "crates/sovereign-core/src/ports/proxy.rs"
STORAGE_LIB = ROOT / "crates/sovereign-storage-sqlite/src/lib.rs"
STORAGE = ROOT / "crates/sovereign-storage-sqlite/src/remote_proxy_journal.rs"
MIGRATION = ROOT / "crates/sovereign-storage-sqlite/migrations/0054_remote_proxy_operation_journal.sql"
CHANGELOG = ROOT / "CHANGELOG.md"
DOC = ROOT / "docs/runtime/P11-28b-durable-proxy-journal.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"

checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

def expect_abort(db: sqlite3.Connection, sql: str, params: tuple = ()) -> bool:
    try:
        db.execute(sql, params)
        return False
    except sqlite3.DatabaseError:
        return True

for file in (CORE, PORTS, PROXY, STORAGE_LIB, STORAGE, MIGRATION, CHANGELOG, DOC, PLAN):
    check(f"required source exists: {file.relative_to(ROOT)}", file.is_file())

if not all(file.is_file() for file in (CORE, PORTS, PROXY, STORAGE_LIB, STORAGE, MIGRATION)):
    print("FAIL required P11.28b source is missing")
    sys.exit(1)

core = CORE.read_text()
ports = PORTS.read_text()
proxy = PROXY.read_text()
storage_lib = STORAGE_LIB.read_text()
storage = STORAGE.read_text()
migration = MIGRATION.read_text()

# Typed protocol and security of persisted request decoding.
check("persisted transaction uses a private validating DTO, not public RemoteUpstream deserialization", all(token in core for token in (
    "impl<'de> Deserialize<'de> for RemoteProxyTransaction",
    "struct UpstreamWire", "struct CandidateWire", "transaction.validate().map_err(serde::de::Error::custom)",
)))
check("RemoteUpstream remains intentionally non-deserializable", "pub struct RemoteUpstream" in proxy and "serde::Deserialize" not in proxy.split("pub struct RemoteUpstream", 1)[0][-150:])
check("journal defines intent plus all receipt lifecycle states", all(token in core for token in (
    "pub enum RemoteProxyJournalPhase", "Intent,", "Prepared,", "Committed,", "Restored,", "NeedsOperator,",
)))
check("journal port exposes begin, fenced claim, prepare persist, finish and recovery scan", all(token in core for token in (
    "async fn begin_remote_proxy_operation", "async fn claim_remote_proxy_operation",
    "async fn persist_remote_proxy_prepared", "async fn finish_remote_proxy_operation",
    "async fn list_recoverable_remote_proxy_operations",
)))
check("SQLite adapter implements the journal port", "impl RemoteProxyJournalPort for SqliteState" in storage_lib and "mod remote_proxy_journal;" in storage_lib)
check("storage validates request digest and receipt transitions on read", all(token in storage for token in (
    "transaction.request_sha256()? != request_sha256", "stored_server != transaction.server_id().as_uuid()",
    "stored_app != transaction.app_id().as_uuid()", "stored_deployment != transaction.deployment_id().as_uuid()",
    "prepared.validate_for(&transaction)", "latest.validate_transition_from_prepared(&transaction, prepared)",
)))
check("prepare requires exact snapshot ID and matching snapshot digest", all(token in storage for token in (
    "snapshot_id.is_nil()", "snapshot_sha256 != receipt.previous_config_sha256",
)))
check("leases have bounded duration and monotonically increasing fence", all(token in storage for token in (
    "MIN_LEASE_SECONDS: u32 = 5", "MAX_LEASE_SECONDS: u32 = 300",
    "lease_fence = lease_fence + CASE", "lease_owner=? AND lease_fence=? AND lease_expires_at>?",
)))
check("completion is CAS-fenced to the active lease", "phase='prepared'" in storage and "lease_owner=? AND lease_fence=? AND lease_expires_at>?" in storage)
check("recovery lists only intent and prepared; operator hold is excluded", "WHERE phase IN ('intent','prepared')" in storage)
check("SQL journal binds immutable identities and request payload", all(token in migration for token in (
    "request_sha256", "transaction_json", "remote_proxy_operation_identity_immutable",
    "deployment_fence", "expected_previous_generation", "UNIQUE (server_id, host, generation)",
)))
check("SQL journal permits one open operation per server and hostname", "uq_remote_proxy_one_open_host_operation" in migration and "WHERE phase IN ('intent','prepared','needs_operator')" in migration)
check("SQL journal enforces legal transitions and immutable rollback evidence", all(token in migration for token in (
    "remote_proxy_operation_transition_guard", "remote_proxy_operation_snapshot_immutable",
    "remote_proxy_operation_receipt_update_guard", "remote_proxy_operation_terminal_lease_guard",
)))
check("SQL journal stores append-only phase and lease evidence events", all(token in migration for token in (
    "remote_proxy_operation_event", "remote_proxy_operation_event_no_update",
    "remote_proxy_operation_event_no_delete", "remote_proxy_operation_event_transition",
    "remote_proxy_operation_lease_event", "lease_claimed", "lease_released",
)))
check("Rust regression tests cover persisted transaction roundtrip and tampering", "persisted_transaction_roundtrips_through_validating_private_wire_dto" in core)

# Execute schema-level invariants using SQLite itself.
db = sqlite3.connect(":memory:")
db.execute("PRAGMA foreign_keys=ON")
db.executescript(migration)
check("migration creates journal and event table", db.execute("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('remote_proxy_operation','remote_proxy_operation_event')").fetchone()[0] == 2)

server = b"S" * 16
app = b"A" * 16
deployment = b"D" * 16
operation = b"O" * 16
owner = b"W" * 16
owner2 = b"V" * 16
snapshot = b"P" * 16
request_digest = "a" * 64
prepared_digest = "b" * 64
snapshot_digest = "c" * 64
intent_json = '{"schema_version":1}'
prepared_json = '{"phase":"prepared"}'
committed_json = '{"phase":"committed"}'

insert = """INSERT INTO remote_proxy_operation(
 operation_id,server_id,app_id,deployment_id,deployment_fence,engine,host,
 generation,expected_previous_generation,request_sha256,transaction_json,phase,created_at,updated_at
) VALUES(?,?,?,?,?,?,?,?,?,?,?,'intent',100,100)"""
db.execute(insert, (operation,server,app,deployment,1,"caddy","app.example.com",1,0,request_digest,intent_json))
check("insert persists intent event before any prepare state", db.execute("SELECT event_kind,to_phase,evidence_sha256 FROM remote_proxy_operation_event WHERE operation_id=?",(operation,)).fetchone() == ("intent_recorded","intent", request_digest))

# Claim operation and validate lease fencing metadata.
db.execute("UPDATE remote_proxy_operation SET lease_owner=?,lease_fence=lease_fence+1,lease_expires_at=200,updated_at=101 WHERE operation_id=? AND phase='intent' AND lease_owner IS NULL", (owner,operation))
check("first journal lease starts at fence 1", db.execute("SELECT lease_fence,lease_owner,lease_expires_at FROM remote_proxy_operation WHERE operation_id=?",(operation,)).fetchone() == (1,owner,200))
check("prepared rows require a live-owner lease tuple and terminal rows clear it", "phase != 'prepared' OR lease_owner IS NOT NULL" in migration and "phase NOT IN ('committed','restored','needs_operator') OR lease_owner IS NULL" in migration)
# Same-owner renewal preserves the fence; a competing owner cannot steal a live lease.
db.execute("UPDATE remote_proxy_operation SET lease_fence=lease_fence+CASE WHEN lease_owner=? AND lease_expires_at>150 THEN 0 ELSE 1 END,lease_owner=?,lease_expires_at=250,updated_at=150 WHERE operation_id=? AND (lease_owner IS NULL OR lease_expires_at<=150 OR lease_owner=?)", (owner,owner,operation,owner))
check("same-owner lease renewal retains fence 1", db.execute("SELECT lease_fence,lease_expires_at FROM remote_proxy_operation WHERE operation_id=?",(operation,)).fetchone() == (1,250))
blocked_claim = db.execute("UPDATE remote_proxy_operation SET lease_fence=lease_fence+1,lease_owner=?,lease_expires_at=300 WHERE operation_id=? AND (lease_owner IS NULL OR lease_expires_at<=200 OR lease_owner=?)", (owner2,operation,owner2)).rowcount
check("different owner cannot steal an unexpired lease", blocked_claim == 0)
db.execute("UPDATE remote_proxy_operation SET lease_fence=lease_fence+CASE WHEN lease_owner=? AND lease_expires_at>251 THEN 0 ELSE 1 END,lease_owner=?,lease_expires_at=351,updated_at=251 WHERE operation_id=? AND (lease_owner IS NULL OR lease_expires_at<=251 OR lease_owner=?)", (owner2,owner2,operation,owner2))
check("expired lease takeover increments fence to 2", db.execute("SELECT lease_fence,lease_owner FROM remote_proxy_operation WHERE operation_id=?",(operation,)).fetchone() == (2,owner2))
rows = db.execute("UPDATE remote_proxy_operation SET phase='prepared',prepared_receipt_json=?,latest_receipt_json=?,latest_receipt_sha256=?,snapshot_id=?,snapshot_sha256=?,updated_at=252 WHERE operation_id=? AND phase='intent' AND lease_owner=? AND lease_fence=2 AND lease_expires_at>251", (prepared_json,prepared_json,prepared_digest,snapshot,snapshot_digest,operation,owner2)).rowcount
check("valid prepared receipt and snapshot transition succeeds", rows == 1)
check("prepared phase event is append-only and evidence-bound", db.execute("SELECT from_phase,to_phase,evidence_sha256 FROM remote_proxy_operation_event WHERE operation_id=? AND event_kind='prepared'",(operation,)).fetchone() == ("intent","prepared",prepared_digest))

check("rollback snapshot cannot be substituted", expect_abort(db, "UPDATE remote_proxy_operation SET snapshot_sha256=? WHERE operation_id=?", ("d"*64,operation)))
check("prepared receipt cannot be substituted", expect_abort(db, "UPDATE remote_proxy_operation SET prepared_receipt_json=? WHERE operation_id=?", ('{"phase":"evil"}',operation)))
check("legal prepared-to-terminal commit transition succeeds", not expect_abort(db, "UPDATE remote_proxy_operation SET phase='committed',latest_receipt_json=?,latest_receipt_sha256=?,lease_owner=NULL,lease_expires_at=NULL,updated_at=253 WHERE operation_id=? AND phase='prepared'", (committed_json,"e"*64,operation)))
check("terminal phase cannot be reopened", expect_abort(db, "UPDATE remote_proxy_operation SET phase='prepared' WHERE operation_id=?", (operation,)))
check("terminal operation cannot be leased again", expect_abort(db, "UPDATE remote_proxy_operation SET lease_owner=?,lease_fence=lease_fence+1,lease_expires_at=300 WHERE operation_id=?", (owner,operation)))
check("operation identity cannot be rewritten", expect_abort(db, "UPDATE remote_proxy_operation SET request_sha256=? WHERE operation_id=?", ("f"*64,operation)))
check("operation events reject update and delete", expect_abort(db, "UPDATE remote_proxy_operation_event SET evidence_sha256=? WHERE operation_id=?", ("f"*64,operation)) and expect_abort(db, "DELETE FROM remote_proxy_operation_event WHERE operation_id=?", (operation,)))
check("lease claims and releases are separately journaled", db.execute("SELECT COUNT(*) FROM remote_proxy_operation_event WHERE operation_id=? AND event_kind IN ('lease_claimed','lease_released')", (operation,)).fetchone()[0] == 4)
check("phase events record intent, prepare and commit in order", db.execute("SELECT group_concat(to_phase,',') FROM (SELECT to_phase FROM remote_proxy_operation_event WHERE operation_id=? AND event_kind IN ('intent_recorded','prepared','committed') ORDER BY event_id)",(operation,)).fetchone()[0] == "intent,prepared,committed")

# A terminal operation releases the host slot; a second operation may claim
# the next generation. An unresolved/NeedsOperator operation blocks it.
operation2 = b"2" * 16
insert2 = """INSERT INTO remote_proxy_operation(
 operation_id,server_id,app_id,deployment_id,deployment_fence,engine,host,
 generation,expected_previous_generation,request_sha256,transaction_json,phase,created_at,updated_at
) VALUES(?,?,?,?,?,?,?,?,?,?,?,'intent',110,110)"""
db.execute(insert2, (operation2,server,app,deployment,2,"caddy","app.example.com",2,1,"1"*64,intent_json))
operation3 = b"3" * 16
check("one unresolved operation per hostname blocks a concurrent writer", expect_abort(db, insert2, (operation3,server,app,deployment,3,"caddy","app.example.com",3,2,"2"*64,intent_json)))
check("completed operation permits next generation intent", db.execute("SELECT COUNT(*) FROM remote_proxy_operation WHERE server_id=? AND host=? AND phase='intent'", (server,"app.example.com")).fetchone()[0] == 1)

# Need-operator is deliberately a locked state: force a prepared operation
# and transition to the operator hold, then test the partial unique index.
other_server = b"X" * 16
operation4 = b"4" * 16
op4args = (operation4,other_server,app,deployment,3,"nginx","hold.example.com",1,0,"3"*64,intent_json)
db.execute(insert, op4args)
db.execute("UPDATE remote_proxy_operation SET lease_owner=?,lease_fence=1,lease_expires_at=300,updated_at=111 WHERE operation_id=?", (owner,operation4))
snapshot4 = b"Q" * 16
db.execute("UPDATE remote_proxy_operation SET phase='prepared',prepared_receipt_json=?,latest_receipt_json=?,latest_receipt_sha256=?,snapshot_id=?,snapshot_sha256=?,updated_at=112 WHERE operation_id=?", (prepared_json,prepared_json,prepared_digest,snapshot4,snapshot_digest,operation4))
prepared_recovery = [row[0] for row in db.execute("SELECT operation_id FROM remote_proxy_operation WHERE phase IN ('intent','prepared') ORDER BY updated_at,operation_id")]
check("recovery enumeration includes prepared operations", operation4 in prepared_recovery)
db.execute("UPDATE remote_proxy_operation SET phase='needs_operator',latest_receipt_json=?,latest_receipt_sha256=?,lease_owner=NULL,lease_expires_at=NULL,updated_at=113 WHERE operation_id=?", ('{"phase":"needs_operator"}',"4"*64,operation4))
check("NeedsOperator is excluded from automated recovery", db.execute("SELECT COUNT(*) FROM remote_proxy_operation WHERE operation_id=? AND phase IN ('intent','prepared')", (operation4,)).fetchone()[0] == 0)
check("NeedsOperator retains hostname ownership", expect_abort(db, insert, (b"5"*16,other_server,app,deployment,3,"nginx","hold.example.com",2,1,"5"*64,intent_json)))
# Snapshot IDs are single-operation capabilities, not aliases.
db.execute("UPDATE remote_proxy_operation SET lease_owner=?,lease_fence=1,lease_expires_at=400 WHERE operation_id=?", (owner,operation2))
check("snapshot UUID cannot be reused by another operation", expect_abort(db, "UPDATE remote_proxy_operation SET phase='prepared',prepared_receipt_json=?,latest_receipt_json=?,latest_receipt_sha256=?,snapshot_id=?,snapshot_sha256=? WHERE operation_id=?", (prepared_json,prepared_json,prepared_digest,snapshot4,snapshot_digest,operation2)))
recoverable_ids = [row[0] for row in db.execute("SELECT operation_id FROM remote_proxy_operation WHERE phase IN ('intent','prepared') ORDER BY updated_at,operation_id")]
check("recovery enumeration excludes committed and operator-held host operations", recoverable_ids == [operation2])

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks)-len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
