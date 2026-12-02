#!/usr/bin/env python3
"""P11.28k source and metadata verifier.

This verifier checks the durable host controller and Caddy engine adapter
contracts. It cannot replace Rust compilation/tests or a live Caddy daemon.
It intentionally verifies that Nginx is not claimed as an engine controller.
"""
from pathlib import Path
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "crates/sovereign-core/src/ports/remote_proxy.rs"
CORE_MOD = ROOT / "crates/sovereign-core/src/ports/mod.rs"
CADDY = ROOT / "crates/sovereign-proxy-caddy/src/lib.rs"
NGINX = ROOT / "crates/sovereign-proxy-nginx/src/lib.rs"
HOST = ROOT / "crates/sovereign-proxy-host-controller/src/lib.rs"
HOST_MANIFEST = ROOT / "crates/sovereign-proxy-host-controller/Cargo.toml"
SNAPSHOT_COORD = ROOT / "crates/sovereign-proxy-snapshot/src/remote_proxy_coordinator.rs"
WORKSPACE = ROOT / "Cargo.toml"
LOCK = ROOT / "Cargo.lock"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
DOC = ROOT / "docs/runtime/P11-28k-host-controller-caddy-engine.md"
CHANGELOG = ROOT / "CHANGELOG.md"

core = CORE.read_text()
core_mod = CORE_MOD.read_text()
caddy = CADDY.read_text()
nginx = NGINX.read_text()
host = HOST.read_text()
snapshot_coord = SNAPSHOT_COORD.read_text()
runner = RUNNER.read_text()
plan = PLAN.read_text()
doc = DOC.read_text()
changelog = CHANGELOG.read_text()
workspace = tomllib.loads(WORKSPACE.read_text())
manifest = tomllib.loads(HOST_MANIFEST.read_text())
lock = tomllib.loads(LOCK.read_text())

checks = []
def check(label, condition):
    checks.append((label, bool(condition)))

# Core typed engine boundary.
check("core exposes zeroizing exact prior engine snapshot", all(token in core for token in (
    "pub struct RemoteProxyEngineSnapshot", "Zeroizing<Vec<u8>>", "config_sha256: String",
    "active_generation: u64", "previous_route_present: bool", "previous_candidate_sha256: Option<String>")))
check("snapshot Debug redacts captured configuration", all(token in core for token in (
    "impl std::fmt::Debug for RemoteProxyEngineSnapshot", '.field("config", &"[REDACTED]")')))
check("core engine observation carries generation and route digest", all(token in core for token in (
    "pub struct RemoteProxyEngineObservation", "active_generation: u64", "route_present: bool",
    "candidate_sha256: Option<String>")))
check("engine port defines capture, preflight, commit, readback and restore", all(token in core for token in (
    "pub trait RemoteProxyEnginePort", "capture_remote_route_state", "preflight_remote_route",
    "commit_remote_route_generation", "readback_remote_route_generation", "restore_remote_route_generation")))
check("engine port documentation requires CAS, atomic publish and worker readback", all(token in core for token in (
    "cross-process mutation lock", "generation CAS", "atomic publication/reload", "independent worker readback")))
check("core ports module exports engine snapshot, observation and port", all(token in core_mod for token in (
    "RemoteProxyEngineSnapshot", "RemoteProxyEngineObservation", "RemoteProxyEnginePort")))

# Host controller crate and dependency closure.
check("host controller is a workspace member", '"crates/sovereign-proxy-host-controller"' in WORKSPACE.read_text())
check("host controller manifest declares required dependencies", all(dep in manifest["dependencies"] for dep in (
    "async-trait", "hex", "sha2", "tokio", "uuid", "zeroize", "sovereign-core", "sovereign-proxy-snapshot")))
packages = {pkg["name"]: pkg for pkg in lock["package"]}
check("Cargo.lock contains host controller with exact dependency closure", "sovereign-proxy-host-controller" in packages and set(
    packages.get("sovereign-proxy-host-controller", {}).get("dependencies", [])) == {
        "async-trait", "hex", "sha2", "sovereign-core", "sovereign-proxy-snapshot", "tokio", "uuid", "zeroize"})
check("host controller denies unsafe code and redacts captured bytes", "#![deny(unsafe_code)]" in host
      and "previous_config_snapshot" in host and "finish_non_exhaustive()" in host)
check("host controller composes host-local journal, encrypted snapshot store and engine port", all(token in host for token in (
    "Arc<dyn RemoteProxyJournalPort>", "Arc<SnapshotStore>", "Arc<dyn RemoteProxyEnginePort>",
    "persist_prepared_with_snapshot")))
check("host controller validates transaction and exact selected engine", all(token in host for token in (
    "fn validate_transaction", "transaction.validate()?", "self.engine.engine() != transaction.engine")))
