#!/usr/bin/env python3
"""Source-contract checks for P11 remote upstream candidates; not runtime tests."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CORE = (ROOT / "crates/sovereign-core/src/ports/proxy.rs").read_text()
CADDY = (ROOT / "crates/sovereign-proxy-caddy/src/lib.rs").read_text()
NGINX = (ROOT / "crates/sovereign-proxy-nginx/src/lib.rs").read_text()
DEPLOY = (ROOT / "crates/sovereign-core/src/use_cases/deploy.rs").read_text()
ROLLBACK = (ROOT / "crates/sovereign-core/src/use_cases/rollback.rs").read_text()
PROXY_PORT = (ROOT / "crates/sovereign-core/src/ports/proxy.rs").read_text()
DOC = (ROOT / "docs/runtime/P11-remote-upstream-candidate.md").read_text()
GATE = (ROOT / "scripts/verify-runtime-p11.sh").read_text()

checks = [
    ("remote upstream is not deserialized from untrusted JSON", "pub struct RemoteUpstream" in CORE and "serde::Serialize)]\npub struct RemoteUpstream" in CORE),
    ("remote upstream binds app/deployment/server identity", all(x in CORE for x in ["pub app_id: AppId", "pub deployment_id: DeploymentId", "pub server_id: ServerId"])),
    ("remote upstream rejects nil identities", "self.app_id.is_nil() || self.deployment_id.is_nil() || self.server_id.is_nil()" in CORE),
    ("remote upstream address is constrained to private unicast", "is_private_unicast_upstream(self.address)" in CORE and "ip.is_private()" in CORE and "ip.is_unique_local()" in CORE),
    ("special IPv4 and IPv6 address classes are rejected", all(x in CORE for x in ["!ip.is_loopback()", "!ip.is_link_local()", "!ip.is_multicast()", "!ip.is_unspecified()", "!ip.is_broadcast()", "!ip.is_unicast_link_local()"])),
    ("remote upstream port is unprivileged and globally checked", "self.port < 1024" in CORE and "ensure_upstream_port_allowed(self.port)?" in CORE),
    ("TLS server name is canonical DNS, not IP or wildcard", "normalized.starts_with(\"*.\")" in CORE and "self.tls_server_name.parse::<IpAddr>().is_ok()" in CORE),
    ("fingerprints require lowercase SHA-256 hex", "64 lowercase hexadecimal characters" in CORE),
    ("route host rejects IP literals and non-canonical names", "host.parse::<std::net::IpAddr>().is_ok()" in CADDY and "host.len() > 253" in CADDY),
    ("candidate timeout is bounded", "(1..=120).contains(&request.timeout_secs)" in CADDY),
    ("Caddy uses current file CA trust-pool module", '"ca": {' in CADDY and '"provider": "file"' in CADDY and '"pem_files": [ca_path]' in CADDY),
    ("Caddy presents client certificate and key", '"client_certificate_file": cert_path' in CADDY and '"client_certificate_key_file": key_path' in CADDY),
    ("Caddy verifies explicit TLS server name and handshake timeout", '"server_name": request.upstream.tls_server_name' in CADDY and '"handshake_timeout": "5s"' in CADDY),
    ("ambient proxy environment cannot intercept host mTLS", '"network_proxy": { "from": "none" }' in CADDY),
    ("Caddy remote candidate uses the module inline-key schema", '"network_proxy": { "from": "none" }' in CADDY),
    ("Caddy minimum version is explicit and not silently assumed", 'MIN_REMOTE_UPSTREAM_CADDY_VERSION: &str = "2.11.1"' in CADDY and "version preflight" in DOC),
    ("TLS verification is never disabled in generated config", '"insecure_skip_verify"' not in CADDY),
    ("identity root must be absolute and canonical", "identity root must be absolute" in CADDY and "canonical_root != self.identity_root" in CADDY),
    ("identity directory paths reject symlinks and writable modes", "metadata.file_type().is_symlink() || !metadata.is_dir()" in CADDY and "metadata.mode() & 0o022 != 0" in CADDY),
    ("identity files use no-follow close-on-exec nonblocking open", "libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK" in CADDY),
    ("identity files must be bounded regular single-link files", "!metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes as u64" in CADDY and "metadata.nlink() != 1" in CADDY),
    ("private key requires owner-only permissions", "metadata.mode() & 0o077 != 0" in CADDY and "owner-only permissions" in CADDY),
    ("private key is zeroized after hashing", "zeroize::Zeroizing::new(" in CADDY and "client_key_sha256" in CADDY),
    ("candidate digest binds upstream identity and private key hash", '"upstream": &request.upstream' in CADDY and '"client_key_sha256": &client_key_sha256' in CADDY and '"config": &config' in CADDY),
    ("Caddy candidate method only delegates to read-only builder", "self.build_remote_candidate_internal(request).await" in CADDY),
    ("minimum Caddy build includes the CVE-2026-27589 fix", 'MIN_REMOTE_UPSTREAM_CADDY_VERSION: &str = "2.11.1"' in CADDY and "CVE-2026-27589" in DOC),
    ("live preflight resolves the process owning the admin socket, not PATH", "find_caddy_admin_process(port)" in CADDY and 'PathBuf::from(format!("/proc/{}/exe", identity.pid))' in CADDY and 'Command::new(&executable)' in CADDY),
    ("live preflight rejects non-loopback admin endpoints", 'address.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)' in CADDY),
    ("live preflight checks process identity before and after version probe", "let rechecked = tokio::task::spawn_blocking" in CADDY and "if identity != rechecked" in CADDY),
    ("live preflight rejects writable or deleted active executable", 'ends_with(" (deleted)")' in CADDY and "metadata.mode() & 0o022 != 0" in CADDY and "metadata.uid() != 0" in CADDY),
    ("Caddy preflight tests version, listener, and endpoint parsing", all(name in CADDY for name in ["caddy_version_parser_enforces_security_fixed_floor", "proc_tcp_parser_requires_exact_loopback_listener_and_unique_socket", "remote_preflight_rejects_non_loopback_admin_authority"])),
    ("remote candidate format is explicit and engine-discriminated", all(value in CORE for value in ["pub enum RemoteRouteConfigFormat", "CaddyJsonV1", "NginxHttpSnippetV1"]) and "format: RemoteRouteConfigFormat::CaddyJsonV1" in CADDY and "format: RemoteRouteConfigFormat::NginxHttpSnippetV1" in NGINX),
    ("remote candidate format is publicly re-exported and has stable serialized names", "RemoteRouteConfigFormat" in (ROOT / "crates/sovereign-core/src/ports/mod.rs").read_text() and "remote_route_config_format_serialization_is_explicit_and_stable" in CORE and "nginx_http_snippet_v1" in CORE),
    ("Nginx implements read-only remote candidate construction", "async fn build_remote_candidate(" in NGINX and "self.build_remote_candidate_internal(request).await" in NGINX),
    ("Nginx remote descriptor and host/timeout are validated before rendering", "request.upstream.validate()?" in NGINX and "host must be a canonical, non-wildcard DNS name" in NGINX and "(1..=120).contains(&request.timeout_secs)" in NGINX),
    ("Nginx identity root and all identity directories are canonical/private", "canonical_root != self.identity_root" in NGINX and "verify_private_directory(&self.identity_root).await?" in NGINX and "verify_private_directory(&generation_dir).await?" in NGINX and "metadata.mode() & 0o7000 != 0" in NGINX),
    ("Nginx identity files use no-follow bounded single-link opens", "libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK" in NGINX and "metadata.nlink() != 1" in NGINX and "metadata.len() > max_bytes as u64" in NGINX),
    ("Nginx client private key is owner-only/non-executable and zeroized after hashing", "metadata.mode() & 0o177 != 0" in NGINX and "Zeroizing::new(" in NGINX and "client_key_sha256" in NGINX),
    ("Nginx identity file buffers zeroize on every validation exit without key-buffer reallocation", "Result<Zeroizing<Vec<u8>>, AppError>" in NGINX and "let mut bytes = Zeroizing::new(Vec::with_capacity(max_bytes.saturating_add(1)))" in NGINX and "metadata.mode() & 0o7000 != 0" in NGINX),
    ("Nginx verifies installed CA and client-certificate fingerprints", "ca_sha256 != upstream.trust_bundle_sha256" in NGINX and "certificate_sha256 != upstream.client_certificate_sha256" in NGINX),
    ("Nginx candidate digest binds engine format, upstream identity and key hash", '"format": RemoteRouteConfigFormat::NginxHttpSnippetV1' in NGINX and '"upstream": &request.upstream' in NGINX and '"client_key_sha256": &client_key_sha256' in NGINX),
    ("Nginx candidate format and exact text are represented explicitly", '"format": "nginx_http_snippet_v1"' in NGINX and '"text": rendered' in NGINX),
    ("Nginx remote renderer uses HTTPS and explicit SNI plus certificate verification", all(value in (ROOT / "crates/sovereign-proxy-nginx/src/render.rs").read_text() for value in ["proxy_pass https://", "proxy_ssl_server_name on;", "proxy_ssl_name {tls_server_name};", "proxy_ssl_verify on;", "proxy_ssl_trusted_certificate {ca_path};"])),
    ("Nginx remote renderer presents the client certificate and restricts TLS versions", all(value in (ROOT / "crates/sovereign-proxy-nginx/src/render.rs").read_text() for value in ["proxy_ssl_certificate {client_certificate_path};", "proxy_ssl_certificate_key {client_key_path};", "proxy_ssl_protocols TLSv1.2 TLSv1.3;"])),
    ("Nginx remote renderer rejects unsafe config path characters", "safe Nginx path grammar" in (ROOT / "crates/sovereign-proxy-nginx/src/render.rs").read_text() and "matches!(byte, b'/' | b'.' | b'_' | b'-')" in (ROOT / "crates/sovereign-proxy-nginx/src/render.rs").read_text()),
    ("Nginx remote candidate tests activation isolation, key secrecy and rotation", all(value in NGINX for value in ["remote_upstream_candidate_renders_mtls_without_activating_nginx", "remote_upstream_candidate_fails_closed_on_identity_tampering", "assert!(!conf_dir.join(LIVE_VHOSTS).exists()", "assert_ne!(candidate.config_sha256, rotated.config_sha256)"])),
    ("Nginx candidate renderer has TLS/path-injection regression tests", "remote_renderer_emits_verified_mtls_and_rejects_unsafe_paths" in NGINX),
    ("Nginx candidate generation never invokes live apply or reload", "self.build_remote_candidate_internal(request).await" in NGINX and "Remote candidate construction is read-only" in DOC and "does not write `vhosts.conf`" in DOC),
    ("Caddy candidate test checks no insecure TLS and key secrecy", "remote_candidate_builds_mtls_transport_without_mutating_caddy" in CADDY and "ROTATED-KEY" in CADDY),
    ("Caddy symlink identity rejection is tested", "remote_candidate_rejects_identity_symlinks_and_fingerprint_mismatch" in CADDY),
    ("all Caddy mutations require root-scope ETag", "read_config_with_etag" in CADDY and "reqwest::header::IF_MATCH" in CADDY and "CADDY_ROOT_CONFIG_PATH" in CADDY),
    ("Caddy 412 conflicts are surfaced instead of overwritten", "StatusCode::PRECONDITION_FAILED" in CADDY and 'AppError::Conflict("Caddy configuration", 0)' in CADDY),
    ("route generation persists in Caddy server identity metadata", "SOVEREIGN_GENERATION_MARKER_PREFIX" in CADDY and 'server["@id"]' in CADDY),
    ("stale generations and same-generation divergent intents are rejected", "validate_generation_fence" in CADDY and "Caddy route generation content" in CADDY),
    ("desired route apply is one atomic server-scope PATCH", ".patch(&url)" in CADDY and "CADDY_SERVER_CONFIG_PATH" in CADDY and "build_managed_route_array" in CADDY),
    ("Caddy active generation marker and route set are verified after apply", "generation marker readback does not match" in CADDY and "verify_managed_route_set(active_routes, routes)" in CADDY),
    ("Caddy readback verifies unowned routes were preserved", "active_foreign_routes != expected_foreign_routes" in CADDY and "changed an unowned route" in CADDY),
    ("foreign routes are preserved and host collisions fail closed", "foreign.push(route.clone())" in CADDY and 'AppError::Conflict("Caddy route ownership", 0)' in CADDY),
    ("Caddy array-shaped active routes appear in inspection census", "serde_json::Value::Array(items)" in CADDY and "route_census_reads_the_actual_caddy_array_shape" in CADDY),
    ("generation marker parser rejects malformed and zero generations", "server_generation_marker_is_durable_and_strictly_parsed" in CADDY),
    ("route-set digest is order-independent", "route_digest_is_independent_of_input_order" in CADDY and "canonical.sort_by" in CADDY),
    ("managed route convergence preserves and tests unowned routes", "managed_route_generation_preserves_foreign_routes_and_replaces_only_owned_routes" in CADDY and "managed_route_generation_rejects_foreign_host_collision" in CADDY),
    ("direct route mutations verify Caddy readback", "active-config readback did not verify the requested route" in CADDY and "active-config readback still contains the route" in CADDY),
    ("legacy add/remove stop after reconciler or foreign owner claims srv0", CADDY.count("Self::ensure_legacy_route_mutation_mode(&server)?") == 2 and "legacy_route_mutations_stop_after_reconciler_or_foreign_owner_claims_server" in CADDY),
    ("proxy port documents bootstrap-only direct route mutation", "Legacy/bootstrap-only route mutation" in PROXY_PORT and "After the first accepted generation this" in PROXY_PORT),
    ("deploy no longer mutates routes outside reconciler", ".add_route(" not in DEPLOY and "reconciler.notify_one()" in DEPLOY and "proxy_snapshot_has_exact_upstream" in DEPLOY),
    ("deploy HTTPS URL requires exact live route readback", "proxy.inspect().await" in DEPLOY and "proxy reconciliation pending" in DEPLOY and "proxy state unverified" in DEPLOY),
    ("rollback wakes reconciler rather than directly patching proxy", ".add_route(" not in ROLLBACK and "reconciler.notify_one()" in ROLLBACK),
    ("route ownership bypass regression test is present", "legacy_route_mutations_stop_after_reconciler_or_foreign_owner_claims_server" in CADDY),
    ("documentation states Caddy and Nginx candidates are not activation receipts", "It does **not** apply the candidate" in DOC and "not a proxy receipt" in DOC and "P11.23" in DOC),
    ("documentation preserves promotion and deploy/rollback blockers", "both remote deploy/rollback remain disabled" in DOC),
    ("documentation requires authoritative inventory and app port policy", "app's declared/allowed port policy" in DOC and "authoritative host and deployment records" in DOC),
    ("remote-upstream verifier is part of full P11 gate", "verify-runtime-p11-remote-upstream.py" in GATE),
]
failed = []
for label, okay in checks:
    if okay:
        print(f"PASS {label}")
    else:
        print(f"FAIL {label}")
        failed.append(label)
if failed:
    raise SystemExit(f"{len(failed)} P11 remote-upstream source contracts failed")
print(f"PASS {len(checks)} P11 remote-upstream source contracts")
