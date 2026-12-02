//! Pure nginx configuration rendering.
//!
//! Everything here is a deterministic function of typed inputs:
//! there is **no interpolation of arbitrary strings** into config.
//! Hosts pass a strict allowlist (`normalize_host`) or the route is
//! rejected — the "never expose an arbitrary nginx directive to a
//! tenant" guarantee comes from that allowlist, not from escaping
//! gymnastics.
//!
//! Rendering profile (hosting blueprint §3.1):
//!   * one `upstream` block per distinct upstream port (shared
//!     keep-alive pool across any hosts that point at the same app
//!     port — `keepalive` is an idle-connection *cache* per worker,
//!     not a hard cap);
//!   * one `server` block per host, `listen 80`, exact
//!     `server_name`, loopback `proxy_pass`;
//!   * one loopback-only control server that returns the generation,
//!     route digest and route count from the loaded worker configuration;
//!   * modern proxy headers (`X-Forwarded-*`, empty `Connection` so
//!     keep-alive actually works);
//!   * deterministic ordering (hosts sorted, upstreams sorted) so a
//!     re-render of the same desired state produces byte-identical
//!     output — diff-able and hash-verifiable.

use std::net::SocketAddr;
use std::path::Path;

use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};
use sovereign_core::domain::{ProxyEngine, RouteObservation};
use sovereign_core::error::AppError;
use sovereign_core::ports::{ensure_upstream_port_allowed, DesiredRoute, RateLimit, RemoteProxyTransaction};

pub use sovereign_core::ports::normalize_host;

/// Loopback-only listener used to prove which generated Nginx route generation
/// is actually loaded by workers. Reserve this port from application upstreams.
pub(crate) const ACTIVE_GENERATION_PROBE_PORT: u16 = 20190;
pub(crate) const ACTIVE_GENERATION_PROBE_MARKER: &str = "# Sovereign active-generation probe.\n";
pub(crate) const REMOTE_GENERATION_PROBE_PORT: u16 = 20191;
pub(crate) const REMOTE_MANIFEST_HEADER: &str = "# remote_manifest_base64: ";
pub(crate) const REMOTE_MANIFEST_CONT_HEADER: &str = "# remote_manifest_base64_cont: ";
/// Keep every provenance comment well below Nginx's 4 KiB config line buffer.
pub(crate) const REMOTE_MANIFEST_CHUNK_BYTES: usize = 3000;
pub(crate) const MAX_REMOTE_ROUTE_RECORDS: usize = 2048;
pub(crate) const MAX_REMOTE_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_REMOTE_MANIFEST_BASE64_BYTES: usize = ((MAX_REMOTE_MANIFEST_BYTES + 2) / 3) * 4;
pub(crate) const MAX_NGINX_MANAGED_CONFIG_BYTES: usize = 16 * 1024 * 1024;

/// Typed, durable Nginx remote-route ownership record. Tombstones retain the
/// last generation after a route is removed, allowing workers to prove
/// absence at a specific generation rather than returning an ambiguous 404.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NginxRemoteRouteRecord {
    pub transaction: RemoteProxyTransaction,
    pub active_generation: u64,
    pub route_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NginxRemoteRouteManifest {
    pub schema_version: u16,
    pub routes: Vec<NginxRemoteRouteRecord>,
}

pub(crate) fn render_active_generation_probe(
    generation: u64,
    route_sha256: &str,
    route_count: usize,
) -> String {
    format!(
        "{ACTIVE_GENERATION_PROBE_MARKER}server {{\n    listen 127.0.0.1:{ACTIVE_GENERATION_PROBE_PORT} default_server;\n    server_name _;\n    location = /__sovereign_generation {{\n        default_type application/json;\n        access_log off;\n        add_header Cache-Control \"no-store\" always;\n        return 200 '{{\"generation\":{generation},\"sha256\":\"{route_sha256}\",\"route_count\":{route_count}}}';\n    }}\n    location / {{ return 404; }}\n}}\n"
    )
}

