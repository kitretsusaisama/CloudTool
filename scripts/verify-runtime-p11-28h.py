#!/usr/bin/env python3
"""P11.28h source and executable SQLite contract verifier.

This verifies registry SQL behavior and implementation contracts. It does not
replace Rust compilation, Rust unit tests, TLS, KMS/SecretsPort, or Linux runtime
qualification.
"""
from pathlib import Path
import json
import sqlite3
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
KEY_STORE = ROOT / "crates/sovereign-proxy-activation-server/src/key_store.rs"
PEER_RESOLVER = ROOT / "crates/sovereign-proxy-activation-server/src/peer_identity.rs"
ACTIVATION_SERVER = ROOT / "crates/sovereign-proxy-activation-server/src/lib.rs"
SERVER_CARGO = ROOT / "crates/sovereign-proxy-activation-server/Cargo.toml"
CORE_ACTIVATION = ROOT / "crates/sovereign-core/src/ports/remote_proxy_activation.rs"
CORE_PEER = ROOT / "crates/sovereign-core/src/ports/remote_proxy_peer_identity.rs"
CORE_PORTS = ROOT / "crates/sovereign-core/src/ports/mod.rs"
STORAGE = ROOT / "crates/sovereign-storage-sqlite/src/remote_proxy_peer_identity.rs"
STORAGE_LIB = ROOT / "crates/sovereign-storage-sqlite/src/lib.rs"
MIGRATION = ROOT / "crates/sovereign-storage-sqlite/migrations/0056_remote_proxy_peer_certificate_registry.sql"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
DOC = ROOT / "docs/runtime/P11-28h-peer-identity-and-key-lifecycle.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

paths = [KEY_STORE, PEER_RESOLVER, ACTIVATION_SERVER, SERVER_CARGO, CORE_ACTIVATION, CORE_PEER,
         CORE_PORTS, STORAGE, STORAGE_LIB, MIGRATION, RUNNER, DOC, PLAN, CHANGELOG]
checks: list[tuple[str, bool]] = []
def check(label: str, passed: bool) -> None:
    checks.append((label, bool(passed)))

for path in paths:
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not all(path.is_file() for path in paths):
    print("FAIL required P11.28h artifact missing")
    for label, passed in checks:
        print(("PASS " if passed else "FAIL ") + label)
    sys.exit(1)

key_store = KEY_STORE.read_text()
resolver = PEER_RESOLVER.read_text()
server = ACTIVATION_SERVER.read_text()
manifest = tomllib.loads(SERVER_CARGO.read_text())
core_activation = CORE_ACTIVATION.read_text()
core_peer = CORE_PEER.read_text()
core_ports = CORE_PORTS.read_text()
storage = STORAGE.read_text()
storage_lib = STORAGE_LIB.read_text()
migration = MIGRATION.read_text()
runner = RUNNER.read_text()
doc = DOC.read_text().lower()
plan = PLAN.read_text()
changelog = CHANGELOG.read_text()

# Core peer identity and key-provider contracts.
check("core peer certificate record binds host, fingerprint, trust generation, validity and revocation",
      all(token in core_peer for token in ("server_id: ServerId", "certificate_sha256: String", "trust_generation: u64",
      "not_before_unix: i64", "not_after_unix: i64", "revoked_at_unix: Option<i64>", "expected_spiffe_id", "validate_for")))
check("core peer certificate validation requires lowercase SHA-256, exact generation and live time window",
      all(token in core_peer for token in ("self.certificate_sha256 != certificate_sha256", "self.trust_generation != trust_generation",
      "now_unix < self.not_before_unix", "now_unix >= self.not_after_unix", "self.revoked_at_unix.is_some()")))
check("core exports registry and activation key-provider ports", all(token in core_ports for token in (
      "RemoteProxyPeerCertificateRegistryPort", "RemoteProxyPeerCertificateRecord",
      "RemoteProxyActivationKeyMaterial", "RemoteProxyActivationKeyProviderPort")))
