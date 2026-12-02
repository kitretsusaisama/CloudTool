#!/usr/bin/env python3
"""P11.28g private mTLS activation RPC source verifier.

This verifies source contracts, workspace wiring and fail-closed limits. It is
not a Rust compiler, live TLS handshake or concrete Slice 33 gateway test.
"""
from pathlib import Path
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SERVER_CARGO = ROOT / "crates/sovereign-proxy-activation-server/Cargo.toml"
SERVER = ROOT / "crates/sovereign-proxy-activation-server/src/lib.rs"
ROOT_CARGO = ROOT / "Cargo.toml"
LOCK = ROOT / "Cargo.lock"
CORE = ROOT / "crates/sovereign-core/src/ports/remote_proxy_activation.rs"
CORE_PORTS = ROOT / "crates/sovereign-core/src/ports/mod.rs"
COORDINATOR = ROOT / "crates/sovereign-proxy-snapshot/src/remote_proxy_coordinator.rs"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
DOC = ROOT / "docs/runtime/P11-28g-private-mtls-activation-listener.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

checks: list[tuple[str, bool]] = []
def check(label: str, passed: bool) -> None:
    checks.append((label, bool(passed)))

required = (SERVER_CARGO, SERVER, ROOT_CARGO, LOCK, CORE, CORE_PORTS, COORDINATOR, RUNNER, DOC, PLAN, CHANGELOG)
for path in required:
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not all(path.is_file() for path in required):
    print("FAIL required P11.28g artifact missing")
    sys.exit(1)

server = SERVER.read_text()
server_cargo = tomllib.loads(SERVER_CARGO.read_text())
root_cargo = tomllib.loads(ROOT_CARGO.read_text())
lock = LOCK.read_text()
core = CORE.read_text()
core_ports = CORE_PORTS.read_text()
coordinator = COORDINATOR.read_text()
runner = RUNNER.read_text()
doc = DOC.read_text().lower()
plan = PLAN.read_text()
changelog = CHANGELOG.read_text()

# Workspace and dependency reproducibility.
check("activation server crate is a workspace member", "crates/sovereign-proxy-activation-server" in root_cargo["workspace"]["members"])
check("server uses pinned locked tokio-rustls 0.26.4 with ring and TLS 1.2", root_cargo["workspace"]["dependencies"].get("tokio-rustls") == {"version": "=0.26.4", "default-features": False, "features": ["ring", "tls12"]})
check("server manifest uses workspace dependencies and sovereign-core", all(name in server_cargo["dependencies"] for name in ("tokio-rustls", "tokio-util", "sovereign-core", "serde_json", "sha2", "uuid")))
lock_start = lock.find('name = "sovereign-proxy-activation-server"')
lock_end = lock.find("[[package]]", lock_start)
server_lock = lock[lock_start:lock_end if lock_end >= 0 else None]
check("Cargo.lock includes activation server dependency closure", lock_start >= 0 and all(name in server_lock for name in ('"tokio-rustls"', '"sovereign-core"', '"tokio-util"', '"uuid"')))
check("lockfile already pins tokio-rustls 0.26.4", 'name = "tokio-rustls"\nversion = "0.26.4"' in lock)

# Private listener and network resource bounds.
check("listener rejects public, unspecified and multicast bind addresses", all(token in server for token in (
    "fn is_private_bind_address", "address.is_private()", "address.is_loopback()", "address.is_link_local()",
    "(segments[0] & 0xfe00) == 0xfc00", "(segments[0] & 0xffc0) == 0xfe80",
)))
check("connection, body, certificate-chain and timeout limits are hard-bounded", all(token in server for token in (
    "MAX_FRAME_BYTES: usize = 64 * 1024", "MAX_CERTIFICATES: usize = 8",
    "MAX_CERTIFICATE_BYTES: usize = 32 * 1024", "MAX_CERTIFICATE_CHAIN_BYTES: usize = 128 * 1024",
    "MAX_CONNECTIONS: usize = 256", "MAX_IO_TIMEOUT", "MAX_DISPATCH_TIMEOUT",
    "try_acquire_owned()", "timeout(self.config.handshake_timeout", "timeout(self.config.dispatch_timeout",
)))
check("one length-prefixed frame is read with size checked before allocation", all(token in server for token in (
    "read_frame", "u32::from_be_bytes(header) as usize", "if length == 0 || length > maximum || length > MAX_FRAME_BYTES",
    "let mut body = vec![0u8; length]",
)))
check("listener has a fixed ALPN and rejects protocol downgrade", "sovereign-proxy-activation/1" in server and "alpn_protocol() != Some(ALPN_PROTOCOL)" in server)
check("listener processes one request per TLS connection and has no HTTP proxy surface", "One request is processed per connection" in server and "no HTTP parser" in server and "no keep-alive" in server)
check("shutdown stops accepts and drains bounded in-flight tasks", "shutdown.cancelled()" in server and "while let Some(joined) = tasks.join_next().await" in server)