/// Content hash over `content` (the canonical application-route portion of
/// the generated file, excluding its self-reporting active-generation probe).
pub fn content_sha256(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

/// Render one authenticated remote HTTP upstream as a deterministic Nginx
/// `http`-context snippet. This function does not publish or activate the
/// snippet; activation requires a separate generation-fenced transaction.
pub(crate) fn render_remote_route_conf(
    host: &str,
    upstream: SocketAddr,
    tls_server_name: &str,
    timeout_secs: u32,
    ca_path: &Path,
    client_certificate_path: &Path,
    client_key_path: &Path,
) -> Result<String, AppError> {
    let normalized_host = normalize_host(host)?;
    if normalized_host != host
        || normalized_host.starts_with("*.")
        || !normalized_host.contains('.')
        || normalized_host.len() > 253
        || normalized_host.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(AppError::validation(
            "remote route host must be a canonical, non-wildcard DNS name (not an IP literal)",
        ));
    }
    if !(1..=120).contains(&timeout_secs) {
        return Err(AppError::validation(
            "remote route timeout must be between 1 and 120 seconds",
        ));
    }
    if upstream.port() < 1024 {
        return Err(AppError::validation(
            "remote workload upstream port must be an unprivileged port (1024–65535)",
        ));
    }
    ensure_upstream_port_allowed(upstream.port())?;
    let normalized_tls_name = normalize_host(tls_server_name)?;
    if normalized_tls_name != tls_server_name
        || normalized_tls_name.starts_with("*.")
        || !normalized_tls_name.contains('.')
        || normalized_tls_name.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(AppError::validation(
            "remote upstream TLS server name must be a canonical, non-wildcard DNS name",
        ));
    }

    // Nginx paths are emitted as unquoted directive arguments. Restrict them
    // to a deliberately small grammar rather than attempting to escape the
    // full Nginx configuration language.
    let safe_path = |path: &Path, label: &str| -> Result<String, AppError> {
        if !path.is_absolute() {
            return Err(AppError::validation(format!(
                "remote proxy {label} path must be absolute"
            )));
        }
        let value = path.to_str().ok_or_else(|| {
            AppError::validation(format!("remote proxy {label} path must be UTF-8"))
        })?;
        if value.is_empty()
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-')
            })
        {
            return Err(AppError::validation(format!(
                "remote proxy {label} path contains characters outside the safe Nginx path grammar"
            )));
        }
        Ok(value.to_string())
    };
    let ca_path = safe_path(ca_path, "CA")?;
    let client_certificate_path = safe_path(client_certificate_path, "client certificate")?;
    let client_key_path = safe_path(client_key_path, "client key")?;

    // A digest-derived identifier avoids collisions caused by lossy host
    // character replacement and keeps the generated Nginx name bounded.
    let upstream_identity = format!(
        "{host}\0{upstream}\0{tls_server_name}\0{ca_path}\0{client_certificate_path}\0{client_key_path}"
    );
    let upstream_name = format!(
        "sovereign_remote_{}",
        &content_sha256(&upstream_identity)[..24]
    );

    Ok(format!(
        r#"# Sovereign managed remote route; activated only through the fenced host controller.
upstream {upstream_name} {{
    server {upstream};
    keepalive 32;
}}

server {{
    listen 80;
    server_name {host};

    location / {{
        proxy_pass https://{upstream_name};
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        proxy_ssl_server_name on;
        proxy_ssl_name {tls_server_name};
        proxy_ssl_verify on;
        proxy_ssl_verify_depth 3;
        proxy_ssl_trusted_certificate {ca_path};
        proxy_ssl_certificate {client_certificate_path};
        proxy_ssl_certificate_key {client_key_path};
        proxy_ssl_protocols TLSv1.2 TLSv1.3;
        proxy_ssl_session_reuse on;

        proxy_connect_timeout 5s;
        proxy_read_timeout {timeout_secs}s;
        proxy_send_timeout {timeout_secs}s;
    }}
}}
"#
    ))
}

/// The nginx upstream name for one loopback app port. Numeric input
/// only — no injection surface.
pub(crate) fn upstream_block_name(port: u16) -> String {
    format!("sovereign_app_{port}")
}