check("key IDs are part of the authenticated HMAC signing frame", all(token in core_activation for token in (
      "struct SigningFrame", "key_id: &'a str", "key_id: key.key_id()", "key_id: &envelope.key_id",
      "pub key_id: String", "key_by_id(&envelope.key_id, now_unix)")))
check("key material can be transferred only in zeroizing buffers and Debug redacts bytes", all(token in core_activation for token in (
      "Zeroizing<[u8; 32]>", "from_zeroizing", '"[REDACTED]"', '"[PROTECTED KEY PROVIDER]"')))
check("static key provider is explicitly test/compatibility-only", "intended for tests" in core_activation and "with_key_provider" in core_activation)

# SQLite certificate registry and actual migration semantics.
check("storage adapter enforces healthy-host enrollment and current healthy-state reads", all(token in storage for token in (
      "server_status != ServerStatus::Healthy.to_string()", "proxy certificates may only be enrolled for healthy hosts",
      "server_status != \"healthy\"", "get_remote_proxy_peer_certificate")))
check("enrollment/revocation writes are atomic and audited", all(token in storage for token in (
      "self.pool().begin()", "append_audit(", "kind::PROXY_PEER_CERT_ENROLL", "kind::PROXY_PEER_CERT_REVOKE",
      "ON CONFLICT(certificate_sha256) DO NOTHING", "SET revoked_at=?")))
check("storage module and migration SQL are wired into SqliteState", all(token in storage_lib for token in (
      "mod remote_proxy_peer_identity;", "0056_remote_proxy_peer_certificate_registry.sql",
      "REMOTE_PROXY_PEER_CERTIFICATE_REGISTRY_SQL")))
check("migration has fingerprint format, server FK, positive generation and validity constraints", all(token in migration for token in (
      "certificate_sha256 TEXT PRIMARY KEY", "length(certificate_sha256) = 64", "NOT GLOB '*[^0-9a-f]*'",
      "REFERENCES server(id) ON DELETE RESTRICT", "trust_generation INTEGER NOT NULL CHECK (trust_generation > 0)",
      "not_after INTEGER NOT NULL CHECK (not_after > not_before)")))
check("migration immutably binds certificate and makes revocation one-way", all(token in migration for token in (
      "remote_proxy_peer_certificate_identity_immutable", "remote_proxy_peer_certificate_revoke_once",
      "remote_proxy_peer_certificate_no_delete", "remote_proxy_peer_certificate_insert_unrevoked")))