check("host controller fences intent before engine capture", host.index("begin_remote_proxy_operation(transaction)") < host.index("claim(transaction.operation_id)") < host.index("capture_remote_route_state(transaction)"))
check("host controller bounds host lease and snapshot lock", all(token in host for token in (
    "MAX_LEASE_SECONDS: u32 = 300", "(5..=MAX_LEASE_SECONDS)", "Duration::from_secs(30)")))
check("host controller requires capture generation and digest consistency", all(token in host for token in (
    "state.active_generation != transaction.expected_previous_generation", "validate_sha256(&state.config_sha256",
    "preflight.active_config_sha256 != state.config_sha256")))
check("host controller pins encrypted snapshot before prepared journal receipt", host.index("persist_prepared_with_snapshot(") < host.rindex("Ok(RemoteProxyPrepareResult"))
check("snapshot store read errors are explicitly converted to storage errors", all(token in host for token in (
    ".map_err(join_error)?", ".map_err(|error| AppError::Storage(error.to_string()))?")))
check("commit verifies the journal-bound encrypted snapshot before engine mutation", host.index("self.verify_snapshot(&claimed.transaction") < host.index("self.engine.commit_remote_route_generation"))
check("commit reconciles exact already-active candidate without a duplicate mutation", all(token in host for token in (
    "observed.active_generation == claimed.transaction.generation", "observed.route_present",
    "observed.candidate_sha256.as_deref() == Some(claimed.transaction.candidate.config_sha256.as_str())")))
check("host inspection is read-only and observes the engine for unresolved Prepared rows", all(token in host for token in (
    "async fn inspect_remote_route_operation", "self.engine.readback_remote_route_generation(transaction).await?")))
check("inspection synthesizes Committed only for exact active generation and candidate", all(token in host for token in (
    "RemoteProxyReceiptPhase::Committed", "observed.active_generation == transaction.generation",
    "observed.candidate_sha256.as_deref() == Some(transaction.candidate.config_sha256.as_str())")))
check("inspection retains Prepared only when exact previous generation/route are observed", all(token in host for token in (
    "observed.active_generation == transaction.expected_previous_generation",
    "observed.route_present == prepared.previous_route_present",
    "observed.candidate_sha256 == prepared.previous_candidate_sha256")))
check("inspection returns NeedsOperator for out-of-band or ambiguous engine state", "RemoteProxyReceiptPhase::NeedsOperator" in host and "observed.active_generation" in host)
check("restore re-verifies host journal snapshot reference before engine restore", all(token in host for token in (
    "host restore snapshot ID is missing", "self.verify_snapshot(transaction, snapshot_id, snapshot_sha).await?",
    "snapshot reference differs from immutable prepared receipt")))
check("restore requires exact candidate generation and exact prior-state readback", all(token in host for token in (
    "active.active_generation != expected_active_generation", "restore_remote_route_generation(",
    "restored.route_present != prepared_receipt.previous_route_present",
    "restored.candidate_sha256 != prepared_receipt.previous_candidate_sha256")))
check("host snapshot read and verify are moved off async executor", all(token in host for token in (
    "tokio::task::spawn_blocking(move || store.read(identity))", "tokio::task::spawn_blocking(move || store.verify(identity, &expected))")))

# Coordinator identity-bound readback and recovery.
check("host-controller readback is bound to the full immutable transaction", "async fn readback_remote_route(\n        &self,\n        transaction: &RemoteProxyTransaction" in snapshot_coord)
check("coordinator uses transaction-bound host readback for commit, restore and recovery", snapshot_coord.count("readback_remote_route(&") >= 5 and "claimed.transaction.server_id()" not in snapshot_coord)
check("coordinator requires terminal receipt plus independent exact readback before finish", all(token in snapshot_coord for token in (
    "receipt.validate_transition_from_prepared", "readback.validate_committed", "finish_remote_proxy_operation")))

# Caddy concrete engine implementation.
check("Caddy implements RemoteProxyEnginePort", "impl RemoteProxyEnginePort for CaddyProxy" in caddy)
check("Caddy capture binds full bounded root config and route state", all(token in caddy for token in (
    "capture_remote_engine_state", "CADDY_ROOT_CONFIG_PATH", "16 * 1024 * 1024",
    "config_sha256: hex::encode(sha2::Sha256::digest(&encoded))", "remote_route_observation")))
check("Caddy has a distinct remote generation marker namespace", all(token in caddy for token in (
    "SOVEREIGN_REMOTE_GENERATION_MARKER_PREFIX", "remote_server_generation_marker",
    "parse_remote_server_generation_marker")))
