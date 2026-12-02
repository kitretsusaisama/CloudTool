#!/usr/bin/env python3
"""P11.28l Nginx typed mixed-route and remote engine source verifier.

This checks source contracts, Cargo metadata, runner wiring, and documentation.
It does not replace Rust compilation/tests or live Nginx engine mutation.
"""
from pathlib import Path
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
RENDER = ROOT / "crates/sovereign-proxy-nginx/src/render.rs"
NGINX = ROOT / "crates/sovereign-proxy-nginx/src/lib.rs"
CORE = ROOT / "crates/sovereign-core/src/ports/proxy.rs"
MANIFEST = ROOT / "crates/sovereign-proxy-nginx/Cargo.toml"
LOCK = ROOT / "Cargo.lock"
RUNNER = ROOT / "scripts/verify-runtime-p11.sh"
RUNTIME = ROOT / "scripts/verify-runtime-p11-28l-nginx-runtime.py"
DOC = ROOT / "docs/runtime/P11-28l-typed-nginx-remote-engine.md"
PLAN = ROOT / "docs/runtime/P11-end-to-end-completion-plan.md"
CHANGELOG = ROOT / "CHANGELOG.md"

required = [RENDER, NGINX, CORE, MANIFEST, LOCK, RUNNER, RUNTIME, DOC, PLAN, CHANGELOG]
checks: list[tuple[str, bool]] = []
def check(label: str, condition: bool) -> None:
    checks.append((label, bool(condition)))

for path in required:
    check(f"required artifact exists: {path.relative_to(ROOT)}", path.is_file())
if not all(path.is_file() for path in required):
    for label, ok in checks:
        print(("PASS " if ok else "FAIL ") + label)
    sys.exit(1)

render = RENDER.read_text()
nginx = NGINX.read_text()
core = CORE.read_text()
manifest = tomllib.loads(MANIFEST.read_text())
lock = tomllib.loads(LOCK.read_text())
runner = RUNNER.read_text()
runtime = RUNTIME.read_text()
doc = DOC.read_text().lower()
plan = PLAN.read_text().lower()
changelog = CHANGELOG.read_text()

# Typed mixed route model and canonical representation.
check("Nginx typed remote route record carries transaction, generation and presence",
      all(token in render for token in (
          "struct NginxRemoteRouteRecord", "transaction: RemoteProxyTransaction",
          "active_generation: u64", "route_present: bool")))
check("remote record and manifest reject unknown serialized fields",
      render.count("#[serde(deny_unknown_fields)]") >= 2)
check("manifest has explicit schema version and bounded route count",
      all(token in render for token in ("struct NginxRemoteRouteManifest", "schema_version: u16",
          "MAX_REMOTE_ROUTE_RECORDS: usize = 2048")))
check("renderer accepts local routes and typed remote records together",
      "fn render_conf_with_remote_routes(" in render and "render_conf_with_remote_routes(routes, &[], generation)" in render)
check("renderer validates every remote transaction and exact Nginx engine",
      "record.transaction.validate()?" in render and "record.transaction.engine != ProxyEngine::Nginx" in render)
check("renderer rejects duplicate remote host records",
      "remote route manifest contains duplicate host records" in render)
check("renderer rejects wildcard/exact cross-owner conflicts for active routes",
      "host_patterns_conflict(local_host, record.transaction.host())" in render and "local route" in render)
check("tombstone records remain in manifest but do not render public server blocks",
      "A tombstone emits no" in render and "if record.route_present" in render)
check("remote candidate text is present, bounded and ASCII before rendering",
      all(token in render for token in ("remote route rendered text is empty, oversized or non-ASCII", "text.len() > 128 * 1024")))
check("manifest serialized bytes are capped at 2 MiB before base64 expansion",
      "MAX_REMOTE_MANIFEST_BYTES: usize = 2 * 1024 * 1024" in render and "manifest_json.len() > MAX_REMOTE_MANIFEST_BYTES" in render)
check("complete managed config is capped at 16 MiB",
      "MAX_NGINX_MANAGED_CONFIG_BYTES: usize = 16 * 1024 * 1024" in render and "rendered.len() > MAX_NGINX_MANAGED_CONFIG_BYTES" in render)
check("manifest is stored in bounded multi-line provenance chunks",
      all(token in render for token in ("REMOTE_MANIFEST_HEADER", "REMOTE_MANIFEST_CONT_HEADER",
          "REMOTE_MANIFEST_CHUNK_BYTES: usize = 3000", "render_remote_manifest_header(&manifest_b64)")))
check("manifest parser reassembles continuations under a strict encoded-size bound",
      all(token in nginx for token in ("strip_prefix(REMOTE_MANIFEST_CONT_HEADER)",
          "continuation precedes its header", "MAX_REMOTE_MANIFEST_BASE64_BYTES", "encoded.push_str(value)")))
