#!/usr/bin/env python3
"""Exercise P12 credential schema, rotation uniqueness and audit atomicity in SQLite.

The real Rust storage implementation is additionally source-checked by
verify-runtime-p12-static.py. This script does not claim to run SQLx code.
"""
from pathlib import Path
import sqlite3

ROOT = Path(__file__).resolve().parents[1]
migration = ROOT / "crates/sovereign-storage-sqlite/migrations/0040_cloud_credential.sql"
con = sqlite3.connect(":memory:", isolation_level=None)
con.execute("PRAGMA foreign_keys = ON")
con.executescript(migration.read_text())
con.execute("""CREATE TABLE audit_probe (
    id INTEGER PRIMARY KEY,
    event TEXT NOT NULL,
    provider TEXT NOT NULL,
    fingerprint TEXT
)""")

columns = {row[1]: row for row in con.execute("PRAGMA table_info(cloud_credential)")}
required = {"id", "provider", "account", "ciphertext", "fingerprint", "created_at", "rotated_at", "created_by"}
assert required.issubset(columns), f"schema missing columns: {required - set(columns)}"
assert columns["ciphertext"][2].upper() == "BLOB" and columns["ciphertext"][3] == 1

UPSERT = """INSERT INTO cloud_credential
(id, provider, account, ciphertext, fingerprint, created_at, rotated_at, created_by)
VALUES (?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT (provider, account) DO UPDATE SET
 ciphertext = excluded.ciphertext,
 fingerprint = excluded.fingerprint,
 rotated_at = excluded.rotated_at"""

# First write and matching audit are atomic.
con.execute("BEGIN")
con.execute(UPSERT, (b"id1", "hetzner", "", b"vault-ciphertext-1", "a1b2c3d4...1234", 100, None, "operator-a"))
con.execute("INSERT INTO audit_probe (event, provider, fingerprint) VALUES (?, ?, ?)", ("set", "hetzner", "a1b2c3d4...1234"))
con.commit()

# Rotation changes ciphertext/fingerprint but preserves identity and original creator.
con.execute("BEGIN")
con.execute(UPSERT, (b"id2", "hetzner", "", b"vault-ciphertext-2", "f1e2d3c4...5678", 200, 200, "operator-b"))
con.execute("INSERT INTO audit_probe (event, provider, fingerprint) VALUES (?, ?, ?)", ("rotate", "hetzner", "f1e2d3c4...5678"))
con.commit()
row = con.execute("SELECT id, ciphertext, fingerprint, created_at, rotated_at, created_by FROM cloud_credential WHERE provider='hetzner' AND account='' ").fetchone()
assert row == (b"id1", b"vault-ciphertext-2", "f1e2d3c4...5678", 100, 200, "operator-a"), row

# Unique provider/account prevents split-brain duplicate credentials.
try:
    con.execute(UPSERT.replace("ON CONFLICT (provider, account) DO UPDATE SET\n ciphertext = excluded.ciphertext,\n fingerprint = excluded.fingerprint,\n rotated_at = excluded.rotated_at", ""),
                (b"id3", "hetzner", "", b"dup", "dup", 300, None, "operator-c"))
except sqlite3.IntegrityError:
    pass
else:
    raise AssertionError("duplicate credential provider/account was accepted")

# Audit failure rolls back the credential mutation in the same transaction.
con.execute("BEGIN")
con.execute(UPSERT, (b"id4", "hetzner", "", b"must-rollback", "deadbeef...9999", 400, 400, "operator-d"))
try:
    con.execute("INSERT INTO audit_probe (id, event, provider) VALUES (1, 'duplicate-pk', 'hetzner')")
except sqlite3.IntegrityError:
    con.rollback()
else:
    con.commit()
    raise AssertionError("audit failure injection did not fail")
row = con.execute("SELECT ciphertext, fingerprint FROM cloud_credential WHERE provider='hetzner' AND account='' ").fetchone()
assert row == (b"vault-ciphertext-2", "f1e2d3c4...5678"), row

# Audited clear: deletion and its audit record commit together.
con.execute("BEGIN")
cur = con.execute("DELETE FROM cloud_credential WHERE provider=? AND account=?", ("hetzner", ""))
assert cur.rowcount == 1
con.execute("INSERT INTO audit_probe (event, provider, fingerprint) VALUES (?, ?, ?)", ("clear", "hetzner", None))
con.commit()
assert con.execute("SELECT COUNT(*) FROM cloud_credential").fetchone()[0] == 0
assert con.execute("SELECT COUNT(*) FROM audit_probe WHERE provider='hetzner'").fetchone()[0] == 3

print("PASS P12 SQLite migration schema")
print("PASS unique provider/account invariant")
print("PASS upsert rotation preserves credential identity and creator")
print("PASS credential mutation rolls back with audit failure")
print("PASS audited clear removes row and records event")
print("PASS 5 P12 SQLite exercises")