# Mandatory mTLS, fresh certificate authentication, trust generation.
check("TLS builder rejects optional or absent client authentication", all(token in server for token in (
    "client_certificate_verifier.offer_client_auth()", "client_certificate_verifier.client_auth_mandatory()",
    "with_client_cert_verifier(self.client_certificate_verifier)", "with_single_cert(self.server_certificate_chain, self.server_private_key)",
)))
check("TLS 1.2 sessions, TLS 1.3 tickets and early data are disabled", all(token in server for token in (
    "NoServerSessionStorage {}", "server_config.session_storage", "server_config.send_tls13_tickets = 0",
    "server_config.max_early_data_size = 0",
)))
check("TLS generation replacement is monotonic; invalid candidates do not consume a generation and valid swaps are atomic", all(token in server for token in (
    "highest_trust_generation: AtomicU64", "next_generation < current.generation",
    "let replacement = tls_material.build()?", "advance_remote_proxy_trust_generation",
    "let mut active_tls = self.active_tls.write().await",
    "self.highest_trust_generation.store(next_generation, Ordering::Release)",
    "*active_tls = Some(replacement)", "pub async fn suspend_tls", "without resetting the highest accepted",
)))
check("peer chain is bounded and leaf SHA-256 is computed from TLS DER", all(token in server for token in (
    "peer_certificates()", "certificate_chain.len() > MAX_CERTIFICATES", "certificate.as_ref()",
    "Sha256::digest(leaf_der)", "leaf_fingerprint",
)))
check("trust-generation and revocation resolver is mandatory and bounded on each connection", all(token in server for token in (
    "pub trait RemoteProxyMtlsPeerIdentityPort", "verify_peer_identity(", "active_tls.trust_generation",
    "leaf_fingerprint", "now_unix", "timeout(",
)))
check("TLS generation read lease spans connection verification and dispatch", all(token in server for token in (
    "let active_tls_guard = self.active_tls.read().await", "active_tls_guard.as_ref()",
    "trust rotation/suspension takes the write lock", "self.dispatcher.dispatch(activation)",
)))
check("identity resolver and durable replay claim each have an explicit timeout", all(token in server for token in (
    "timeout(\n            self.config.io_timeout,\n            active_tls.peer_identity.verify_peer_identity(",
    "self.authenticator.authenticate_and_claim(", "authentication_timeout",
)))
check("TLS close is bounded so shutdown drain cannot hang on a peer", "timeout(self.config.io_timeout, tls.shutdown())" in server)
check("peer fingerprint is derived from TLS certificate; identity is absent from request schema", "from_verified_mtls(spiffe_id, leaf_fingerprint)" in server and "pub struct RemoteProxyActivationRequest" in core and "pub nonce: Uuid" in core and "pub restore_generation: Option<u64>" in core and "leaf_certificate_sha256" in server)

# Authenticated dispatch and typed result validation.
check("activation is authenticated and replay-claimed before dispatch", server.index("authenticate_and_claim(") < server.index("self.dispatcher.dispatch(activation)"))
check("dispatcher only receives authenticated activation type", "RemoteProxyActivationDispatchPort" in server and "AuthenticatedRemoteProxyActivation" in core)
check("typed result is revalidated against authenticated request before response", "result.validate_for(&validation_copy).is_ok()" in server)
check("result type checks operation/action/target identity and action result shape", all(token in core for token in (
    "pub struct RemoteProxyActivationDispatchResult", "self.request_id != request.request_id",
    "self.operation_id != request.transaction.operation_id", "self.action != request.action",
    "readback result has an invalid response shape", "mutating activation result is missing journal evidence",
    "receipt.operation_sha256 != transaction.request_sha256()?", "receipt.app_id != transaction.app_id()",
    "receipt.deployment_fence != transaction.deployment_fence", "receipt.generation != transaction.generation",
    "receipt.expected_previous_generation != transaction.expected_previous_generation",
    "readback.app_id != transaction.app_id()", "readback.deployment_fence != transaction.deployment_fence",
    "receipt phase differs from journal phase",
)))
check("core ports exports activation dispatcher and result", all(token in core_ports for token in (
    "RemoteProxyActivationDispatchPort", "RemoteProxyActivationDispatchResult",
)))
check("coordinator implements all five authenticated activation actions", all(token in coordinator for token in (
    "impl RemoteProxyActivationDispatchPort for RemoteProxyCoordinator",
    "RemoteProxyActivationAction::Prepare", "RemoteProxyActivationAction::Inspect",
    "RemoteProxyActivationAction::Commit", "RemoteProxyActivationAction::Readback",
    "RemoteProxyActivationAction::Restore",
)))
check("readback and receipt target identity are checked before returning", all(token in coordinator for token in (
    "observed.engine != transaction.engine", "observed.server_id != transaction.server_id()",
    "observed.host != transaction.host()", "result.validate_for(&activation)?",
)))
check("fixed rejection codes do not expose internal dispatcher errors", all(token in server for token in (
    '"authentication_failed"', '"replay_detected"', '"replay_store_unavailable"',
    '"dispatch_failed"', '"dispatch_timeout"',
)))

# Unit tests and docs/runner wiring.
check("unit tests cover private address and limits", all(token in server for token in (
    "private_bind_policy_rejects_public_and_unspecified_addresses", "listener_limits_have_hard_bounds",
)))
check("P11 runner executes 28g verifier and compiles it", "verify-runtime-p11-28g.py" in runner and "verify-runtime-p11-28g.py" in runner[runner.index("python3 -m py_compile"):])
check("P11.28g document states Slice 33 and engine-controller gaps", all(token in doc for token in (
    "slice 33", "not wired", "caddy", "nginx", "rust compilation", "public proxy promotion remains disabled",
)))
check("completion plan records 28h identity/key groundwork and remaining gateway/adapters", all(token in plan for token in (
    "P11.28a–28j", "private Rustls mTLS RPC listener", "durable host certificate enrollment",
    "encrypted HMAC keyring", "Slice 33", "actual remote Caddy/Nginx prepare/commit/inspect/readback/restore controllers",
)))
check("changelog records 28g without enabling public traffic", "P11.28g — Private mTLS activation listener" in changelog and "public traffic promotion" in changelog.lower())

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
