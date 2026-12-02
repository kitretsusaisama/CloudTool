#!/usr/bin/env python3
"""P11.28f authenticated activation envelope and SQLite replay ledger verifier.

This executes migration 0055 and checks the wire-authentication/replay source
contracts. It is not a Rust compiler, an mTLS implementation, or live adapter
qualification.
"""
from pathlib import Path
import sqlite3
import sys

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "crates/sovereign-core/src/ports/remote_proxy_activation.rs"
CORE_PORTS = ROOT / "crates/sovereign-core/src/ports/mod.rs"
CORE_CARGO = ROOT / "crates/sovereign-core/Cargo.toml"
LOCK = ROOT / "Cargo.lock"
STORAGE_LIB = ROOT / "crates/sovereign-storage-sqlite/src/lib.rs"
STORAGE = ROOT / "crates/sovereign-storage-sqlite/src/remote_proxy_activation_replay.rs"
MIGRATION = ROOT / "crates/sovereign-storage-sqlite/migrations/0055_remote_proxy_activation_replay.sql"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
DOC = ROOT / "docs/runtime/P11-28f-authenticated-proxy-activation-protocol.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

def abort(db: sqlite3.Connection, sql: str, params: tuple = ()) -> bool:
    # Isolate each expected constraint failure without rolling back previously
    # inserted fixture rows in the surrounding transaction.
    db.execute("SAVEPOINT expected_constraint_failure")
    try:
        db.execute(sql, params)
        db.execute("RELEASE SAVEPOINT expected_constraint_failure")
        return False
    except sqlite3.DatabaseError:
        db.execute("ROLLBACK TO SAVEPOINT expected_constraint_failure")
        db.execute("RELEASE SAVEPOINT expected_constraint_failure")
        return True

required = (CORE, CORE_PORTS, CORE_CARGO, LOCK, STORAGE_LIB, STORAGE, MIGRATION, RUNNER, DOC, PLAN, CHANGELOG)
for path in required:
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not all(path.is_file() for path in required):
    print("FAIL required P11.28f artifact missing")
    sys.exit(1)

core = CORE.read_text()
ports = CORE_PORTS.read_text()
cargo = CORE_CARGO.read_text()
lock = LOCK.read_text()
storage_lib = STORAGE_LIB.read_text()
storage = STORAGE.read_text()
migration = MIGRATION.read_text()
runner = RUNNER.read_text()
doc = DOC.read_text().lower()
plan = PLAN.read_text()
changelog = CHANGELOG.read_text()