/// Parse nginx config for the live route census.
pub fn parse_nginx_routes(body: &str) -> Vec<RouteObservation> {
    use std::collections::HashMap;

    let mut upstreams: HashMap<String, String> = HashMap::new();
    let mut current_upstream: Option<String> = None;

    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("upstream ") {
            if let Some(name) = rest.split_whitespace().next() {
                current_upstream = Some(name.trim_end_matches('{').trim().to_string());
            }
        } else if let Some(ref up_name) = current_upstream {
            if let Some(rest) = line.strip_prefix("server ") {
                let addr = rest.trim_end_matches(';').trim();
                upstreams.insert(up_name.clone(), addr.to_string());
            } else if line.contains('}') {
                current_upstream = None;
            }
        }
    }

    let mut out = Vec::new();
    let mut depth: usize = 0;
    let mut inside_server = false;
    let mut hosts: Vec<String> = Vec::new();
    let mut upstream: Option<String> = None;
    let mut timeout_secs: Option<u32> = None;
    let mut limit: Option<RateLimit> = None;

    for line in body.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }

        if (line.starts_with("server ") || line == "server") && line.contains('{') {
            inside_server = true;
            depth = 0;
            hosts.clear();
            upstream = None;
            timeout_secs = None;
            limit = None;
        }

        if inside_server {
            depth += line.matches('{').count();
            depth -= line.matches('}').count();

            if let Some(stripped) = line.strip_prefix("server_name ") {
                let parts: Vec<&str> = stripped.trim_end_matches(';').split_whitespace().collect();
                for h in parts {
                    hosts.push(h.to_string());
                }
            } else if let Some(stripped) = line.strip_prefix("proxy_pass http://") {
                let target = stripped.trim_end_matches(';').trim();
                if let Some(addr) = upstreams.get(target) {
                    upstream = Some(addr.clone());
                } else if let Some(port_str) = target.strip_prefix("sovereign_app_") {
                    if let Ok(port) = port_str.parse::<u16>() {
                        upstream = Some(format!("127.0.0.1:{port}"));
                    }
                } else if target.contains(':') {
                    upstream = Some(target.to_string());
                }
            } else if let Some(stripped) = line.strip_prefix("proxy_read_timeout ") {
                let s = stripped.trim_end_matches(';').trim().trim_end_matches('s');
                if let Ok(t) = s.parse::<u32>() {
                    timeout_secs = Some(t);
                }
            } else if let Some(stripped) = line.strip_prefix("limit_req ") {
                let mut rps = None;
                let mut burst = None;
                for part in stripped.trim_end_matches(';').split_whitespace() {
                    if let Some(z) = part.strip_prefix("zone=zone_") {
                        let mut nums = z.split('_');
                        if let (Some(r), Some(b)) = (nums.next(), nums.next()) {
                            rps = r.parse::<u32>().ok();
                            burst = b.parse::<u32>().ok();
                        }
                    } else if let Some(b) = part.strip_prefix("burst=") {
                        burst = b.parse::<u32>().ok();
                    }
                }
                if let (Some(r), Some(b)) = (rps, burst) {
                    limit = Some(RateLimit { rps: r, burst: b });
                }
            }

            if depth == 0 {
                // Control-only local servers (for example the active
                // generation receipt endpoint) do not proxy application
                // traffic and must not appear in the route census.
                if upstream.is_some() {
                    for host in &hosts {
                        out.push(RouteObservation {
                            host: host.clone(),
                            upstream: upstream.clone(),
                            timeout_secs,
                            limit,
                        });
                    }
                }
                inside_server = false;
                hosts.clear();
                upstream = None;
                timeout_secs = None;
                limit = None;
            }
        }
    }

    out
}

/// Read back `(host, port)` pairs from a config we rendered. Exact
/// inverse of `render_conf`'s server blocks.
pub(crate) fn parse_routes(body: &str) -> Vec<DesiredRoute> {
    parse_nginx_routes(body)
        .into_iter()
        .filter_map(|obs| {
            let port = obs
                .upstream
                .as_deref()
                .and_then(|u| u.rsplit(':').next())
                .and_then(|p| p.parse::<u16>().ok())?;
            Some(DesiredRoute {
                host: obs.host,
                upstream_port: port,
                timeout_secs: obs.timeout_secs,
                limit: obs.limit,
            })
        })
        .collect()
}