# Execute migration 0056 against SQLite, including trigger behavior.
try:
    db = sqlite3.connect(":memory:")
    db.execute("PRAGMA foreign_keys=ON")
    db.execute("CREATE TABLE server(id BLOB PRIMARY KEY CHECK(length(id)=16), status TEXT NOT NULL)")
    host_a = bytes.fromhex("00000000000000000000000000000001")
    host_b = bytes.fromhex("00000000000000000000000000000002")
    db.execute("INSERT INTO server(id,status) VALUES(?,?)", (host_a, "healthy"))
    db.execute("INSERT INTO server(id,status) VALUES(?,?)", (host_b, "healthy"))
    db.executescript(migration)
    good = "a" * 64
    db.execute("INSERT INTO remote_proxy_peer_certificate VALUES(?,?,?,?,?,?,NULL)", (good, host_a, 5, 100, 500, 90))
    check("SQLite migration executes and accepts valid enrolled certificate", db.execute(
        "SELECT count(*) FROM remote_proxy_peer_certificate WHERE certificate_sha256=? AND trust_generation=5", (good,)).fetchone()[0] == 1)
    immutable_rejected = False
    try:
        db.execute("UPDATE remote_proxy_peer_certificate SET server_id=? WHERE certificate_sha256=?", (host_b, good))
    except sqlite3.IntegrityError:
        immutable_rejected = True
    check("SQLite trigger rejects certificate host reassignment", immutable_rejected)
    revoked_insert_rejected = False
    try:
        db.execute("INSERT INTO remote_proxy_peer_certificate VALUES(?,?,?,?,?,?,?)", ("b" * 64, host_a, 5, 100, 500, 90, 100))
    except sqlite3.IntegrityError:
        revoked_insert_rejected = True
    check("SQLite trigger rejects directly inserting an already-revoked enrollment", revoked_insert_rejected)
    db.execute("UPDATE remote_proxy_peer_certificate SET revoked_at=120 WHERE certificate_sha256=?", (good,))
    revoke_once = False
    try:
        db.execute("UPDATE remote_proxy_peer_certificate SET revoked_at=130 WHERE certificate_sha256=?", (good,))
    except sqlite3.IntegrityError:
        revoke_once = True
    check("SQLite trigger permits first revocation and rejects second mutation", revoke_once)
    delete_rejected = False
    try:
        db.execute("DELETE FROM remote_proxy_peer_certificate WHERE certificate_sha256=?", (good,))
    except sqlite3.IntegrityError:
        delete_rejected = True
    check("SQLite trigger rejects enrollment deletion", delete_rejected)
    bad_fingerprint_rejected = False
    try:
        db.execute("INSERT INTO remote_proxy_peer_certificate VALUES(?,?,?,?,?,?,NULL)", ("G" * 64, host_a, 5, 100, 500, 90))
    except sqlite3.IntegrityError:
        bad_fingerprint_rejected = True
    check("SQLite table constraint rejects uppercase/non-hex fingerprint", bad_fingerprint_rejected)
    bad_fk_rejected = False
    try:
        db.execute("INSERT INTO remote_proxy_peer_certificate VALUES(?,?,?,?,?,?,NULL)", ("c" * 64, bytes.fromhex("00000000000000000000000000000003"), 5, 100, 500, 90))
    except sqlite3.IntegrityError:
        bad_fk_rejected = True
    check("SQLite foreign key rejects unregistered server identity", bad_fk_rejected)
    db.close()
except Exception as exc:  # A verifier exception is a test failure, not a skipped test.
    check(f"SQLite migration execution ({type(exc).__name__})", False)

# Bounded DER URI SAN extraction and registry resolution.
check("resolver recomputes leaf SHA-256 and queries exact fingerprint on every new connection", all(token in resolver for token in (
      "Sha256::digest(leaf)", "get_remote_proxy_peer_certificate(&computed_fingerprint)", "record.validate_for(&computed_fingerprint, trust_generation, now_unix)")))
check("resolver extracts exactly one proxy SPIFFE URI SAN and compares exact enrolled host identity", all(token in resolver for token in (
      "extract_single_uri_san(leaf)", "spiffe://sovereign/proxy/", "let expected_spiffe_id = record.expected_spiffe_id()",
      "uri_san != expected_spiffe_id")))
check("DER parser bounds bytes, fields, extension count and rejects non-minimal lengths", all(token in resolver for token in (
      "MAX_LEAF_DER_BYTES", "MAX_CERT_CHAIN_BYTES", "MAX_TBS_FIELDS", "MAX_EXTENSIONS",
      "count > 4", "input[2] == 0", "length < 128", "DuplicateSan", "AmbiguousUri")))
check("resolver tests cover SAN uniqueness, fingerprint, trust generation, host mismatch and revocation", all(token in resolver for token in (
      "accepts_exactly_one_uri_san", "rejects_multiple_uri_sans", "rejects_missing_san",
      "rejects_trailing_bytes_and_non_minimal_der_lengths", "registry_resolver_binds_der_fingerprint_spiffe_and_generation",
      "registry_resolver_rejects_revoked_or_wrong_spiffe_certificate")))
check("listener requires resolver and trust generation for every fresh connection", all(token in server for token in (
      "RemoteProxyMtlsPeerIdentityPort", "verify_peer_identity(", "active_tls.trust_generation", "leaf_fingerprint")))

# Protected keyring lifecycle and filesystem hardening.
check("keyring schema v2 stores active, overlap keys and append-only bounded tombstones", all(token in key_store for token in (
      "KEYRING_SCHEMA_VERSION: u16 = 2", "MAX_PREVIOUS_KEYS: usize = 7", "MAX_USED_KEY_IDS: usize = 512",
      "used_key_ids: Vec<String>", "ring.used_key_ids.push(key_id.to_owned())", "ring.generation != ring.used_key_ids.len() as u64")))