check("Caddy validates remote marker digest against exact routes array", all(token in caddy for token in (
    "let actual_digest = Self::caddy_routes_digest(routes)?", "marker_digest != actual_digest",
    "Caddy remote generation content")))
check("Caddy distinguishes local and remote generation marker parsers", all(token in caddy for token in (
    "parse_server_generation_marker(value)", "parse_remote_server_generation_marker(value)")))
check("Caddy commit recognizes exact already-active candidate before syntax preflight", caddy.index("let initial = self.remote_route_observation") < caddy.index("let proof = self.preflight_remote_candidate(transaction).await?"))
check("Caddy commit reruns candidate syntax preflight and validates evidence", all(token in caddy for token in (
    "let proof = self.preflight_remote_candidate(transaction).await?", "proof.validate_for(transaction)?")))
check("Caddy commit binds syntax preflight to exact active config digest", all(token in caddy for token in (
    "active_digest != proof.active_config_sha256", "Caddy config changed after syntax preflight")))
check("Caddy commit uses root ETag conditional PATCH", all(token in caddy for token in (
    "header(reqwest::header::IF_MATCH, etag)", "remote proxy candidate commit")))
check("Caddy commit verifies same admin process before/after mutation", all(token in caddy for token in (
    "let runtime_before = self.preflight_remote_upstream_support().await?",
    "let runtime_after = self.preflight_remote_upstream_support().await?",
    "Caddy admin process changed during remote proxy commit")))
check("Caddy commit reads back exact candidate and generation", all(token in caddy for token in (
    "observed.active_generation != transaction.generation", "observed.candidate_sha256.as_deref() != Some(transaction.candidate.config_sha256.as_str())")))
check("Caddy readback re-attests process identity around Admin API read", all(token in caddy for token in (
    "readback_remote_route_generation", "Caddy admin process changed during remote route readback")))
check("Caddy restore checks exact candidate-derived server before replacing", all(token in caddy for token in (
    "active_server != expected_server", "Caddy server changed after remote prepare",
    "remote proxy restore")))
check("Caddy restore writes newer remote generation and checks prior route/absence", all(token in caddy for token in (
    "remote_server_generation_marker(restore_generation", "prior_observation.active_generation != restore_generation",
    "previous_routes", "route.is_some()")))
check("Caddy route replacement remains fail-closed for existing host conflicts", all(token in caddy for token in (
    "Caddy remote route ownership", "Self::host_patterns_conflict(existing, transaction.host())")))
check("Caddy tests cover remote marker namespace and stale route digest", all(token in caddy for token in (
    "remote_generation_marker_binds_the_exact_remote_route_array",
    "remote and local generation ownership namespaces must not overlap",
    "route mutation without a generation-marker update must fail closed")))

# This document is an immutable description of the 28k slice. The live tree
# now contains the 28l Nginx implementation; keep both historical and current
# claims independently checked.
check("P11.28k historical record correctly states Nginx was not yet implemented", all(token in doc for token in (
    "does **not** yet implement", "remote mTLS routes",
    "raw text appending is intentionally not used")))
check("current Nginx adapter implements RemoteProxyEnginePort in the later 28l increment",
      "RemoteProxyEnginePort for NginxProxy" in nginx)

# Docs, changelog, runner, workspace and metadata.
check("P11.28k doc records host controller and Caddy/Nginx distinction", all(token in doc for token in (
    "RemoteProxyHostControllerPort", "Caddy", "Nginx", "Slice 33", "Public route promotion stays disabled")))
check("completion plan records 28k implementation and current qualification limits", all(token in plan for token in (
    "P11.28k progress", "sovereign-proxy-host-controller", "Nginx is not yet an engine controller",
    "Caddy is absent", "Slice 33/P11.27b gateway source was not supplied")))
check("changelog records P11.28k as not activated and keeps public promotion disabled", all(token in changelog for token in (
    "P11.28k durable host controller and Caddy engine adapter (not activated)",
    "Nginx has no `RemoteProxyEnginePort` implementation", "public traffic promotion remains disabled")))
check("P11 runner executes focused 28k verifier", "verify-runtime-p11-28k.py" in runner)
check("P11 runner py-compiles focused 28k verifier", "scripts/verify-runtime-p11-28k.py" in runner[runner.index("python3 -m py_compile"):])
check("workspace Cargo metadata parses and host controller is listed", "crates/sovereign-proxy-host-controller" in workspace["workspace"]["members"])
check("host controller lockfile dependency list is complete and sorted", packages.get("sovereign-proxy-host-controller", {}).get("dependencies", []) == sorted(
    packages.get("sovereign-proxy-host-controller", {}).get("dependencies", [])))

failed = [label for label, ok in checks if not ok]
for label, ok in checks:
    print(("PASS " if ok else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
