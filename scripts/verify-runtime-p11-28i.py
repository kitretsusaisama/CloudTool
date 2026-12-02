#!/usr/bin/env python3
"""P11.28i CA/CRL trust and host-composition verifier.

This is a source-contract and executable SQLite/OpenSSL fixture gate. It does
not replace cargo check/test/clippy, a Rustls handshake, TPM/remote rollback
anchoring, or production multi-host qualification.
"""
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
TRUST = ROOT / "crates/sovereign-proxy-activation-server/src/trust.rs"
COMPOSITION = ROOT / "crates/sovereign-proxy-activation-server/src/composition.rs"
SERVER = ROOT / "crates/sovereign-proxy-activation-server/src/lib.rs"
CORE_PORT = ROOT / "crates/sovereign-core/src/ports/remote_proxy_trust.rs"
CORE_PORTS = ROOT / "crates/sovereign-core/src/ports/mod.rs"
AUDIT = ROOT / "crates/sovereign-core/src/domain/audit.rs"
STORAGE = ROOT / "crates/sovereign-storage-sqlite/src/remote_proxy_trust_generation.rs"
STORAGE_LIB = ROOT / "crates/sovereign-storage-sqlite/src/lib.rs"
MIGRATION = ROOT / "crates/sovereign-storage-sqlite/migrations/0057_remote_proxy_trust_generation.sql"
FIXTURE_ROOT = ROOT / "crates/sovereign-proxy-activation-server/tests/fixtures/proxy-root-ca.der"
FIXTURE_CRL = ROOT / "crates/sovereign-proxy-activation-server/tests/fixtures/proxy-root-ca.crl.der"
FIXTURE_KEY = ROOT / "crates/sovereign-proxy-activation-server/tests/fixtures/proxy-server-test-key.pkcs8.der"
CARGO = ROOT / "crates/sovereign-proxy-activation-server/Cargo.toml"
LOCK = ROOT / "Cargo.lock"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
DOC = ROOT / "docs/runtime/P11-28i-production-ca-trust-composition.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

paths = [TRUST, COMPOSITION, SERVER, CORE_PORT, CORE_PORTS, AUDIT, STORAGE,
         STORAGE_LIB, MIGRATION, FIXTURE_ROOT, FIXTURE_CRL, FIXTURE_KEY,
         CARGO, LOCK, RUNNER, DOC, PLAN, CHANGELOG]
checks: list[tuple[str, bool]] = []
def check(label: str, passed: bool) -> None:
    checks.append((label, bool(passed)))

for path in paths:
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not all(path.is_file() for path in paths):
    for label, passed in checks:
        print(("PASS " if passed else "FAIL ") + label)
    sys.exit(1)

trust = TRUST.read_text()
composition = COMPOSITION.read_text()
server = SERVER.read_text()
core_port = CORE_PORT.read_text()
core_ports = CORE_PORTS.read_text()
audit = AUDIT.read_text()
storage = STORAGE.read_text()
storage_lib = STORAGE_LIB.read_text()
migration = MIGRATION.read_text()
cargo = tomllib.loads(CARGO.read_text())
lock = LOCK.read_text()
runner = RUNNER.read_text()
doc = DOC.read_text().lower()
plan = PLAN.read_text()
changelog = CHANGELOG.read_text()

# Trust builder and verifier configuration.
check("trust builder accepts bounded explicit DER roots and CRLs only",
      all(token in trust for token in ("root_certificates_der: Vec<Vec<u8>>", "crls_der: Vec<Vec<u8>>",
      "MIN_ROOTS: usize = 1", "MAX_ROOTS: usize = 32", "MAX_CRLS: usize = 32",
      "MAX_ROOT_DER_BYTES", "MAX_CRL_DER_BYTES", "MAX_TRUST_SET_BYTES")))
check("trust builder requires at least one root and one CRL",
      "MIN_ROOTS: usize = 1" in trust and "MIN_CRLS: usize = 1" in trust)
check("Rustls verifier uses WebPKI roots, CRLs and expiration enforcement",
      all(token in trust for token in ("RootCertStore::empty()", "roots.add(CertificateDer::from(der.clone()))",
      "WebPkiClientVerifier::builder(Arc::new(roots))", ".with_crls(crls)", ".enforce_revocation_expiration()")))
check("verifier does not enable unknown revocation or anonymous client mode",
      "allow_unknown_revocation_status" not in trust and "allow_unauthenticated" not in trust
      and "only_check_end_entity_revocation" not in trust)
check("verifier explicitly asserts mandatory client authentication",
      "offer_client_auth()" in trust and "client_auth_mandatory()" in trust)