# Wire envelope and cryptographic binding.
check("activation request binds transaction, action, request ID, nonce and bounded time window", all(token in core for token in (
    "pub struct RemoteProxyActivationRequest", "pub request_id: Uuid", "pub nonce: Uuid",
    "pub issued_at_unix: i64", "pub expires_at_unix: i64", "pub action: RemoteProxyActivationAction",
    "pub transaction: RemoteProxyTransaction", "self.transaction.validate()?",
)))
check("wire protocol denies unknown fields and fixes schema version", "#[serde(deny_unknown_fields)]" in core and "const PROTOCOL_VERSION: u16 = 1" in core)
check("action-specific restore generation is mandatory and monotonic", all(token in core for token in (
    "RemoteProxyActivationAction::Restore, Some(generation)",
    "generation > self.transaction.generation", "restore_generation is only valid for a restore action",
)))
check("mTLS peer uses exact proxy SPIFFE namespace and leaf certificate fingerprint", all(token in core for token in (
    "spiffe://sovereign/proxy/", "certificate_sha256", "validate_sha256(&certificate_sha256, \"peer certificate\")",
)))
check("peer is bound to exact transaction server identity", "let expected = format!(\"spiffe://sovereign/proxy/{}\", request.transaction.server_id())" in core)
check("HMAC covers domain-separated request and TLS peer identity", all(token in core for token in (
    "Hmac::<Sha256>", "MAC_CONTEXT", "peer_spiffe_id", "peer_certificate_sha256", "mac.verify_slice(&decoded)",
)))
check("HMAC key is held in zeroizing memory and custom Debug omits key", all(token in core for token in (
    "key: Zeroizing<[u8; 32]>", "finish_non_exhaustive()", "pub fn new(\n        key: [u8; 32]",
)))
check("HMAC key remains zeroizing when provider-backed authenticator configuration is rejected", "let key = Zeroizing::new(key);" in core and "let provider = StaticActivationKeyProvider" in core and "Self::with_key_provider(Arc::new(provider), max_ttl_secs, clock_skew_secs)" in core and "key_provider: Arc<dyn RemoteProxyActivationKeyProviderPort>" in core)
check("activation request/envelope Debug redacts nonce, MAC and route configuration", all(token in core for token in (
    "impl fmt::Debug for RemoteProxyActivationRequest", "impl fmt::Debug for RemoteProxyActivationEnvelope",
    '.field("nonce", &"[REDACTED]")', '.field("mac_sha256", &"[REDACTED]")',
)))
check("TTL and clock skew have hard bounds", all(token in core for token in (
    "const MIN_TTL_SECS: i64 = 5", "const MAX_TTL_SECS: i64 = 120",
    "const MAX_CLOCK_SKEW_SECS: i64 = 30", "request expired or outside the allowed clock window",
)))
check("expiry is strict so replay nonce cannot expire while envelope remains acceptable", "now_unix >= envelope.request.expires_at_unix" in core and "saturating_add(self.clock_skew_secs)" not in core)
check("nonce is claimed only after peer, time and MAC validation", core.index("mac.verify_slice(&decoded)") < core.index("replay.consume_nonce(") and core.index("validate_peer_audience(&envelope.request, &peer)") < core.index("replay.consume_nonce("))
check("dispatch receives only authenticated request wrapper", all(token in core for token in (
    "pub struct AuthenticatedRemoteProxyActivation", "pub fn request(&self)",
    "pub async fn authenticate_and_claim(", "Ok(AuthenticatedRemoteProxyActivation",
)))
check("replay port specifies atomic certificate-and-nonce one-time claim", all(token in core for token in (
    "pub trait RemoteProxyActivationReplayPort", "async fn consume_nonce(",
    "(certificate_sha256, nonce)", "Returns `true` only", "for the first claimant",
)))
check("ports re-export the activation protocol", all(token in ports for token in (
    "pub mod remote_proxy_activation;", "RemoteProxyActivationAuthenticator",
    "RemoteProxyActivationReplayPort", "RemoteProxyVerifiedPeer",
)))
check("HMAC dependency exists in manifest and lockfile", 'hmac = { workspace = true }' in cargo and ' "hmac",' in lock[lock.index('name = "sovereign-core"'):lock.index('[[package]]', lock.index('name = "sovereign-core"'))])

# Durable SQLite replay port and schema.
check("SQLite adapter implements the replay port", "impl RemoteProxyActivationReplayPort for crate::SqliteState" in storage and "mod remote_proxy_activation_replay;" in storage_lib)
check("SQLite claim validates cert fingerprint, nonce and expiry", all(token in storage for token in (
    "certificate_sha256.len() != 64", "nonce.is_nil()", "expires_at_unix <= now_unix",
)))
check("expired nonce pruning is bounded and insertion shares one transaction", all(token in storage for token in (
    "let mut transaction = pool.begin().await?", "EXPIRED_NONCE_PRUNE_BATCH: i64 = 256",
    "WHERE certificate_sha256=? AND nonce=? AND expires_at <= ?",
    "ORDER BY expires_at ASC LIMIT ?", "ON CONFLICT(certificate_sha256,nonce) DO NOTHING",
    "transaction.commit().await?",
)))
check("migration uses per-certificate nonce primary key and expiry index", all(token in migration for token in (
    "PRIMARY KEY (certificate_sha256, nonce)", "idx_remote_proxy_activation_nonce_expiry",
    "CHECK (length(nonce) = 16)", "expires_at > created_at",
)))
check("nonce ledger rows cannot be updated", "remote_proxy_activation_nonce_no_update" in migration and "BEFORE UPDATE ON remote_proxy_activation_nonce" in migration)
check("migration is exported for doctor and test use", "REMOTE_PROXY_ACTIVATION_REPLAY_SQL" in storage_lib)

# Rust regressions must exist (execution is a separate toolchain qualification).
protocol_tests = (ROOT / "crates/sovereign-core/src/ports/remote_proxy.rs").read_text()
for name in (
    "activation_envelope_is_peer_bound_and_nonce_is_single_use",
    "activation_envelope_rejects_mac_tampering_and_wrong_peer",
    "activation_envelope_rejects_expired_requests_before_nonce_claim",
):
    check(f"Rust protocol regression authored exactly once: {name}", protocol_tests.count(f"async fn {name}(") == 1)