/// Render the whole sovereign-managed config for one nginx server.
///
/// Returns the full file content including the provenance header
/// (generation, body hash, route count). Deterministic: identical
/// inputs produce identical bytes.
pub fn render_conf(routes: &[DesiredRoute], generation: u64) -> Result<String, AppError> {
    render_conf_with_remote_routes(routes, &[], generation)
}

/// Render the complete Sovereign-owned Nginx HTTP configuration. Local routes
/// and remote mTLS routes share one typed manifest and one atomic file, so a
/// local reconciler update cannot silently discard remote routes.
pub(crate) fn render_conf_with_remote_routes(
    routes: &[DesiredRoute],
    remote_routes: &[NginxRemoteRouteRecord],
    generation: u64,
) -> Result<String, AppError> {
    if generation == 0 {
        return Err(AppError::validation("Nginx config generation must be positive"));
    }
    if remote_routes.len() > MAX_REMOTE_ROUTE_RECORDS {
        return Err(AppError::validation("Nginx remote route record limit exceeded"));
    }
    // Normalize + reject up front, before any string leaves this function.
    let mut normalized: Vec<(String, u16, Option<u32>, Option<RateLimit>)> =
        Vec::with_capacity(routes.len());
    for r in routes {
        ensure_upstream_port_allowed(r.upstream_port)?;
        let host = normalize_host(&r.host)?;
        normalized.push((host, r.upstream_port, r.timeout_secs, r.limit));
    }

    // Deterministic body: routes sorted by host; an exact duplicate collapses.
    // A host asked for conflicting settings is an error.
    normalized.sort();
    normalized.dedup();
    for pair in normalized.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(AppError::validation(format!(
                "host `{}` is requested for two conflicting route configurations \
                 ({} vs {}) — one public host serves one app",
                pair[0].0, pair[0].1, pair[1].1
            )));
        }
    }

    let mut remote_records = remote_routes.to_vec();
    remote_records.sort_by(|a, b| a.transaction.host().cmp(b.transaction.host()));
    let mut previous_host: Option<&str> = None;
    for record in &remote_records {
        record.transaction.validate()?;
        if record.transaction.engine != ProxyEngine::Nginx {
            return Err(AppError::validation("Nginx remote manifest contains a non-Nginx transaction"));
        }
        if record.active_generation == 0 || record.active_generation > i64::MAX as u64 {
            return Err(AppError::validation("Nginx remote route generation is outside the durable range"));
        }
        if record.active_generation < record.transaction.generation {
            return Err(AppError::validation("Nginx remote route generation moved behind its transaction generation"));
        }
        if previous_host == Some(record.transaction.host()) {
            return Err(AppError::validation("Nginx remote route manifest contains duplicate host records"));
        }
        previous_host = Some(record.transaction.host());
        for (local_host, _, _, _) in &normalized {
            if host_patterns_conflict(local_host, record.transaction.host()) {
                if record.route_present {
                    return Err(AppError::validation(format!(
                        "local route `{local_host}` conflicts with remote route `{}`",
                        record.transaction.host()
                    )));
                }
            }
        }
        if record.route_present {
            let text = record.transaction.candidate.config.get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| AppError::validation("Nginx remote route record has no rendered text"))?;
            if text.is_empty() || text.len() > 128 * 1024 || !text.is_ascii() {
                return Err(AppError::validation("Nginx remote route rendered text is empty, oversized or non-ASCII"));
            }
        }
    }

    let mut limits: Vec<RateLimit> = normalized
        .iter()
        .filter_map(|(_, _, _, lim)| *lim)
        .collect();
    limits.sort();
    limits.dedup();

    let mut ports: Vec<u16> = normalized.iter().map(|(_, p, _, _)| *p).collect();
    ports.sort_unstable();
    ports.dedup();

    let mut body = String::with_capacity(384 + normalized.len() * 512);

    for lim in &limits {
        body.push_str(&format!(
            "limit_req_zone $binary_remote_addr zone=zone_{rps}_{burst}:10m rate={rps}r/s;\n",
            rps = lim.rps,
            burst = lim.burst
        ));
    }
    if !limits.is_empty() {
        body.push('\n');
    }

    for port in &ports {
        body.push_str(&format!(
            "upstream {name} {{\n    # idle keep-alive cache per worker, NOT a hard cap\n    keepalive 32;\n    server 127.0.0.1:{port};\n}}\n\n",
            name = upstream_block_name(*port)
        ));
    }
    for (host, port, timeout_secs, limit) in &normalized {
        body.push_str(&format!(
            "server {{\n    listen 80;\n    server_name {host};\n\n    location / {{\n        proxy_pass http://{up};\n        proxy_http_version 1.1;\n        proxy_set_header Connection \"\";\n\n        proxy_set_header Host $host;\n        proxy_set_header X-Real-IP $remote_addr;\n        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n        proxy_set_header X-Forwarded-Proto $scheme;\n",
            up = upstream_block_name(*port)
        ));
        if let Some(timeout) = timeout_secs {
            body.push_str(&format!(
                "        proxy_read_timeout {timeout}s;\n        proxy_send_timeout {timeout}s;\n        proxy_connect_timeout {timeout}s;\n"
            ));
        }
        if let Some(lim) = limit {
            body.push_str(&format!(
                "        limit_req zone=zone_{rps}_{burst} burst={burst} nodelay;\n",
                rps = lim.rps,
                burst = lim.burst
            ));
        }
        body.push_str("    }\n}\n\n");
    }

    // Render remote mTLS routes from the typed manifest. A tombstone emits no
    // public server block but remains visible to the loopback generation probe.
    for record in &remote_records {
        if record.route_present {
            body.push_str(&format!(
                "# Sovereign remote owner: host={} operation={} generation={} candidate_sha256={}\n",
                record.transaction.host(),
                record.transaction.operation_id,
                record.active_generation,
                record.transaction.candidate.config_sha256,
            ));
            let text = record.transaction.candidate.config.get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| AppError::validation("Nginx remote route text is missing"))?;
            body.push_str(text);
            if !text.ends_with('\n') { body.push('\n'); }
            body.push('\n');
        }
    }
    body.push_str(&render_remote_generation_probe(&remote_records));

    // Hash the complete local+remote route body. The ordinary active probe
    // remains separate to avoid a self-referential digest.
    let route_sha256 = content_sha256(&body);
    let route_count = normalized.len();
    body.push_str(&render_active_generation_probe(
        generation,
        &route_sha256,
        route_count,
    ));

    let manifest = NginxRemoteRouteManifest { schema_version: 1, routes: remote_records };
    let manifest_json = serde_json::to_vec(&manifest)
        .map_err(|error| AppError::internal(format!("serialize Nginx remote route manifest: {error}")))?;
    if manifest_json.len() > MAX_REMOTE_MANIFEST_BYTES {
        return Err(AppError::validation("Nginx remote route manifest exceeds the 2 MiB safety bound"));
    }
    use base64::Engine as _;
    let manifest_b64 = base64::engine::general_purpose::STANDARD.encode(manifest_json);
    let manifest_header = render_remote_manifest_header(&manifest_b64)?;
    let header = format!(
        "# Sovereign-generated nginx vhosts.\n\
         # REGENERATED FILE: hand edits are inspected by the reconciler\n\
         # and discarded by the next candidate apply. Change routing via\n\
         # `sovereign domain` / the hosting API, never by editing this file.\n\
         # generation: {generation}\n\
         # content_sha256: {hash}\n\
         # route_count: {n}\n\
         {manifest_header}\n",
        hash = route_sha256,
        n = route_count,
    );

    let rendered = header + &body;
    if rendered.len() > MAX_NGINX_MANAGED_CONFIG_BYTES {
        return Err(AppError::validation("Nginx managed configuration exceeds the 16 MiB safety bound"));
    }
    Ok(rendered)
}


