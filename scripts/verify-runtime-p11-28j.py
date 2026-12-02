#!/usr/bin/env python3
"""P11.28j Caddy/Nginx candidate syntax-preflight source verifier.

This gate checks source contracts, Cargo metadata and test/runner wiring. It
cannot replace Rust compilation/tests or the optional real Nginx syntax smoke
check. No proxy mutation or activation is performed by this verifier.
"""
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "crates/sovereign-core/src/ports/remote_proxy.rs"
CORE_MOD = ROOT / "crates/sovereign-core/src/ports/mod.rs"
CADDY = ROOT / "crates/sovereign-proxy-caddy/src/lib.rs"
NGINX = ROOT / "crates/sovereign-proxy-nginx/src/lib.rs"
NGINX_RENDER = ROOT / "crates/sovereign-proxy-nginx/src/render.rs"
CADDY_MANIFEST = ROOT / "crates/sovereign-proxy-caddy/Cargo.toml"
NGINX_MANIFEST = ROOT / "crates/sovereign-proxy-nginx/Cargo.toml"
LOCK = ROOT / "Cargo.lock"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
RUNTIME_SMOKE = ROOT / "scripts/verify-runtime-p11-28j-nginx-runtime.py"
DOC = ROOT / "docs/runtime/P11-28j-engine-candidate-preflight.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

required = [CORE, CORE_MOD, CADDY, NGINX, NGINX_RENDER, CADDY_MANIFEST,
            NGINX_MANIFEST, LOCK, RUNNER, RUNTIME_SMOKE, DOC, PLAN, CHANGELOG]
checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

for path in required:
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not all(path.is_file() for path in required):
    for label, ok in checks:
        print(("PASS " if ok else "FAIL ") + label)
    sys.exit(1)

core = CORE.read_text()
core_mod = CORE_MOD.read_text()
caddy = CADDY.read_text()
nginx = NGINX.read_text()
nginx_render = NGINX_RENDER.read_text()
caddy_manifest = tomllib.loads(CADDY_MANIFEST.read_text())
nginx_manifest = tomllib.loads(NGINX_MANIFEST.read_text())
lock_text = LOCK.read_text()
lock = tomllib.loads(lock_text)
runner = RUNNER.read_text()
runtime_smoke = RUNTIME_SMOKE.read_text()
doc = DOC.read_text().lower()
plan = PLAN.read_text()
changelog = CHANGELOG.read_text()

# Shared preflight evidence contract.
check("shared preflight method enum contains exact Caddy and Nginx validators",
      all(token in core for token in ("pub enum RemoteProxyPreflightMethod",
      "CaddyValidateJsonV1", "NginxTestHttpV1")))
check("preflight evidence binds operation, deployment, generation, host and digests",
      all(token in core for token in ("pub struct RemoteProxyCandidatePreflight",
      "operation_sha256: String", "server_id: ServerId", "app_id: AppId",
      "deployment_id: DeploymentId", "deployment_fence: i64", "candidate_sha256: String",
      "active_config_sha256: String", "validated_at: Timestamp")))
check("preflight evidence rejects unknown serialized fields",
      "#[serde(deny_unknown_fields)]\npub struct RemoteProxyCandidatePreflight" in core)
check("preflight validation rebinds exact transaction request digest and all identities",
      all(token in core for token in ("transaction.request_sha256()?", "self.operation_sha256 != operation_sha256",
      "self.operation_id != transaction.operation_id", "self.server_id != transaction.server_id()",
      "self.app_id != transaction.app_id()", "self.deployment_id != transaction.deployment_id()",
      "self.deployment_fence != transaction.deployment_fence", "self.host != transaction.host()",
      "self.candidate_sha256 != transaction.candidate.config_sha256")))
check("method and engine cannot be substituted and validation time must be positive",
      "let method_matches = matches!" in core and "!method_matches" in core and "self.validated_at.as_secs() <= 0" in core)
check("preflight port is read-only and explicitly not a prepare/commit receipt",
      all(token in core for token in ("pub trait RemoteProxyCandidatePreflightPort",
      "async fn preflight_remote_candidate", "active-config digest is diagnostic evidence only", "receipt and worker readback")))
