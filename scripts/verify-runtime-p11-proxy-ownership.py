#!/usr/bin/env python3
"""Static source-contract checks for proxy mutation ownership parity."""
from pathlib import Path
import tomllib

ROOT = Path(__file__).resolve().parents[1]
NGINX = (ROOT / "crates/sovereign-proxy-nginx/src/lib.rs").read_text()
NGINX_RENDER = (ROOT / "crates/sovereign-proxy-nginx/src/render.rs").read_text()
NGINX_CARGO = (ROOT / "crates/sovereign-proxy-nginx/Cargo.toml").read_text()
ROOT_CARGO = tomllib.loads((ROOT / "Cargo.toml").read_text())
LOCK = (ROOT / "Cargo.lock").read_text()
DOC = (ROOT / "docs/runtime/P11-remote-upstream-candidate.md").read_text()
GATE = (ROOT / "scripts/verify-runtime-p11.sh").read_text()

checks = [
    ("Nginx adapter uses a persistent per-config-dir lock file", 'const MUTATION_LOCK: &str = ".vhosts.lock"' in NGINX),
    ("Nginx configuration locks use kernel flock, not process-local mutex", "nix::fcntl::flock(file.as_raw_fd(), lock_mode)" in NGINX and "LockExclusiveNonblock" in NGINX and "LockSharedNonblock" in NGINX),
    ("Nginx lock rejects unsafe config directories", "directory.file_type().is_symlink()" in NGINX and "directory.mode() & 0o022 != 0" in NGINX),
    ("Nginx lock file is no-follow, owner-only and single-link", "libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK" in NGINX and "metadata.nlink() != 1" in NGINX and "metadata.permissions().mode() & 0o7777 != 0o600" in NGINX),
    ("all Nginx route writer entry points acquire the same lock", NGINX.count("self.acquire_mutation_lock()?") >= 4),
    ("Nginx live file must be regular and non-symlink", "metadata.file_type().is_symlink() || !metadata.is_file()" in NGINX),
    ("Nginx provenance header binds generation and route count", '"# generation: "' in NGINX and '"# route_count: "' in NGINX),
    ("Nginx live content is authenticated by its SHA-256 header", "content_sha256(rendered_body) != digest" in NGINX),
    ("Nginx live route census rejects a mismatched count", "routes.len() != route_count" in NGINX),
    ("unrecognized or malformed Nginx config is not treated as empty routes", "Nginx live config is not owned by Sovereign" in NGINX and "has no Sovereign provenance header" in NGINX),
    ("Nginx stale generations are rejected", '"Nginx route generation"' in NGINX and "requested_generation < current_generation" in NGINX),
    ("same-generation divergent Nginx content is rejected", '"Nginx route generation content"' in NGINX and "requested_generation == current_generation" in NGINX),
    ("same-generation identical Nginx candidate is idempotent", "current.is_some_and(|live| live.body == candidate)" in NGINX),
    ("public Nginx apply rejects generation zero", '"Nginx route generation must be positive"' in NGINX),
    ("legacy Nginx add/remove only write generation zero before takeover", "self.apply_candidate_locked(0, &routes).await" in NGINX and "self.apply_candidate_locked(0, &remaining).await" in NGINX and NGINX.count("ensure_legacy_mutation_mode(live.as_ref())?") == 2),
    ("Nginx apply_candidate serializes generation read and write", "let _lock = self.acquire_mutation_lock()?;\n        self.apply_candidate_locked(generation, routes).await" in NGINX),
    ("Nginx tests the exact candidate inside a standalone HTTP context", '"worker_processes 1;\\nerror_log stderr;\\nevents {{ worker_connections 128; }}\\nhttp {{\\n{conf}\\n}}\\n"' in NGINX and '.arg("-c")\n            .arg(&test_path)' in NGINX),
    ("obsolete unused NGINX_SOVEREIGN_CANDIDATE bypass is removed", '.env("NGINX_SOVEREIGN_CANDIDATE"' not in NGINX),
    ("Nginx candidate temp files use exclusive creation and no-follow", "create_new(true)" in NGINX and "libc::O_CLOEXEC | libc::O_NOFOLLOW" in NGINX),
    ("Nginx file and directory are synced before activation", "file.sync_all().await" in NGINX and "sync_conf_dir().await" in NGINX),
    ("failed Nginx reload restores the previous file and reloads it", "restore_previous_config(previous.as_ref())" in NGINX and "Nginx previous file was restored but its reload failed" in NGINX),
    ("Nginx inspection requires the loaded worker generation receipt", "self.verify_active_generation(&config).await?" in NGINX and "read_active_generation_probe(address).await?" in NGINX),
    ("Nginx inspection serializes file and worker receipt under a shared flock", "async fn inspect(&self) -> Result<ProxySnapshot, AppError> {\n        // Read the file and worker receipt" in NGINX and "let _lock = self.acquire_inspection_lock()?;\n        self.inspect_internal().await" in NGINX and "LockSharedNonblock" in NGINX and "nginx_shared_inspection_locks_exclude_writers_but_allow_readers" in NGINX),
    ("Nginx probe listener is attested to the canonical root-owned executable", "resolve_protected_nginx_executable(\"nginx\")?" in NGINX and "active_probe_listener_inode(address, expected_executable)?" in NGINX and "metadata.uid() != 0" in NGINX and "every directory in the Nginx executable path must be root-owned" in NGINX and "cannot inspect Nginx candidate process descriptors" in NGINX and "std::fs::canonicalize(&executable).ok().as_deref() != Some(expected_executable)" in NGINX),
    ("Nginx probe listener inode is stable across the readback", "let listener_before = active_probe_listener_inode" in NGINX and "let listener_after = active_probe_listener_inode" in NGINX and "listener_before != listener_after" in NGINX),
    ("Nginx active-probe HTTP framing is bounded and strict", "response exceeds 4096 bytes" in NGINX and "content_length != Some(body.len())" in NGINX and "content_type_seen" in NGINX and "deny_unknown_fields" in NGINX and "must not use transfer encoding" in NGINX),
    ("Nginx active and remote-generation receipts are loopback-only and reserved", "127.0.0.1:{ACTIVE_GENERATION_PROBE_PORT}" in NGINX_RENDER and "127.0.0.1:{REMOTE_GENERATION_PROBE_PORT}" in NGINX_RENDER and "20190, // Nginx loopback-only local active-generation probe" in (ROOT / "crates/sovereign-core/src/ports/proxy.rs").read_text() and "20191, // Nginx loopback-only remote-route generation probe" in (ROOT / "crates/sovereign-core/src/ports/proxy.rs").read_text() and "20190" in NGINX and "20191" in NGINX),
    ("Nginx provenance binds exact active-generation probe template", "actual_probe != expected_probe" in NGINX and "active_probe_supported" in NGINX),
    ("old generated files remain readable but cannot be credited active", "pre-probe Sovereign files" in NGINX and "this Nginx config predates the active-generation probe" in NGINX and "pre_probe_generated_file_is_parseable_but_marked_unverifiable" in NGINX),
    ("Nginx reload serializes with route mutations and verifies active generation", "let _lock = self.acquire_mutation_lock()?;\n        // A reload is a possible activation" in NGINX and "if let Some(live) = live.as_ref() {\n            self.verify_active_generation(live).await?;" in NGINX),
    ("Nginx ownership lock dependencies are declared, locked and feature-enabled", 'nix = { workspace = true }' in NGINX_CARGO and 'libc = { workspace = true }' in NGINX_CARGO and ' "nix",' in LOCK and ' "libc",' in LOCK[LOCK.find('name = "sovereign-proxy-nginx"'):LOCK.find('[[package]]', LOCK.find('name = "sovereign-proxy-nginx"'))] and "user" in ROOT_CARGO["workspace"]["dependencies"]["nix"]["features"]),
    ("Nginx takeover, lock, and rollback regression tests are authored", all(name in NGINX for name in ["live_nginx_provenance_checks_generation_digest_and_route_count", "nginx_generation_fence_rejects_stale_and_same_generation_divergence", "nginx_proxy_mutation_lock_is_exclusive_between_instances", "nginx_reconciler_generation_takes_over_and_fences_legacy_methods", "nginx_failed_reload_restores_previous_file_and_reloads_it", "active_generation_probe_is_embedded_and_bound_to_provenance", "active_generation_probe_requires_exact_worker_receipt", "active_generation_probe_rejects_stale_worker_receipt", "pre_probe_generated_file_is_parseable_but_marked_unverifiable"])),
    ("P11 acceptance gate executes proxy ownership verifier", "verify-runtime-p11-proxy-ownership.py" in GATE),
    ("docs distinguish Caddy and Nginx ownership guarantees", "P11.22 Slice 18" in DOC and "Nginx" in DOC and "No live multi-process test" in DOC),
    ("docs record process-attested Nginx listener readback", "unique `/proc/net/tcp` listener inode" in DOC and "root-owned, non-group/world-writable Nginx binary" in DOC),
]

failed = []
for label, okay in checks:
    print(("PASS " if okay else "FAIL ") + label)
    if not okay:
        failed.append(label)
if failed:
    raise SystemExit(f"{len(failed)} P11 proxy-ownership contracts failed")
print(f"PASS {len(checks)} P11 proxy-ownership source contracts")