fn render_remote_manifest_header(encoded: &str) -> Result<String, AppError> {
    if encoded.is_empty() || !encoded.is_ascii()
        || encoded.len() > MAX_REMOTE_MANIFEST_BASE64_BYTES
        || encoded.len() % 4 != 0
    {
        return Err(AppError::validation("Nginx remote route manifest base64 is empty, malformed or oversized"));
    }
    let mut output = String::with_capacity(encoded.len() + 128);
    for (index, chunk) in encoded.as_bytes().chunks(REMOTE_MANIFEST_CHUNK_BYTES).enumerate() {
        let prefix = if index == 0 { REMOTE_MANIFEST_HEADER } else { REMOTE_MANIFEST_CONT_HEADER };
        let chunk = std::str::from_utf8(chunk)
            .map_err(|_| AppError::internal("base64 Nginx manifest chunk is not ASCII"))?;
        output.push_str(prefix);
        output.push_str(chunk);
        output.push('\n');
    }
    Ok(output)
}

fn host_patterns_conflict(existing: &str, desired: &str) -> bool {
    let existing = existing.trim_end_matches('.').to_ascii_lowercase();
    let desired = desired.trim_end_matches('.').to_ascii_lowercase();
    if existing == "*" || existing == desired { return true; }
    if let Some(suffix) = existing.strip_prefix("*.") {
        return desired.len() > suffix.len()
            && desired.ends_with(suffix)
            && desired.as_bytes().get(desired.len() - suffix.len() - 1) == Some(&b'.');
    }
    if let Some(suffix) = desired.strip_prefix("*.") {
        return existing.len() > suffix.len()
            && existing.ends_with(suffix)
            && existing.as_bytes().get(existing.len() - suffix.len() - 1) == Some(&b'.');
    }
    existing.contains('*') || desired.contains('*')
}

