#!/usr/bin/env python3
"""Static contracts for P11.28a remote proxy transaction groundwork.

This is intentionally a source-contract gate. It does not compile Rust,
execute a proxy adapter, authenticate an mTLS session, or prove live traffic.
"""
from pathlib import Path
import hashlib
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "crates/sovereign-core/src/ports/remote_proxy.rs"
PORTS = ROOT / "crates/sovereign-core/src/ports/proxy.rs"
MOD = ROOT / "crates/sovereign-core/src/ports/mod.rs"
CADDY = ROOT / "crates/sovereign-proxy-caddy/src/lib.rs"
NGINX = ROOT / "crates/sovereign-proxy-nginx/src/lib.rs"
NGINX_RENDER = ROOT / "crates/sovereign-proxy-nginx/src/render.rs"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
DOC = ROOT / "docs/runtime/P11-28a-remote-proxy-transaction-contract.md"
CHANGELOG = ROOT / "CHANGELOG.md"

checks = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

for file in (CORE, PORTS, MOD, CADDY, NGINX, NGINX_RENDER, PLAN, DOC, CHANGELOG):
    check(f"required source exists: {file.relative_to(ROOT)}", file.is_file())

if not CORE.is_file():
    print("FAIL P11.28a source file is missing")
    sys.exit(1)

core = CORE.read_text()
ports = PORTS.read_text()
mod = MOD.read_text()
caddy = CADDY.read_text()
nginx = NGINX.read_text()
nginx_render = NGINX_RENDER.read_text()
plan = PLAN.read_text()
doc = DOC.read_text()
changelog = CHANGELOG.read_text()

# Immutable operation identity and preconditions.
check("transaction binds engine, operation UUID and proxy generation", all(x in core for x in (
    "pub operation_id: uuid::Uuid", "pub engine: ProxyEngine", "pub generation: u64",
)))
check("transaction binds expected prior generation and deployment fence", all(x in core for x in (
    "pub expected_previous_generation: u64", "pub deployment_fence: i64",
)))
check("transaction rejects non-monotonic generation and zero fence", all(x in core for x in (
    "self.deployment_fence < 1", "self.generation <= self.expected_previous_generation",
)))
check("transaction revalidates the canonical candidate digest", "candidate_digest(&self.candidate)" in core)
check("candidate includes client private-key digest but not key bytes", "pub client_key_sha256: String" in ports and "client_key_sha256" in caddy and "client_key_sha256" in nginx)
check("RemoteUpstream remains non-deserializable", "pub struct RemoteUpstream" in ports and "derive(Debug, Clone, PartialEq, Eq, serde::Serialize)" in ports.split("pub struct RemoteUpstream", 1)[0][-180:])

# Engine-specific allowlists.
check("Caddy candidate is constrained to explicit no-ambient-proxy mTLS", all(x in core for x in (
    '!= Some("none")', 'config.pointer("/handle/0/transport/tls/insecure_skip_verify").is_some()',
    '!= Some("file")',
)))
check("Caddy candidate requires exact JSON key sets and bounded timeouts", "exact_keys(config" in core and "exact_keys(&config[\"handle\"][0][\"transport\"][\"tls\"]" in core and "caddy_timeout_valid" in core)
check("Caddy TLS identity paths bind exact server and identity generation", "validate_identity_material_path(path, &candidate.upstream, filename, label)" in core)
check("Nginx candidate is bounded to exact generated 34-line template", "lines.len() != 34" in core)
check("Nginx candidate requires verification and modern TLS protocols", all(x in core for x in (
    'proxy_ssl_verify on;', 'proxy_ssl_protocols TLSv1.2 TLSv1.3;',
)))
check("Nginx upstream identifier is derived from route and mTLS paths", "expected_upstream_name" in core and "upstream_identity" in core)
check("Nginx adapter uses the same digest-derived upstream identity formula", "content_sha256(&upstream_identity)[..24]" in nginx_render)
check("Nginx test fixture expands to the exact 34-line managed-route contract grammar", False)
fixture_match = re.search(r'let template = format!\(r#"(.*?)"#\);', core, re.S)
if fixture_match:
    paths = [
        "/etc/sovereign/proxy/identities/server-uuid/7/ca.pem",
        "/etc/sovereign/proxy/identities/server-uuid/7/client.crt",
        "/etc/sovereign/proxy/identities/server-uuid/7/client.key",
    ]
    rendered = fixture_match.group(1)
    for key, value in zip(("ca_path", "cert_path", "key_path"), paths):
        rendered = rendered.replace("{" + key + "}", value)
    rendered = rendered.replace("{{", "{").replace("}}", "}")
    identity = "\0".join(("app.example.com", "10.20.30.40:9443", "agent-01.fleet.internal", *paths))
    alias = "sovereign_remote_" + hashlib.sha256(identity.encode()).hexdigest()[:24]
    rendered = rendered.replace("sovereign_remote_0123456789abcdef01234567", alias)
    lines = rendered.splitlines()
    checks[-1] = (
        "Nginx test fixture expands to the exact 34-line managed-route contract grammar",
        len(lines) == 34
        and lines[0] == "# Sovereign managed remote route; activated only through the fenced host controller."
        and lines[1] == f"upstream {alias} {{"
        and lines[11] == f"        proxy_pass https://{alias};"
        and lines[23].endswith("/ca.pem;")
        and lines[24].endswith("/client.crt;")
        and lines[25].endswith("/client.key;"),
    )