check("Rust regression round-trips the full-bound chunked manifest and rejects oversized input",
      all(token in render for token in ("mod remote_manifest_header_tests", "manifest_header_wraps_the_full_bound",
          "MAX_REMOTE_MANIFEST_BASE64_BYTES + 4", "line.len() < 4096")))
check("manifest body is canonicalized and deterministic by host ordering",
      "remote_records.sort_by(|a, b| a.transaction.host().cmp(b.transaction.host()))" in render)

# Worker proof and tombstone semantics.
check("per-host probe is bound to complete SHA-256 hostname token",
      "let token = content_sha256(host);" in render and "/__sovereign_remote_generation/{token}" in render)
check("per-host probe server binds to IPv4 loopback reserved port 20191",
      "REMOTE_GENERATION_PROBE_PORT: u16 = 20191" in render and "listen 127.0.0.1:{REMOTE_GENERATION_PROBE_PORT}" in render)
check("probe response exposes generation, route presence and candidate digest",
      all(token in render for token in ("generation", "route_present", "candidate_sha256")))
check("tombstone probe returns explicit false/null state",
      "serde_json::Value::Null" in render and '"route_present": record.route_present' in render)
check("Nginx probe port is reserved from workload upstreams",
      "20191, // Nginx loopback-only remote-route generation probe" in core)
check("runtime reader uses full host token matching renderer",
      "format!(\"/__sovereign_remote_generation/{token}\")" in nginx and "&token[..32]" not in nginx)
check("runtime probe requires attested loopback listener before and after read",
      all(token in nginx for token in ("active_probe_listener_inode(address, executable)",
          "listener changed during readback", "remote-generation probe must be loopback")))
check("remote probe HTTP framing is bounded and strict",
      all(token in nginx for token in ("> 4096", "repeated Content-Length", "transfer encoding", "Content-Length is malformed")))
check("worker readback validates candidate digest and tombstone consistency",
      all(token in nginx for token in ("route identity is inconsistent", "loaded worker remote route differs from the typed on-disk manifest")))

# Parser, manifest migration and preservation through local reconcile.
check("live config read rejects empty and oversized files before allocation",
      "metadata.len() > MAX_NGINX_MANAGED_CONFIG_BYTES as u64" in nginx and "body.len() as u64 != metadata.len()" in nginx)
check("legacy config without remote manifest is readable but marked unsupported",
      "let remote_manifest_supported = remote_manifest_b64.is_some()" in nginx and "None => Vec::new()" in nginx)
check("manifest parser bounds decoded bytes and rejects unknown fields via manifest type",
      "bytes.len() > MAX_REMOTE_MANIFEST_BYTES" in nginx and "NginxRemoteRouteManifest" in nginx)
check("canonical re-render must exactly reproduce file and manifest",
      "canonical != body" in nginx and "canonical typed local/remote route model" in nginx)
check("local candidate reconciliation carries forward every remote record",
      "let remote_routes = previous.as_ref().map(|live| live.remote_routes.as_slice()).unwrap_or(&[]);" in nginx and
      "render_conf_with_remote_routes(routes, remote_routes, generation)" in nginx)
check("remote activation refuses legacy files until a typed manifest upgrade",
      "typed remote manifest format" in nginx and "local route reconciliation to upgrade" in nginx)
check("local application route parser excludes remote HTTPS upstreams",
      'strip_prefix("proxy_pass http://")' in render and 'strip_prefix("proxy_pass https://")' not in render)

# Nginx remote engine adapter and lifecycle.
check("Nginx production and test constructors declare the per-host remote probe address", "remote_probe_addr: Option<SocketAddr>" in nginx and "remote_probe_addr: Some(SocketAddr::from(([127, 0, 0, 1], REMOTE_GENERATION_PROBE_PORT)))" in nginx and "remote_probe_addr: None" in nginx)
check("per-line manifest chunks stay below the tested Nginx parser buffer", "REMOTE_MANIFEST_CHUNK_BYTES: usize = 3000" in render and "base64 Nginx manifest chunk" in render and "Exercise the full 2 MiB decoded manifest limit" in runtime)
check("Nginx implements the shared remote engine port",
      "impl RemoteProxyEnginePort for NginxProxy" in nginx)
check("adapter captures exact previous config as zeroizing snapshot",
      all(token in nginx for token in ("capture_remote_route_state", "Zeroizing::new(live.body.as_bytes().to_vec())",
          "previous_route_present", "previous_candidate_sha256")))
check("adapter preflight binds current per-host generation and full config digest",
      all(token in nginx for token in ("preflight_remote_candidate", "current_remote_generation != transaction.expected_previous_generation",
          "active_config_sha256", "Nginx config changed after remote preflight")))
check("adapter validates Nginx full candidate before atomic publication",
      all(token in nginx for token in ("apply_rendered_candidate_locked", '.arg("-t")', 'tokio::fs::rename(&tmp, &path)')))
check("adapter increments global file generation independently from per-host generation",
      "next_local_generation(current.generation)" in nginx and "active_generation: transaction.generation" in nginx)