check("root and CRL collection uses canonical domain-separated hash",
      all(token in trust for token in ("TRUST_DIGEST_CONTEXT", "roots\\0", "crls\\0",
      "update_sorted_set", "checked_add", "duplicate")))
check("combined CA plus CRL bytes share one aggregate bound",
      "validate_combined_trust_size(root_certificates_der, crls_der)?" in trust
      and "combined CA/CRL bundle exceeds its total size limit" in trust)
check("duplicate DER objects are rejected and sort order is canonical",
      "HashSet::with_capacity(items.len())" in trust and "ordered.sort_by_cached_key" in trust)
check("trust builder rejects invalid generation before constructing TLS material",
      "trust_generation == 0" in trust and "trust_generation > i64::MAX as u64" in trust)
check("trust builder test fixtures exercise mandatory verifier, malformed trust and canonical hash",
      all(token in trust for token in ("valid_root_and_crl_build_a_mandatory_verifier",
      "malformed_or_empty_trust_sets_fail_closed", "trust_digest_is_order_independent_and_rejects_duplicates",
      "combined_root_and_crl_bytes_obey_one_shared_limit")))

# Host composition uses existing encrypted secret store for TLS private key.
check("host composition requires typed SecretId and existing StoragePort/SecretsPort",
      all(token in composition for token in ("server_key_secret_id: SecretId", "Arc<dyn StoragePort>",
      "Arc<dyn SecretsPort>", "get_secret(secret_id)", "secrets.decrypt(&secret.ciphertext)")))
check("TLS private-key secret requires exact well-known name and Active status",
      "ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME" in composition
      and "secret.status != SecretStatus::Active" in composition
      and "secret.key != ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME" in composition)
check("TLS private key ciphertext and DER are separately bounded",
      "MAX_TLS_PRIVATE_KEY_CIPHERTEXT_BYTES: usize = 256 * 1024" in composition
      and "MAX_TLS_PRIVATE_KEY_DER_BYTES: usize = 64 * 1024" in composition)
check("decrypted TLS key is held in zeroizing memory and parsed as owned DER",
      "Zeroizing::new(secrets.decrypt(&secret.ciphertext)?)" in composition
      and "PrivateKeyDer::try_from(der)" in composition
      and "parse_server_private_key_der(plaintext.to_vec())" in composition)
check("composition reload re-reads the key from encrypted secret storage",
      composition.count("load_server_private_key(") >= 3
      and "self.server_key_secret_id" in composition)
check("composition initializes protected HMAC keyring before listener is built",
      "ProtectedFileActivationKeyProvider::new" in composition
      and "key_provider.current_key()?" in composition
      and "RemoteProxyActivationAuthenticator::with_key_provider" in composition)
check("composition binds trust generation to an explicit non-nil local ServerId",
      "server_id: ServerId" in composition and "server_id.is_nil()" in composition
      and "new_with_durable_trust_state(\n            server_id" in composition
      and "replace_tls_with_durable_trust_state(\n            self.server_id" in composition)
check("composition wires durable trust, peer registry, replay and coordinator dispatcher",
      all(token in composition for token in ("RemoteProxyTrustGenerationPort", "peer_registry",
      "RemoteProxyActivationReplayPort", "RemoteProxyActivationDispatchPort",
      "RegistryBackedRemoteProxyMtlsPeerIdentityResolver", "new_with_durable_trust_state")))
debug_block = composition[composition.index("impl std::fmt::Debug for RemoteProxyActivationHostComposition"):composition.index("async fn load_server_private_key")]
check("server private-key secret contract is exported without exposing key bytes",
      "ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME" in server
      and "[PROTECTED KEY PROVIDER]" in debug_block
      and "server_private_key" not in debug_block)
check("composition tests cover PKCS8 parse and invalid/inactive/misnamed secrets",
      all(token in composition for token in ("protected_server_key_der_parser_accepts_pkcs8",
      "server_key_secret_must_be_active", "SecretStatus::Rotating", "wrong-name")))

# Prevent public constructor bypasses around the production trust composition.
check("TLS material fields are private and cannot be caller-constructed",
      bool(re.search(r"pub struct RemoteProxyActivationTlsMaterial\s*\{\s*trust_generation:\s*u64", server, re.S))
      and "pub client_certificate_verifier" not in server
      and "pub server_private_key" not in server)
check("raw verifier-to-TLS-material conversion is crate-private",
      "pub(crate) fn into_tls_material" in trust and "pub fn into_tls_material" not in trust)