check("Nginx identity paths bind exact server and identity generation", "validate_identity_material_path(path, &candidate.upstream, filename" in core)
check("both proxy adapters populate the new identity key digest", "client_key_sha256," in caddy and "client_key_sha256," in nginx)

# Receipts, rollback, and readback.
check("receipt phases distinguish prepare, commit, restore and operator hold", all(f"{phase}," in core for phase in (
    "Prepared", "Committed", "Restored", "NeedsOperator",
)))
check("prepared receipt captures prior route presence and digest", all(x in core for x in (
    "previous_route_present", "previous_candidate_sha256", "RemoteProxyReceiptPhase::Prepared",
)))
check("later receipt must preserve immutable prepared rollback snapshot", all(x in core for x in (
    "validate_transition_from_prepared", "self.previous_config_sha256 != prepared.previous_config_sha256",
    "non-prepare proxy receipts require validation against the durable prepared receipt",
)))
check("restoration requires newer generation and exact prior route or absence", all(x in core for x in (
    "restore_generation <= transaction.generation", "self.observed_candidate_sha256.as_deref() != self.previous_candidate_sha256.as_deref()",
)))
check("readback binds app, deployment and deployment fence", all(x in core for x in (
    "pub app_id: AppId", "pub deployment_id: DeploymentId", "pub deployment_fence: i64",
    "self.app_id != transaction.app_id()", "self.deployment_fence != transaction.deployment_fence",
)))
check("lifecycle port exposes prepare, commit, readback and restore", all(x in core for x in (
    "async fn prepare_remote_route", "async fn commit_remote_route", "async fn inspect_remote_route_operation",
    "async fn readback_remote_route", "async fn restore_remote_route",
)))
check("adapter contract requires fresh identity revalidation and no-follow material checks", all(x in core for x in (
    "re-resolve the current host/deployment policy", "no-follow/private-file checks", "candidate.client_key_sha256",
)))
check("new types are exported from sovereign-core ports", "pub mod remote_proxy;" in mod and "RemoteProxyLifecyclePort" in mod and "RemoteProxyTransaction" in mod)

# Regressions and explicit non-qualification.
check("Rust regression tests cover identity substitution, restore snapshot and readback fence", all(x in core for x in (
    "caddy_candidate_rejects_unbounded_or_noncanonical_timeouts",
    "caddy_candidate_rejects_identity_path_from_another_host_or_generation",
    "nginx_candidate_rejects_identity_path_from_another_host_or_generation",
    "nginx_candidate_rejects_self_consistent_but_unbound_upstream_alias",
    "restored_receipt_must_prove_the_exact_previous_route_and_preserve_snapshot",
    "restored_receipt_proves_absence_when_no_prior_managed_route_existed",
    "readback_is_bound_to_the_exact_deployment_and_fence",
)))
check("documentation states this increment is not remote activation", all(x in doc for x in (
    "no live proxy activation is enabled", "Caddy and Nginx implementations of the lifecycle port",
    "P11.28 remains incomplete", "Slice 26 source archive",
)))
check("completion plan keeps P11.28 adapters and promotion pending", "Caddy/Nginx prepare/commit/readback/restore adapters" in plan and "remote traffic promotion remain disabled" in plan.lower())
check("changelog explicitly marks transaction contract not activated", "P11.28a remote proxy transaction contract (not activated)" in changelog)

failed = [label for label, passed in checks if not passed]
for label, passed in checks:
    print(("PASS " if passed else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