check("commit mutation is protected by cross-process mutation lock",
      "let _lock = self.acquire_mutation_lock()?;" in nginx and "flock(file.as_raw_fd(), lock_mode)" in nginx)
check("commit checks per-host CAS before replacing only the target remote record",
      "observed_generation != transaction.expected_previous_generation" in nginx and
      'remote_routes.retain(|record| record.transaction.host() != transaction.host())' in nginx)
check("commit performs target worker generation readback after reload",
      "self.verify_remote_probe_record(transaction.host(), applied).await?" in nginx)
check("readback checks worker and typed manifest before returning observation",
      "async fn readback_remote_route_generation" in nginx and "self.verify_remote_probe_record(transaction.host(), record).await?" in nginx)
check("restore is generation-CAS guarded and uses exact prior encrypted snapshot bytes",
      all(token in nginx for token in ("async fn restore_remote_route_generation", "expected_active_generation != transaction.generation",
          "previous_config_snapshot.len() > 16 * 1024 * 1024", "parse_live_provenance(snapshot_text)")))
check("restore preserves unrelated current remote routes and local routes",
      all(token in nginx for token in ("Preserve all other local and remote route owners", "current.remote_routes.iter()",
          "render_conf_with_remote_routes(&current.routes, &remote_routes")))
check("restore prior route absence is represented by a new-generation tombstone",
      all(token in nginx for token in ("route_present: false", "restored.active_generation = restore_generation",
          "did not persist its route tombstone")))
check("restore checks exact worker generation/presence after reload",
      "restored_record.active_generation != restore_generation || restored_record.route_present != route_present" in nginx)
check("candidate preflight checks identity fingerprint and does not mutate live config",
      all(token in nginx for token in ("client_key_sha256 != transaction.candidate.client_key_sha256",
          "Nginx active config changed during remote candidate preflight", "NginxTestHttpV1")))

# Cargo and CI artifacts.
check("Nginx manifest declares base64 for manifest encoding",
      manifest["dependencies"].get("base64") == {"workspace": True})
packages = {pkg["name"]: pkg for pkg in lock["package"]}
check("Cargo.lock has the base64 dependency in Nginx closure",
      "base64" in packages.get("sovereign-proxy-nginx", {}).get("dependencies", []))
check("Nginx lockfile dependencies are sorted and unique",
      packages.get("sovereign-proxy-nginx", {}).get("dependencies", []) == sorted(set(packages.get("sovereign-proxy-nginx", {}).get("dependencies", []))))
check("focused 28l verifier is wired into P11 runner",
      "verify-runtime-p11-28l.py" in runner and "verify-runtime-p11-28l.py" in runner[runner.index("python3 -m py_compile"):])
check("mixed Nginx runtime smoke is wired into P11 runner",
      "verify-runtime-p11-28l-nginx-runtime.py" in runner)
check("mixed Nginx smoke extracts actual Rust remote renderer template",
      "render_remote_route_conf" in runtime and "r#" in runtime and "nginx, \"-t\"" in runtime)
check("mixed smoke covers local plus remote route and tombstone probe configs",
      all(token in runtime for token in ("local.example.com", "route_present", "tombstone_config", "20191", "20190")))

# Unit tests and docs.
check("Rust regression exercises local reconciliation preserving remote manifest",
      all(token in nginx for token in ("next_local_reconcile", "preserved_remote", "remote_record.clone()")))
check("Rust regression exercises exact and wildcard hostname collision rejection",
      'DesiredRoute::new("preflight.example.com", 8080)' in nginx and 'DesiredRoute::new("*.example.com", 8080)' in nginx)
check("Rust regression exercises full 64-hex worker path and route tombstone",
      all(token in nginx for token in ("remote_probe_path(transaction.host())", "tombstone_conf", '"route_present\\":false')))
check("P11.28l doc describes typed manifest and Nginx engine lifecycle",
      all(token in doc for token in ("typed mixed-route", "remoteproxyengineport", "tombstone", "generation-cas")))
check("P11.28l doc distinguishes syntax smoke from live mutation and compilation",
      all(token in doc for token in ("does not execute rust rendering", "nginx -t", "no live nginx engine mutation test", "does not enable public traffic promotion")))
check("completion plan records P11.28l and remaining compensation/integration boundary",
      all(token in plan for token in ("p11.28l progress", "nginxproxy", "post-terminal compensation", "slice 33/p11.27b")))
check("changelog records 28l implementation and current qualification limits",
      "p11.28l" in changelog.lower() and "remoteproxyengineport" in changelog.lower() and "public traffic promotion remains disabled" in changelog.lower())

failed = [label for label, ok in checks if not ok]
for label, ok in checks:
    print(("PASS " if ok else "FAIL ") + label)
print(f"SUMMARY {len(checks) - len(failed)} PASS / {len(failed)} FAIL")
if failed:
    sys.exit(1)