check("key ID cannot be recycled after old material expires", all(token in key_store for token in (
      "ring.used_key_ids.iter().any(|used| used == key_id)", "retired_key_ids_remain_tombstoned_after_overlap_expires")))
check("rotation overlap covers maximum TTL plus skew and has a hard ceiling", all(token in key_store for token in (
      "MIN_ROTATION_OVERLAP_SECS: i64 = 150", "MAX_ROTATION_OVERLAP_SECS: i64 = 600",
      "previous_accept_for_secs", "now_unix < entry.accept_until_unix")))
check("key material is decrypted into a zeroizing buffer and passed without an unprotected retained copy", all(token in key_store for token in (
      "Zeroizing::new(self.secrets.decrypt", "let mut key = Zeroizing::new([0u8; 32])", "from_zeroizing")))
check("keyring uses injected SecretsPort rather than a local plaintext/master key", "Arc<dyn SecretsPort>" in key_store and "self.secrets.encrypt(key)" in key_store and "self.secrets.decrypt(&ciphertext)" in key_store)
check("keyring directory traversal and keyring/lock operations use pinned descriptors and no-follow openat", all(token in key_store for token in (
      "open_private_root", "libc::openat", "libc::O_DIRECTORY", "libc::O_NOFOLLOW",
      "open_keyring_read", "openat_file(", "&self.root", "renameat(self.root.as_raw_fd()", "unlinkat(self.root.as_raw_fd()")))
check("keyring writes are bounded, locked and durably atomically published", all(token in key_store for token in (
      "LOCK_TIMEOUT", "libc::flock", "LOCK_EX | libc::LOCK_NB", "file.sync_all()?", "self.root.sync_all()?",
      "libc::renameat", "verify_private_file(&readback)")))
check("keyring owner, exact directory/file modes, hard links and lock inode are validated", all(token in key_store for token in (
      "DIRECTORY_MODE: u32 = 0o700", "FILE_MODE: u32 = 0o600", "metadata.nlink() != 1",
      "metadata.uid() != unsafe { libc::geteuid() }", "held_metadata.ino() != named_metadata.ino()", "mode() & 0o7777")))
check("keyring tests cover encryption, rotation overlap, tombstones, IDs, symlink and permissions", all(token in key_store for token in (
      "initialize_and_load_are_encrypted_and_zeroizing", "rotation_accepts_previous_key_only_inside_overlap",
      "rotation_rejects_reused_ids_and_unbounded_history", "retired_key_ids_remain_tombstoned_after_overlap_expires",
      "keyring_refuses_symlink_and_unsafe_parent_permissions", "parent_mode_is_rechecked_before_every_read")))
check("server crate declares direct libc, zeroize and tempfile dependencies", all(name in manifest["dependencies"] for name in ("libc", "zeroize")) and "tempfile" in manifest["dev-dependencies"])

# Build/document wiring and clear qualification limits.
check("P11 runner executes and py-compiles 28h focused verifier", "verify-runtime-p11-28h.py" in runner and "verify-runtime-p11-28h.py" in runner[runner.index("python3 -m py_compile"):])
check("completion plan records 28h scope and Slice 33/Caddy/Nginx remaining work", all(token in plan for token in (
      "P11.28a–28j groundwork", "registry-backed SPIFFE URI", "encrypted HMAC keyring", "Slice 33", "actual remote Caddy/Nginx prepare/commit/inspect/readback/restore controllers")))
check("28h documentation marks Rust/runtime qualification pending and public promotion disabled", all(token in doc for token in (
      "derived from slice 26", "not supplied", "neither caddy nor nginx implements", "not executed", "rustfmt", "public proxy promotion remains disabled")))
check("changelog records 28h as not activated and preserves Slice 33/controller gaps", "P11.28h enrolled proxy peer identity and protected activation key lifecycle (not activated)" in changelog and "Slice 33/P11.27b source is still unavailable" in changelog and "public traffic promotion remains disabled" in changelog)

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