check("server construction and trust replacement paths are crate-private",
      "pub(crate) async fn new_with_durable_trust_state" in server
      and "pub(crate) async fn replace_tls_with_durable_trust_state" in server
      and not re.search(r"pub\s+(?:async\s+)?fn\s+new\s*\(", server))
check("initial TLS keypair is validated before durable generation bootstrap",
      server.index("let active_tls = tls_material.build()?;") < server.index("initialize_or_confirm_remote_proxy_trust_generation"))
check("replacement TLS keypair is built before durable generation CAS",
      server.index("let replacement = tls_material.build()?;") < server.index("advance_remote_proxy_trust_generation"))
check("trust replacement swaps high-water and acceptor under one active-TLS write lease",
      "let mut active_tls = self.active_tls.write().await;" in server
      and "self.highest_trust_generation.store(next_generation, Ordering::Release);" in server
      and "*active_tls = Some(replacement);" in server)
check("same trust generation cannot be reused with a different CA/CRL digest",
      "same trust generation cannot be reused with a different CA/CRL bundle" in server)
check("same CA/CRL generation can still rotate its TLS server certificate/key",
      "same-trust-generation server leaf rotation is\n        // allowed" in server)

# Durable generation port, SQLite adapter, migration and audit.
check("core trust record is explicitly scoped to a non-nil ServerId",
      "pub server_id: ServerId" in core_port and "self.server_id.is_nil()" in core_port)
check("core trust record validates generation, timestamp and lowercase SHA-256",
      all(token in core_port for token in ("generation == 0", "generation > i64::MAX as u64",
      "activated_at_unix <= 0", "bundle_sha256.len() != 64", "is_ascii_digit()")))
check("core trust port exposes initialize/confirm and monotonic compare-and-swap",
      all(token in core_port for token in ("initialize_or_confirm_remote_proxy_trust_generation",
      "advance_remote_proxy_trust_generation", "expected_generation", "strictly newer")))
check("core exports trust record and generation port",
      "pub mod remote_proxy_trust;" in core_ports
      and "RemoteProxyTrustGenerationPort" in core_ports
      and "RemoteProxyTrustGenerationRecord" in core_ports)
check("SQLite migration 0057 is included in automatic SQLx migration directory",
      "sqlx::migrate!(\"./migrations\")" in storage_lib
      and "0057_remote_proxy_trust_generation.sql" in storage_lib)
check("SQLite storage adapter implements durable bootstrap and generation CAS",
      all(token in storage for token in ("impl RemoteProxyTrustGenerationPort for SqliteState",
      "initialize_or_confirm_remote_proxy_trust_generation", "advance_remote_proxy_trust_generation",
      "ON CONFLICT(server_id) DO NOTHING", "WHERE server_id=? AND trust_generation=?")))
check("trust generation changes append audit events in the same SQLite transaction",
      all(token in storage for token in ("let mut tx = self.pool().begin().await?", "append_audit(",
      "kind::PROXY_TRUST_BOOTSTRAP", "kind::PROXY_TRUST_ADVANCE", "tx.commit().await?")))
check("audit domain exposes trust bootstrap and advance events",
      "PROXY_TRUST_BOOTSTRAP" in audit and "PROXY_TRUST_ADVANCE" in audit)
check("migration scopes the trust generation to one exact server with a foreign key",
      all(token in migration for token in ("server_id BLOB PRIMARY KEY NOT NULL",
      "REFERENCES server(id) ON DELETE RESTRICT", "length(server_id) = 16")))
check("migration blocks owner changes, same/lower generation, timestamp rollback and deletion",
      "NEW.server_id != OLD.server_id" in migration
      and "NEW.trust_generation <= OLD.trust_generation" in migration
      and "NEW.activated_at_unix < OLD.activated_at_unix" in migration
      and "remote_proxy_trust_generation_no_delete" in migration)
check("storage unit test covers bootstrap, exact idempotency, monotonic advance and stale CAS",
      all(token in storage for token in ("trust_generation_bootstrap_is_exact_and_advance_is_monotonic",
      "initialize_or_confirm_remote_proxy_trust_generation", "advance_remote_proxy_trust_generation")))
check("anti-rollback limitation from database restore is documented",
      "restoring an older database snapshot can also" in core_port.lower()
      and "independently protected authority" in core_port.lower())