fn render_remote_generation_probe(records: &[NginxRemoteRouteRecord]) -> String {
    use std::collections::BTreeMap;
    let mut locations = BTreeMap::new();
    for record in records {
        let host = record.transaction.host();
        let token = content_sha256(host);
        let candidate = if record.route_present {
            serde_json::json!(&record.transaction.candidate.config_sha256)
        } else {
            serde_json::Value::Null
        };
        let payload = serde_json::json!({
            "generation": record.active_generation,
            "route_present": record.route_present,
            "candidate_sha256": candidate,
        });
        let encoded = payload.to_string();
        locations.insert(token, encoded);
    }
    let mut out = format!(
        "# Sovereign remote active-generation probe.\nserver {{\n    listen 127.0.0.1:{REMOTE_GENERATION_PROBE_PORT} default_server;\n    server_name _;\n    location /__sovereign_remote_generation/ {{\n        allow 127.0.0.1;\n        deny all;\n        return 404;\n    }}\n"
    );
    for (token, payload) in locations {
        // `serde_json::Value::to_string` emits JSON without single quotes; the
        // fixed JSON alphabet is safe in the single-quoted Nginx return value.
        out.push_str(&format!(
            "    location = /__sovereign_remote_generation/{token} {{\n        allow 127.0.0.1;\n        deny all;\n        default_type application/json;\n        return 200 '{payload}';\n    }}\n"
        ));
    }
    out.push_str("}\n\n");
    out
}


#[cfg(test)]
mod remote_manifest_header_tests {
    use super::*;

    #[test]
    fn manifest_header_wraps_the_full_bound_and_round_trips_exactly() {
        let encoded = "A".repeat(MAX_REMOTE_MANIFEST_BASE64_BYTES);
        let header = render_remote_manifest_header(&encoded).unwrap();
        let lines: Vec<&str> = header.lines().collect();
        assert_eq!(lines.len(), encoded.len().div_ceil(REMOTE_MANIFEST_CHUNK_BYTES));
        assert!(lines.iter().all(|line| line.len() < 4096));
        assert!(lines[0].starts_with(REMOTE_MANIFEST_HEADER));
        assert!(lines.iter().skip(1).all(|line| line.starts_with(REMOTE_MANIFEST_CONT_HEADER)));
        let recovered = lines.iter().enumerate().map(|(index, line)| {
            if index == 0 {
                line.strip_prefix(REMOTE_MANIFEST_HEADER).unwrap()
            } else {
                line.strip_prefix(REMOTE_MANIFEST_CONT_HEADER).unwrap()
            }
        }).collect::<String>();
        assert_eq!(recovered, encoded);
    }

    #[test]
    fn manifest_header_rejects_oversized_and_non_base64_sized_input() {
        assert!(render_remote_manifest_header("").is_err());
        assert!(render_remote_manifest_header("abc").is_err());
        let too_large = "A".repeat(MAX_REMOTE_MANIFEST_BASE64_BYTES + 4);
        assert!(render_remote_manifest_header(&too_large).is_err());
    }
}