check("core ports module exports evidence, method and trait",
      all(token in core_mod for token in ("RemoteProxyCandidatePreflight,",
      "RemoteProxyCandidatePreflightPort,", "RemoteProxyPreflightMethod,")))
check("core tests exercise identity substitution and wrong engine/method",
      "candidate_preflight_evidence_is_bound_to_the_exact_transaction_and_engine" in core)

# Caddy implementation.
check("Caddy implements common preflight port and validates engine-bound transaction",
      "impl RemoteProxyCandidatePreflightPort for CaddyProxy" in caddy
      and "transaction.validate()?" in caddy and "transaction.engine != ProxyEngine::Caddy" in caddy)
check("Caddy preflight process-attests before and after validation",
      caddy.count("preflight_remote_upstream_support().await?") >= 2
      and "if runtime_before != runtime_after" in caddy)
check("Caddy rechecks installed client-key fingerprint",
      "installed remote upstream client private key fingerprint differs from the candidate" in caddy)
check("Caddy builds a cloned full config and prepends candidate without mutating input",
      all(token in caddy for token in ("fn config_with_remote_candidate(",
      "let mut proposed = config.clone()", "next_routes.push(transaction.candidate.config.clone())",
      "next_routes.extend(routes)")))
check("Caddy preflight rejects route-ID reuse, unknown matcher and host conflict",
      all(token in caddy for token in ("route_id == Some(transaction.candidate.route_id.as_str())",
      "Self::route_has_unparsed_host_selector(route)", "Self::host_patterns_conflict(existing, transaction.host())")))
check("Caddy requires known server and JSON route-array shape",
      all(token in caddy for token in ("/apps/http/servers/srv0", "routes are not a JSON array",
      "refusing to invent listener settings")))
check("Caddy staged config is bounded and private/exclusive/no-follow/fsynced",
      all(token in caddy for token in ("16 * 1024 * 1024", "create_new(true)",
      "options.mode(0o600)", "libc::O_CLOEXEC | libc::O_NOFOLLOW", "file.sync_all().await")))
check("Caddy uses exact admin-socket owner executable and no shell or ambient environment",
      all(token in caddy for token in ("/proc/{}/exe", ".env_clear()", ".arg(\"validate\")",
      ".arg(\"--adapter\")", ".arg(\"json\")", ".kill_on_drop(true)")))
check("Caddy validation command is explicitly time bounded",
      "Duration::from_secs(10)" in caddy[caddy.index("async fn validate_proposed_caddy_config"):caddy.index("async fn add_route_with_policy")])
check("Caddy verifies active config digest and process identity after validation",
      all(token in caddy for token in ("Caddy active config changed during remote candidate preflight",
      "Caddy admin process changed during remote candidate preflight")))
check("Caddy removes private staging file before returning validation result",
      "let _ = tokio::fs::remove_file(&path).await;\n        validation?;" in caddy)
check("Caddy private-key read buffer is zeroizing from initial allocation",
      "Result<zeroize::Zeroizing<Vec<u8>>, AppError>" in caddy
      and "Zeroizing::new(Vec::with_capacity(max_bytes.saturating_add(1)))" in caddy
      and "read_to_end(&mut *bytes)" in caddy)
check("Caddy lockfile includes direct adapter dependencies",
      all(name in lock["package"][next(i for i,p in enumerate(lock["package"]) if p["name"] == "sovereign-proxy-caddy")]["dependencies"]
          for name in ("hex", "libc", "sha2", "uuid", "zeroize")))

# Nginx implementation.
check("Nginx implements the shared preflight port with typed engine validation",
      "impl RemoteProxyCandidatePreflightPort for NginxProxy" in nginx
      and "transaction.engine != ProxyEngine::Nginx" in nginx)
check("Nginx preflight revalidates client key fingerprint and bounds candidate text",
      all(token in nginx for token in ("installed remote upstream client private key fingerprint differs from the candidate",
      "text.len() > 128 * 1024", "!text.is_ascii()")))
