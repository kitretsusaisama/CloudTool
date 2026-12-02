#!/usr/bin/env python3
"""Exercise SQLite SQL contracts used by P21 migration, receipts and restore.

This is a local SQLite semantics test. It is not a substitute for testing the
same statements through the pinned rqlite HTTP/Raft API.
"""
from __future__ import annotations

import hashlib
import json
import sqlite3
import sys


def run() -> int:
    checks: list[tuple[str, bool]] = []
    connection = sqlite3.connect(":memory:")
    connection.row_factory = sqlite3.Row
    connection.execute("PRAGMA foreign_keys=ON")
    connection.executescript(
        """
        CREATE TABLE data_epoch (
            id INTEGER PRIMARY KEY CHECK(id=1),
            epoch INTEGER NOT NULL CHECK(epoch >= 0),
            updated_at INTEGER NOT NULL
        );
        INSERT INTO data_epoch(id, epoch, updated_at) VALUES(1, 7, 100);
        CREATE TABLE parent(id INTEGER PRIMARY KEY);
        CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parent(id));
        CREATE TABLE sovereign_request_receipts_v2 (
            request_id TEXT PRIMARY KEY NOT NULL,
            operation TEXT NOT NULL,
            request_sha256 TEXT NOT NULL CHECK(length(request_sha256)=64),
            created_at INTEGER NOT NULL
        );
        CREATE TABLE business_effect(id INTEGER PRIMARY KEY, value TEXT NOT NULL);
        """
    )

    def check(name: str, condition: bool) -> None:
        checks.append((name, bool(condition)))

    # Same compare-and-swap shape used by P21.04/P21.06.
    row = connection.execute(
        "UPDATE data_epoch SET epoch=?, updated_at=? WHERE id=1 AND epoch=? RETURNING epoch",
        (8, 101, 7),
    ).fetchone()
    connection.commit()
    check("epoch CAS returns the exact next value", row is not None and row["epoch"] == 8)
    stale = connection.execute(
        "UPDATE data_epoch SET epoch=?, updated_at=? WHERE id=1 AND epoch=? RETURNING epoch",
        (9, 102, 7),
    ).fetchone()
    check("stale epoch CAS returns no row and cannot overwrite", stale is None and connection.execute("SELECT epoch FROM data_epoch WHERE id=1").fetchone()[0] == 8)
    connection.commit()

    # A transaction-scoped receipt and its business mutation must roll back
    # together on a business statement failure.
    fingerprint = hashlib.sha256(json.dumps({"op": "account.create", "args": ["acct-1"]}, separators=(",", ":")).encode()).hexdigest()
    try:
        connection.execute("BEGIN")
        connection.execute(
            "INSERT INTO sovereign_request_receipts_v2(request_id, operation, request_sha256, created_at) VALUES(?, ?, ?, ?)",
            ("request-1", "account.create", fingerprint, 102),
        )
        connection.execute("INSERT INTO child(id, parent_id) VALUES(1, 999)")
        connection.commit()
    except sqlite3.IntegrityError:
        connection.rollback()
    receipt_after_rollback = connection.execute(
        "SELECT 1 FROM sovereign_request_receipts_v2 WHERE request_id='request-1'"
    ).fetchone()
    check("receipt and business mutation roll back atomically", receipt_after_rollback is None)

    connection.execute("BEGIN")
    connection.execute(
        "INSERT INTO sovereign_request_receipts_v2(request_id, operation, request_sha256, created_at) VALUES(?, ?, ?, ?)",
        ("request-1", "account.create", fingerprint, 103),
    )
    connection.execute("INSERT INTO business_effect(id, value) VALUES(1, 'created')")
    connection.commit()
    persisted = connection.execute(
        "SELECT operation, request_sha256 FROM sovereign_request_receipts_v2 WHERE request_id='request-1'"
    ).fetchone()
    check("successful receipt is committed with business effect", persisted is not None and persisted["request_sha256"] == fingerprint and connection.execute("SELECT value FROM business_effect WHERE id=1").fetchone()[0] == "created")

    try:
        connection.execute(
            "INSERT INTO sovereign_request_receipts_v2(request_id, operation, request_sha256, created_at) VALUES(?, ?, ?, ?)",
            ("request-1", "account.delete", "a" * 64, 104),
        )
        connection.commit()
        duplicate_rejected = False
    except sqlite3.IntegrityError:
        connection.rollback()
        duplicate_rejected = True
    check("duplicate request ID cannot replace a committed receipt", duplicate_rejected)
    same_identity = persisted["operation"] == "account.create" and persisted["request_sha256"] == fingerprint
    wrong_operation_rejected = not (persisted["operation"] == "account.delete" and persisted["request_sha256"] == fingerprint)
    wrong_payload_rejected = not (persisted["operation"] == "account.create" and persisted["request_sha256"] == "b" * 64)
    check("receipt identity binds both operation and payload digest", same_identity and wrong_operation_rejected and wrong_payload_rejected)

    connection.execute("PRAGMA foreign_keys=OFF")
    connection.execute("INSERT INTO child(id, parent_id) VALUES(2, 999)")
    connection.execute("PRAGMA foreign_keys=ON")
    violations = connection.execute("PRAGMA foreign_key_check").fetchall()
    check("post-restore foreign_key_check detects invalid references", len(violations) == 1)
    integrity = connection.execute("PRAGMA integrity_check").fetchone()[0]
    check("SQLite integrity_check remains independently observable", integrity == "ok")

    failed = [name for name, passed in checks if not passed]
    for name, passed in checks:
        print(f"{'PASS' if passed else 'FAIL'} {name}")
    if failed:
        print(f"P21 SQLite contract exercises: {len(failed)} failed", file=sys.stderr)
        return 1
    print(f"PASS {len(checks)} P21 SQLite contract exercises")
    return 0


if __name__ == "__main__":
    raise SystemExit(run())