# Execute actual migration 0057 and verify per-server database constraints/triggers.
try:
    db = sqlite3.connect(":memory:")
    db.execute("PRAGMA foreign_keys=ON")
    db.execute("CREATE TABLE server(id BLOB PRIMARY KEY CHECK(length(id)=16)) STRICT")
    server_a = bytes.fromhex("00000000000000000000000000000001")
    server_b = bytes.fromhex("00000000000000000000000000000002")
    server_c = bytes.fromhex("00000000000000000000000000000003")
    for server_id in (server_a, server_b, server_c):
        db.execute("INSERT INTO server(id) VALUES(?)", (server_id,))
    db.executescript(migration)
    digest_a = "a" * 64
    digest_b = "b" * 64
    db.execute("INSERT INTO remote_proxy_trust_generation VALUES(?,?,?,?)", (server_a, 4, digest_a, 100))
    check("SQLite migration executes and accepts initial server-scoped trust generation",
          db.execute("SELECT trust_generation,bundle_sha256 FROM remote_proxy_trust_generation WHERE server_id=?", (server_a,)).fetchone() == (4, digest_a))
    db.execute("INSERT INTO remote_proxy_trust_generation VALUES(?,?,?,?) ON CONFLICT(server_id) DO NOTHING", (server_a, 9, digest_b, 200))
    check("SQLite startup-style insert is idempotent and does not overwrite a host generation",
          db.execute("SELECT trust_generation,bundle_sha256 FROM remote_proxy_trust_generation WHERE server_id=?", (server_a,)).fetchone() == (4, digest_a))
    same_generation_rejected = False
    try:
        db.execute("UPDATE remote_proxy_trust_generation SET trust_generation=4,bundle_sha256=? WHERE server_id=?", (digest_b, server_a))
    except sqlite3.IntegrityError:
        same_generation_rejected = True
    check("SQLite trigger rejects same-generation digest substitution", same_generation_rejected)
    downgrade_rejected = False
    try:
        db.execute("UPDATE remote_proxy_trust_generation SET trust_generation=3 WHERE server_id=?", (server_a,))
    except sqlite3.IntegrityError:
        downgrade_rejected = True
    check("SQLite trigger rejects per-host trust-generation rollback", downgrade_rejected)
    stale_time_rejected = False
    try:
        db.execute("UPDATE remote_proxy_trust_generation SET trust_generation=5,bundle_sha256=?,activated_at_unix=99 WHERE server_id=?", (digest_b, server_a))
    except sqlite3.IntegrityError:
        stale_time_rejected = True
    check("SQLite trigger rejects activation timestamp rollback", stale_time_rejected)
    db.execute("UPDATE remote_proxy_trust_generation SET trust_generation=5,bundle_sha256=?,activated_at_unix=101 WHERE server_id=?", (digest_b, server_a))
    check("SQLite trigger accepts a strictly newer host trust generation with monotonic time",
          db.execute("SELECT trust_generation,bundle_sha256,activated_at_unix FROM remote_proxy_trust_generation WHERE server_id=?", (server_a,)).fetchone() == (5, digest_b, 101))
    delete_rejected = False
    try:
        db.execute("DELETE FROM remote_proxy_trust_generation WHERE server_id=?", (server_a,))
    except sqlite3.IntegrityError:
        delete_rejected = True
    check("SQLite trigger prevents deleting a host trust high-water mark", delete_rejected)
    owner_change_rejected = False
    try:
        db.execute("UPDATE remote_proxy_trust_generation SET server_id=? WHERE server_id=?", (server_b, server_a))
    except sqlite3.IntegrityError:
        owner_change_rejected = True
    check("SQLite trigger prevents moving a trust high-water mark between hosts", owner_change_rejected)
    db.execute("INSERT INTO remote_proxy_trust_generation VALUES(?,?,?,?)", (server_b, 2, "c" * 64, 99))
    check("independent hosts can maintain different trust generations in one database",
          db.execute("SELECT count(*) FROM remote_proxy_trust_generation").fetchone()[0] == 2
          and db.execute("SELECT trust_generation FROM remote_proxy_trust_generation WHERE server_id=?", (server_b,)).fetchone()[0] == 2
          and db.execute("SELECT trust_generation FROM remote_proxy_trust_generation WHERE server_id=?", (server_a,)).fetchone()[0] == 5)
    malformed_digest_rejected = False
    try:
        db.execute("INSERT INTO remote_proxy_trust_generation VALUES(?,?,?,?)", (server_c, 6, "G" * 64, 102))
    except sqlite3.IntegrityError:
        malformed_digest_rejected = True
    check("SQLite table constraint rejects malformed uppercase digest", malformed_digest_rejected)
    unknown_server_rejected = False
    try:
        db.execute("INSERT INTO remote_proxy_trust_generation VALUES(?,?,?,?)", (bytes.fromhex("00000000000000000000000000000004"), 1, "d" * 64, 103))
    except sqlite3.IntegrityError:
        unknown_server_rejected = True
    check("SQLite foreign key rejects a trust generation for an unknown host", unknown_server_rejected)
    db.close()