check("strict-expiry Rust test uses positive clock skew and post-expiry arrival", "RemoteProxyActivationAuthenticator::new([0x7c; 32], 60, 30)" in protocol_tests and "envelope, peer, &replay, 1_800_000_010" in protocol_tests)
for name in (
    "nonce_is_single_use_per_leaf_certificate",
    "expired_nonce_is_pruned_before_claim_and_can_be_reused",
    "expired_nonce_maintenance_is_bounded_per_claim",
    "malformed_replay_claim_is_rejected",
    "concurrent_claims_allow_exactly_one_winner",
):
    check(f"Rust SQLite regression authored: {name}", storage.count(f"async fn {name}(") == 1)

# Execute the actual migration against SQLite and test DB-enforced invariants.
db = sqlite3.connect(":memory:")
db.execute("PRAGMA foreign_keys=ON")
db.executescript(migration)
check("0055 migration creates replay nonce ledger", db.execute("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='remote_proxy_activation_nonce'").fetchone()[0] == 1)
cert_a, cert_b = "a" * 64, "b" * 64
nonce = b"N" * 16
db.execute("INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)", (cert_a, nonce, 200, 100))
check("same leaf certificate and nonce cannot be inserted twice", abort(db, "INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)", (cert_a, nonce, 210, 101)))
db.execute("INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)", (cert_b, nonce, 200, 100))
check("same nonce is isolated by exact leaf certificate fingerprint", db.execute("SELECT COUNT(*) FROM remote_proxy_activation_nonce WHERE nonce=?", (nonce,)).fetchone()[0] == 2)
check("malformed fingerprint is rejected by SQL", abort(db, "INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)", ("g" * 64, b"X" * 16, 200, 100)))
check("malformed nonce length is rejected by SQL", abort(db, "INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)", ("c" * 64, b"short", 200, 100)))
check("non-positive lifetime is rejected by SQL", abort(db, "INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)", ("d" * 64, b"Y" * 16, 100, 100)))
check("nonce ledger rejects UPDATE", abort(db, "UPDATE remote_proxy_activation_nonce SET expires_at=300 WHERE certificate_sha256=? AND nonce=?", (cert_a, nonce)))
db.execute("DELETE FROM remote_proxy_activation_nonce WHERE expires_at <= ?", (200,))
check("expired nonce can be pruned for bounded ledger retention", db.execute("SELECT COUNT(*) FROM remote_proxy_activation_nonce WHERE expires_at <= 200").fetchone()[0] == 0)

# Seed a backlog to prove the production pruning statement has a hard batch cap.
backlog_cert = "e" * 64
for index in range(300):
    db.execute(
        "INSERT INTO remote_proxy_activation_nonce VALUES(?,?,?,?)",
        (backlog_cert, (index + 1).to_bytes(16, "big"), 50, 1),
    )
# Exact-key expiry cleanup is performed first by the adapter; this unrelated
# batch must still remove no more than 256 rows in one request.
db.execute(
    "DELETE FROM remote_proxy_activation_nonce WHERE (certificate_sha256, nonce) IN ( "
    "SELECT certificate_sha256, nonce FROM remote_proxy_activation_nonce "
    "WHERE expires_at <= ? ORDER BY expires_at ASC LIMIT ?)",
    (100, 256),
)
check("expired nonce sweep is bounded to 256 rows per claim", db.execute(
    "SELECT COUNT(*) FROM remote_proxy_activation_nonce WHERE certificate_sha256=? AND expires_at<=?",
    (backlog_cert, 100),
).fetchone()[0] == 44)

check("P11 runner invokes focused verifier and Python compilation", "verify-runtime-p11-28f.py" in runner and "verify-runtime-p11-28f.py" in runner[runner.index("python3 -m py_compile"):])
check("protocol documentation states mTLS remains an external prerequisite", "mtls" in doc and "not a substitute" in doc and "transport" in doc)
check("completion plan records 28f protocol foundation and adapter/transport boundary", all(token in plan for token in (
    "P11.28f", "HMAC", "replay", "Concrete Caddy/Nginx host controllers",
)))
check("changelog records 28f without enabling public promotion", "P11.28f authenticated proxy activation protocol groundwork (not activated)" in changelog and "public proxy promotion remains disabled" in changelog.lower())

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