check("Nginx takes cross-process mutation lock and requires a current managed config",
      all(token in nginx for token in ("let _lock = self.acquire_mutation_lock()?",
      "Nginx remote candidate preflight requires an established Sovereign active-generation config",
      "self.verify_active_generation(current).await?")))
check("Nginx checks host overlap against active managed routes",
      "nginx_host_patterns_conflict(&route.host, transaction.host())" in nginx
      and "fn nginx_host_patterns_conflict" in nginx_render + nginx)
check("Nginx validates exact renderer snippet in a standalone HTTP configuration",
      all(token in nginx for token in ("worker_processes 1;\\nerror_log stderr;\\nevents",
      "http {{\\n{text}\\n}}", "render_remote_route_conf")))
check("Nginx uses configured executable, -t and private staging file",
      all(token in nginx for token in ("Command::new(&self.nginx_binary)",
      '.arg("-t")', '.arg("-c")', '.arg("-p")',
      'write_private_temp_file("remote-proxy-preflight", &test_config)')))
check("Nginx preflight is bounded and killed on timeout",
      "Duration::from_secs(10)" in nginx[nginx.index("pub async fn preflight_remote_candidate"):nginx.index("fn nginx_host_patterns_conflict")]
      and ".kill_on_drop(true)" in nginx)
check("Nginx verifies live config digest and loaded generation after test",
      all(token in nginx for token in ("Nginx active config changed during remote candidate preflight",
      "self.verify_active_generation(current).await?")))
check("Nginx removes staging file and does not rename or reload candidate",
      "remove_file(&test_path).await" in nginx
      and "rename(&test_path" not in nginx
      and "-s" not in nginx[nginx.index("pub async fn preflight_remote_candidate"):nginx.index("fn nginx_host_patterns_conflict")])
check("Nginx identity files are zeroizing from bounded allocation",
      "Result<Zeroizing<Vec<u8>>, AppError>" in nginx
      and "Zeroizing::new(Vec::with_capacity(max_bytes.saturating_add(1)))" in nginx
      and "read_to_end(&mut *bytes)" in nginx)
check("Nginx test calls configured renderer path and preserves live config",
      "remote_candidate_preflight_runs_nginx_test_without_mutating_live_routes" in nginx
      and "std::fs::read(conf_dir.join(LIVE_VHOSTS)).ok(), before" in nginx)
check("Nginx lockfile reconciles direct dev uuid dependency",
      "uuid" in lock["package"][next(i for i,p in enumerate(lock["package"]) if p["name"] == "sovereign-proxy-nginx")]["dependencies"])

# Actual optional integration smoke path and project documentation.
check("optional Nginx runtime smoke test extracts renderer template and invokes nginx -t",
      all(token in runtime_smoke for token in ("render_remote_route_conf", "openssl", "nginx",
      "nginx", "-t", "subprocess.run", "proxy_ssl_verify on;")))
check("P11 runner executes 28j source gate and includes it in py_compile list",
      "verify-runtime-p11-28j.py" in runner
      and "verify-runtime-p11-28j.py" in runner[runner.index("python3 -m py_compile"):])
check("P11 runner conditionally invokes actual Nginx smoke when Nginx/OpenSSL exist",
      "verify-runtime-p11-28j-nginx-runtime.py" in runner
      and "command -v nginx" in runner and "command -v openssl" in runner)
check("28j documentation records method binding and read-only limitation",
      all(token in doc for token in ("candidate syntax", "request_sha256", "not persisted as a prepared receipt",
      "does not alter live state", "not a `remoteproxyreceipt`", "standalone", "slice 33", "public proxy promotion must remain disabled")))
check("completion plan records 28j syntax preflight and still-pending live controllers",
      "P11.28a–28j groundwork" in plan and "engine-specific non-mutating syntax preflight" in plan
      and "actual remote Caddy/Nginx prepare/commit/inspect/readback/restore controllers" in plan)
check("changelog records P11.28j but does not claim activation",
      "P11.28j engine-specific candidate syntax preflight (not activated)" in changelog
      and "no remote host-controller prepare/commit" in changelog
      and "public traffic promotion remains disabled" in changelog.lower())

failed = [label for label, ok in checks if not ok]
for label, ok in checks:
    print(("PASS " if ok else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