except Exception as exc:
    check(f"SQLite migration execution ({type(exc).__name__})", False)

# Apply the complete repository migration sequence, including 0057, in order.
try:
    migration_files = sorted((ROOT / "crates/sovereign-storage-sqlite/migrations").glob("*.sql"))
    full_db = sqlite3.connect(":memory:")
    full_db.execute("PRAGMA foreign_keys=ON")
    for migration_file in migration_files:
        full_db.executescript(migration_file.read_text())
    trust_table = full_db.execute(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='remote_proxy_trust_generation'"
    ).fetchone()[0]
    check("all repository SQLite migrations apply sequentially through 0057",
          len(migration_files) == 50 and trust_table == 1)
    full_db.close()
except Exception as exc:
    check(f"sequential SQLite migration chain ({type(exc).__name__})", False)

# Validate DER test assets with OpenSSL; these are test fixtures only.
try:
    with tempfile.TemporaryDirectory() as temp:
        root_pem = Path(temp) / "root.pem"
        root_text = subprocess.run(["openssl", "x509", "-inform", "DER", "-in", str(FIXTURE_ROOT),
                                    "-out", str(root_pem)], capture_output=True, text=True, check=True)
        cert_text = subprocess.run(["openssl", "x509", "-inform", "DER", "-in", str(FIXTURE_ROOT),
                                    "-noout", "-text", "-dates"], capture_output=True, text=True, check=True).stdout
        crl_result = subprocess.run(["openssl", "crl", "-inform", "DER", "-in", str(FIXTURE_CRL),
                                     "-verify", "-CAfile", str(root_pem), "-noout"],
                                    capture_output=True, text=True)
        crl_text = subprocess.run(["openssl", "crl", "-inform", "DER", "-in", str(FIXTURE_CRL),
                                   "-noout", "-issuer", "-lastupdate", "-nextupdate"],
                                  capture_output=True, text=True, check=True).stdout
        key_result = subprocess.run(["openssl", "pkey", "-inform", "DER", "-in", str(FIXTURE_KEY), "-noout"],
                                    capture_output=True, text=True)
        check("test root CA has CA:TRUE and cert-sign/CRL-sign key usage",
              "CA:TRUE" in cert_text and "Certificate Sign" in cert_text and "CRL Sign" in cert_text)
        check("test CRL signature verifies against the test root CA",
              crl_result.returncode == 0 and "verify OK" in crl_result.stderr + crl_result.stdout)
        check("test CRL has a long-lived nextUpdate to keep CI fixtures from expiring soon",
              re.search(r"nextUpdate=.*2049", crl_text) is not None)
        check("test TLS key fixture is valid PKCS#8 DER and is a test-only key, not production material",
              key_result.returncode == 0 and FIXTURE_KEY.stat().st_size <= 64 * 1024)
except Exception as exc:
    check(f"OpenSSL fixture validation ({type(exc).__name__})", False)

# Cargo/runner/document wiring.
check("activation-server uses the locked tokio-rustls and direct zeroize dependency",
      cargo["dependencies"].get("tokio-rustls", {}).get("workspace") is True
      and "zeroize" in cargo["dependencies"])
check("Cargo.lock pins rustls 0.23.45 and rustls-pki-types 1.14.1",
      'name = "rustls"\nversion = "0.23.45"' in lock
      and 'name = "rustls-pki-types"\nversion = "1.14.1"' in lock)
check("P11 runner executes and py-compiles 28i verifier",
      "verify-runtime-p11-28i.py" in runner
      and "verify-runtime-p11-28i.py" in runner[runner.index("python3 -m py_compile"):])
check("P11.28i docs state composition scope and anti-rollback/Rust qualification limits",
      all(token in doc for token in ("webpki", "crl", "secretid", "high-water mark",
      "database snapshot", "hardware monotonic counter", "slice 26", "not supplied",
      "rust toolchain", "public proxy promotion")))
check("completion plan records 28i delivery and still leaves Slice 33/engine adapters pending",
      "P11.28i progress" in plan and "P11.28i" in plan
      and "Slice 33" in plan and "Caddy/Nginx" in plan and "host-controller" in plan)
check("changelog records P11.28i source increment and no activation/promotion claim",
      "P11.28i — production CA trust and host composition" in changelog
      and "public traffic promotion remains disabled" in changelog.lower())

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
