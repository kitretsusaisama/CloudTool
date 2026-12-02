//! Caddy reverse-proxy adapter.
//!
//! Implements [`ProxyPort`](sovereign_core::ports::ProxyPort) by
//! talking to Caddy's admin API at `http://127.0.0.1:2019` over plain
//! HTTP. Caddy terminates TLS and reverse-proxies plaintext to
//! `127.0.0.1:<upstream_port>`.
//!
//! # V0 trust model
//!
//! - We use Caddy's **`tls internal`** directive (auto-issued, self-
//!   signed CA on first run). Browsers will warn; `curl -k` works.
//!   The point of V0 is to get the route plumbing right; real
//!   Let's Encrypt is V1 once DNS-01 ACME is wired.
//! - The admin API is bound to loopback only; it is not exposed to
//!   the network. The `CADDY_ADMIN_URL` env var is the only way to
//!   override the default.
//! - Caddy is expected to be running as a system service (or via
//!   `caddy run --config /etc/sovereign/Caddyfile`); we do NOT spawn
//!   it from this crate in V0. See `docs/operations-runbook.md`.
//!
//! # Failure modes
//!
//! - `connect` to a non-existent Caddy returns
//!   `AppError::Upstream("caddy admin API not reachable at ...")`. The
//!   CLI maps this to exit code 4 (`AppExit::Upstream`).
//! - `add_route` HTTP failures (non-2xx) include the response body in
//!   the error so the operator can see why Caddy rejected the route
//!   (bad host format, port conflict, etc.).
//! - `remove_route` of a non-existent host returns `Ok(())` (the
//!   use case may call it without a pre-check).

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde_json::json;
use sha2::Digest;
use tracing::info;

use sovereign_core::domain::{ProxyEngine, ProxySnapshot, RouteObservation};
use sovereign_core::ports::{
    ensure_upstream_port_allowed, normalize_host, DesiredRoute, ProxyPort,
    RemoteProxyCandidatePreflight, RemoteProxyCandidatePreflightPort,
    RemoteProxyEngineObservation, RemoteProxyEnginePort, RemoteProxyEngineSnapshot,
    RemoteProxyPreflightMethod, RemoteProxyTransaction, RemoteRouteCandidate,
    RemoteRouteConfigFormat, RemoteRouteRequest, RemoteUpstream,
};
use sovereign_core::error::AppError;

/// Default Caddy admin API endpoint. Loopback only; not exposed.
pub const DEFAULT_ADMIN_URL: &str = "http://127.0.0.1:2019";
/// Root directory for host-scoped mTLS material consumed by Caddy.
/// Files are provisioned by the fleet identity workflow, never by a tenant.
pub const DEFAULT_REMOTE_IDENTITY_ROOT: &str = "/etc/sovereign/proxy/identities";
/// Minimum Caddy version for remote-upstream activation: 2.10.0 introduced the
/// `network_proxy` transport field, while 2.11.1 is the first release patched
/// for CVE-2026-27589 affecting cross-origin POST /load config application.
pub const MIN_REMOTE_UPSTREAM_CADDY_VERSION: &str = "2.11.1";

/// Evidence that the process which owns the configured loopback admin socket
/// is running a Caddy build new enough for remote-upstream activation.
/// This is a point-in-time preflight, not a lease: any future mutating proxy
/// operation must revalidate the process identity immediately before and
/// after its admin-API transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaddyRuntimePreflight {
    pub version: String,
    pub pid: u32,
    pub process_start_time_ticks: u64,
    pub admin_socket_inode: u64,
}

/// Timeout for a single admin-API call.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const CADDY_ROOT_CONFIG_PATH: &str = "/config/";
const CADDY_SERVER_CONFIG_PATH: &str = "/config/apps/http/servers/srv0";
const SOVEREIGN_GENERATION_MARKER_PREFIX: &str = "sovereign-proxy-generation-";
const SOVEREIGN_REMOTE_GENERATION_MARKER_PREFIX: &str = "sovereign-proxy-remote-generation-";

/// The Caddy adapter. Cheap to clone (`reqwest::Client` is internally
/// `Arc`'d); the canonical instance lives in the composition root.
#[derive(Debug, Clone)]
pub struct CaddyProxy {
    pub(crate) client: Client,
    pub(crate) admin_url: String,
    identity_root: PathBuf,
}

impl CaddyProxy {
    /// Build a `CaddyProxy` and verify Caddy is reachable. `admin_url`
    /// is the full base (e.g. `http://127.0.0.1:2019`).
    pub async fn connect(admin_url: &str) -> Result<Self, AppError> {
        let client = Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| AppError::upstream(format!("caddy http client: {e}")))?;

        let health_url = format!("{}/config/", admin_url.trim_end_matches('/'));
        let resp = client.get(&health_url).send().await.map_err(|e| {
            AppError::upstream(format!("caddy admin API not reachable at {admin_url}: {e}"))
        })?;

        if !resp.status().is_success() {
            return Err(AppError::upstream(format!(
                "caddy admin API at {admin_url} returned {}",
                resp.status()
            )));
        }

        info!(admin_url, "caddy admin API reachable");
        Ok(Self {
            client,
            admin_url: admin_url.trim_end_matches('/').to_string(),
            identity_root: PathBuf::from(DEFAULT_REMOTE_IDENTITY_ROOT),
        })
    }

    /// Construct a `CaddyProxy` without network probing.
    pub fn new_unconnected(admin_url: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            admin_url: admin_url.into().trim_end_matches('/').to_string(),
            identity_root: PathBuf::from(DEFAULT_REMOTE_IDENTITY_ROOT),
        }
    }

    #[cfg(test)]
    fn new_unconnected_with_identity_root(
        admin_url: impl Into<String>,
        identity_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            admin_url: admin_url.into().trim_end_matches('/').to_string(),
            identity_root: identity_root.into(),
        }
    }

    /// Same as [`connect`](Self::connect) but uses
    /// `CADDY_ADMIN_URL` or [`DEFAULT_ADMIN_URL`].
    pub async fn connect_from_env() -> Result<Self, AppError> {
        let url =
            std::env::var("CADDY_ADMIN_URL").unwrap_or_else(|_| DEFAULT_ADMIN_URL.to_string());
        Self::connect(&url).await
    }

    /// The route id used in Caddy's admin API for a given host. Stable
    /// and predictable so we can also issue a DELETE against the same
    /// path. Replaces dots and dashes to stay inside Caddy's path-
    /// segment rules (`/`, `?`, `#` would break the URL).
    fn route_id(host: &str) -> String {
        let mut safe = String::with_capacity(host.len() + 6);
        safe.push_str("route-");
        for c in host.chars() {
            if c.is_ascii_alphanumeric() || c == '-' {
                safe.push(c);
            } else {
                safe.push('_');
            }
        }
        safe
    }

    /// The path for a host's route in Caddy's admin API.
    fn route_path(host: &str) -> String {
        format!(
            "/config/apps/http/servers/srv0/routes/{}",
            Self::route_id(host)
        )
    }

    /// The full admin path for the config document the snapshot reads.
    fn config_url(&self) -> String {
        format!("{}/config/", self.admin_url)
    }


    /// Read the complete active config and its optimistic-concurrency token.
    /// Caddy documents ETag/If-Match for all `/config/` mutations; using the
    /// root scope is deliberately conservative and catches any overlapping
    /// external writer, not merely another Sovereign process.
    async fn read_config_with_etag(
        &self,
    ) -> Result<(serde_json::Value, reqwest::header::HeaderValue), AppError> {
        let url = format!("{}{}", self.admin_url, CADDY_ROOT_CONFIG_PATH);
        let response = self.client.get(&url).send().await
            .map_err(|error| AppError::upstream(format!("read Caddy config before mutation: {error}")))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(AppError::upstream(format!(
                "read Caddy config before mutation returned {status}: {}",
                body.chars().take(500).collect::<String>()
            )));
        }
        let etag = response.headers().get(reqwest::header::ETAG).cloned()
            .ok_or_else(|| AppError::unsupported(
                "Caddy admin API did not return an ETag; refusing an unguarded configuration mutation",
            ))?;
        if etag.as_bytes().is_empty() {
            return Err(AppError::upstream("Caddy admin API returned an empty ETag"));
        }
        let config = response.json::<serde_json::Value>().await
            .map_err(|error| AppError::upstream(format!("parse Caddy config before mutation: {error}")))?;
        if !config.is_object() {
            return Err(AppError::upstream("Caddy root configuration is not a JSON object"));
        }
        Ok((config, etag))
    }

    async fn finish_mutation_response(
        response: reqwest::Response,
        operation: &str,
    ) -> Result<(), AppError> {
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Err(AppError::Conflict("Caddy configuration", 0));
        }
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(AppError::upstream(format!(
            "Caddy {operation} returned {status}: {}",
            body.chars().take(500).collect::<String>()
        )))
    }


    /// Legacy single-route operations are permitted only before the durable
    /// reconciler has claimed `srv0`. Once a generation marker (or any foreign
    /// server identity) exists, every route mutation must flow through
    /// `apply_candidate`; otherwise an out-of-band write could change active
    /// routes without advancing the authoritative generation/digest.
    fn ensure_legacy_route_mutation_mode(server: &serde_json::Value) -> Result<(), AppError> {
        if !server.is_object() {
            return Err(AppError::upstream("Caddy server `srv0` config is not an object"));
        }
        if let Some(server_id) = server.get("@id").and_then(serde_json::Value::as_str) {
            let owner = if server_id.starts_with(SOVEREIGN_GENERATION_MARKER_PREFIX) {
                "the durable route reconciler"
            } else {
                "an external Caddy configuration owner"
            };
            return Err(AppError::unsupported(format!(
                "legacy single-route mutation is disabled because Caddy server `srv0` is owned by {owner}; update the persisted desired route set and use the reconciler"
            )));
        }
        if server.get("@id").is_some() {
            return Err(AppError::unsupported(
                "legacy single-route mutation is disabled because Caddy server `srv0` has non-string identity metadata",
            ));
        }
        Ok(())
    }

    fn server_generation_marker(generation: u64, digest: &str) -> String {
        format!("{SOVEREIGN_GENERATION_MARKER_PREFIX}{generation}-{digest}")
    }

    fn parse_generation_marker_with_prefix<'a>(
        marker: &'a str,
        prefix: &str,
    ) -> Option<(u64, &'a str)> {
        let rest = marker.strip_prefix(prefix)?;
        let (generation, digest) = rest.split_once('-')?;
        let generation = generation.parse::<u64>().ok()?;
        if generation == 0
            || digest.len() != 64
            || !digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        Some((generation, digest))
    }

    fn parse_server_generation_marker(marker: &str) -> Option<(u64, &str)> {
        Self::parse_generation_marker_with_prefix(marker, SOVEREIGN_GENERATION_MARKER_PREFIX)
    }

    fn remote_server_generation_marker(generation: u64, digest: &str) -> String {
        format!("{SOVEREIGN_REMOTE_GENERATION_MARKER_PREFIX}{generation}-{digest}")
    }

    fn parse_remote_server_generation_marker(marker: &str) -> Option<(u64, &str)> {
        Self::parse_generation_marker_with_prefix(marker, SOVEREIGN_REMOTE_GENERATION_MARKER_PREFIX)
    }

    fn validate_generation_fence(
        existing_marker: Option<&str>,
        generation: u64,
        digest: &str,
    ) -> Result<(), AppError> {
        if generation == 0 {
            return Err(AppError::validation("Caddy route generation must be positive"));
        }
        let Some(existing_marker) = existing_marker else { return Ok(()); };
        let Some((current_generation, current_digest)) = Self::parse_server_generation_marker(existing_marker) else {
            return Err(AppError::unsupported(
                "Caddy server `srv0` already has an @id not owned by the Sovereign route generation marker; refusing to overwrite external identity metadata",
            ));
        };
        if generation < current_generation {
            return Err(AppError::Conflict("Caddy route generation", current_generation.min(i64::MAX as u64) as i64));
        }
        if generation == current_generation && digest != current_digest {
            return Err(AppError::Conflict("Caddy route generation content", current_generation.min(i64::MAX as u64) as i64));
        }
        Ok(())
    }

    fn desired_routes_digest(routes: &[DesiredRoute]) -> Result<String, AppError> {
        let mut canonical = routes.iter().collect::<Vec<_>>();
        canonical.sort_by(|left, right| left.host.cmp(&right.host));
        let bytes = serde_json::to_vec(&canonical)
            .map_err(|error| AppError::internal(format!("serialize canonical Caddy route intent: {error}")))?;
        Ok(hex::encode(sha2::Sha256::digest(bytes)))
    }

    fn local_route_value(
        host: &str,
        upstream_port: u16,
        timeout_secs: Option<u32>,
    ) -> Result<serde_json::Value, AppError> {
        let normalized = normalize_host(host)?;
        if normalized != host {
            return Err(AppError::validation("Caddy route host must already be canonical and lowercase"));
        }
        ensure_upstream_port_allowed(upstream_port)?;
        if let Some(timeout) = timeout_secs {
            if !(1..=120).contains(&timeout) {
                return Err(AppError::validation("Caddy route timeout must be between 1 and 120 seconds"));
            }
        }
        let mut handle = serde_json::Map::new();
        handle.insert("handler".into(), json!("reverse_proxy"));
        handle.insert("upstreams".into(), json!([{ "dial": format!("127.0.0.1:{upstream_port}") }]));
        if let Some(timeout) = timeout_secs {
            handle.insert("transport".into(), json!({
                "protocol": "http",
                "dial_timeout": format!("{timeout}s"),
                "read_timeout": format!("{timeout}s")
            }));
        }
        Ok(json!({
            "@id": Self::route_id(host),
            "match": [{ "host": [host] }],
            "handle": [serde_json::Value::Object(handle)],
            "terminal": true
        }))
    }

    fn route_hosts(route: &serde_json::Value) -> Vec<&str> {
        route.get("match").and_then(serde_json::Value::as_array)
            .map(|matchers| matchers.iter().flat_map(|matcher| {
                matcher.get("host").and_then(serde_json::Value::as_array)
                    .into_iter().flatten().filter_map(serde_json::Value::as_str)
            }).collect())
            .unwrap_or_default()
    }

    fn host_patterns_conflict(existing: &str, desired: &str) -> bool {
        let existing = existing.trim_end_matches('.').to_ascii_lowercase();
        let desired = desired.trim_end_matches('.').to_ascii_lowercase();
        if existing == "*" || existing == desired {
            return true;
        }
        if let Some(suffix) = existing.strip_prefix("*.") {
            return desired.len() > suffix.len()
                && desired.ends_with(suffix)
                && desired.as_bytes().get(desired.len() - suffix.len() - 1) == Some(&b'.');
        }
        // Unknown wildcard syntax is not interpreted optimistically: a
        // pattern we do not understand might shadow the desired hostname.
        existing.contains('*')
    }

    fn route_has_unparsed_host_selector(route: &serde_json::Value) -> bool {
        route.get("match").and_then(serde_json::Value::as_array)
            .is_some_and(|matchers| matchers.iter().any(|matcher| {
                matcher.get("host_regexp").is_some()
                    || matcher.get("host").is_some_and(|hosts| {
                        hosts.as_array().is_none_or(|values| {
                            values.is_empty() || values.iter().any(|value| !value.is_string())
                        })
                    })
            }))
    }

    fn is_managed_local_route(route: &serde_json::Value) -> bool {
        let Some(object) = route.as_object() else { return false; };
        if object.keys().any(|key| !["@id", "match", "handle", "terminal"].contains(&key.as_str())) {
            return false;
        }
        let Some(id) = route.get("@id").and_then(serde_json::Value::as_str) else { return false; };
        let Some(matchers) = route.get("match").and_then(serde_json::Value::as_array) else { return false; };
        if matchers.len() != 1 || matchers[0].as_object().is_none_or(|matcher| {
            matcher.len() != 1 || !matcher.contains_key("host")
        }) {
            return false;
        }
        let hosts = Self::route_hosts(route);
        if hosts.len() != 1 || id != Self::route_id(hosts[0]) || route.get("terminal").and_then(serde_json::Value::as_bool) != Some(true) {
            return false;
        }
        let Some(handles) = route.get("handle").and_then(serde_json::Value::as_array) else { return false; };
        if handles.len() != 1 { return false; }
        let handle = &handles[0];
        let Some(handle_object) = handle.as_object() else { return false; };
        if handle_object.keys().any(|key| !["handler", "upstreams", "transport"].contains(&key.as_str()))
            || handle.get("handler").and_then(serde_json::Value::as_str) != Some("reverse_proxy")
        {
            return false;
        }
        let Some(upstreams) = handle.get("upstreams").and_then(serde_json::Value::as_array) else { return false; };
        if upstreams.len() != 1 || upstreams[0].as_object().is_none_or(|upstream| upstream.len() != 1 || !upstream.contains_key("dial")) {
            return false;
        }
        let Some(dial) = upstreams[0].get("dial").and_then(serde_json::Value::as_str) else { return false; };
        let Ok(address) = dial.parse::<std::net::SocketAddr>() else { return false; };
        if let Some(transport) = handle.get("transport") {
            let Some(transport_object) = transport.as_object() else { return false; };
            if transport_object.keys().any(|key| !["protocol", "dial_timeout", "read_timeout"].contains(&key.as_str()))
                || transport.get("protocol").and_then(serde_json::Value::as_str) != Some("http")
            {
                return false;
            }
        }
        address.ip().is_loopback() && ensure_upstream_port_allowed(address.port()).is_ok()
    }

    fn build_managed_route_array(
        current: &[serde_json::Value],
        desired: &[DesiredRoute],
    ) -> Result<Vec<serde_json::Value>, AppError> {
        let mut next = Vec::with_capacity(current.len() + desired.len());
        let mut foreign = Vec::with_capacity(current.len());
        for route in current {
            let hosts = Self::route_hosts(route);
            if Self::is_managed_local_route(route) {
                // All recognized legacy Sovereign loopback routes are
                // replaced below from the authoritative desired snapshot.
                continue;
            }
            if Self::route_has_unparsed_host_selector(route)
                || hosts.iter().any(|existing| desired.iter().any(|wanted| {
                    Self::host_patterns_conflict(existing, &wanted.host)
                }))
            {
                return Err(AppError::Conflict("Caddy route ownership", 0));
            }
            foreign.push(route.clone());
        }
        let mut ordered = desired.iter().collect::<Vec<_>>();
        ordered.sort_by(|left, right| left.host.cmp(&right.host));
        // Sovereign exact-host routes precede foreign catch-all routes, while
        // the order of all foreign routes is preserved. Otherwise an earlier
        // terminal fallback could shadow a route that passed readback checks.
        for route in ordered {
            next.push(Self::local_route_value(&route.host, route.upstream_port, route.timeout_secs)?);
        }
        next.extend(foreign);
        Ok(next)
    }

    fn verify_managed_route_set(
        routes: &[serde_json::Value],
        desired: &[DesiredRoute],
    ) -> Result<(), AppError> {
        let mut observed = std::collections::HashMap::<String, (u16, Option<u32>)>::new();
        for route in routes.iter().filter(|route| Self::is_managed_local_route(route)) {
            let host = Self::route_hosts(route).first().copied().unwrap_or_default().to_string();
            let dial = route.pointer("/handle/0/upstreams/0/dial").and_then(serde_json::Value::as_str).unwrap_or_default();
            let port = dial.rsplit(':').next().and_then(|part| part.parse::<u16>().ok())
                .ok_or_else(|| AppError::upstream("Caddy readback contains a malformed managed upstream"))?;
            let timeout = route.pointer("/handle/0/transport/read_timeout").and_then(serde_json::Value::as_str)
                .and_then(|value| value.strip_suffix('s')).and_then(|value| value.parse::<u32>().ok());
            if observed.insert(host.clone(), (port, timeout)).is_some() {
                return Err(AppError::upstream(format!("Caddy readback contains duplicate Sovereign routes for {host}")));
            }
        }
        let expected = desired.iter().map(|route| (route.host.clone(), (route.upstream_port, route.timeout_secs)))
            .collect::<std::collections::HashMap<_, _>>();
        if observed != expected {
            return Err(AppError::upstream("Caddy accepted the route mutation but active-config readback does not match the requested generation"));
        }
        Ok(())
    }

    /// Inspect the Caddy process which actually owns this adapter's admin
    /// socket and enforce the minimum safe version for a future remote route
    /// activation. We intentionally do not run `caddy` from PATH: that could
    /// be a different binary from the process serving the admin API.
    ///
    /// The admin endpoint must be the IPv4 loopback listener. On Linux, the
    /// listener inode is resolved through `/proc/net/tcp` and `/proc/<pid>/fd`,
    /// then `/proc/<pid>/exe version` is invoked without a shell. The process
    /// start time and socket ownership are checked again after the probe to
    /// detect restart/PID-reuse races. Other platforms fail closed.
    pub async fn preflight_remote_upstream_support(
        &self,
    ) -> Result<CaddyRuntimePreflight, AppError> {
        #[cfg(not(target_os = "linux"))]
        {
            return Err(AppError::unsupported(
                "remote-upstream Caddy process attestation currently requires Linux /proc",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let port = parse_loopback_admin_port(&self.admin_url)?;
            let identity = tokio::task::spawn_blocking(move || find_caddy_admin_process(port))
                .await
                .map_err(|error| AppError::internal(format!("Caddy process probe task failed: {error}")))??;
            let executable = PathBuf::from(format!("/proc/{}/exe", identity.pid));
            let output = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::process::Command::new(&executable)
                    .env_clear()
                    .arg("version")
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .map_err(|_| AppError::upstream("timed out probing the active Caddy executable version"))?
            .map_err(|error| AppError::upstream(format!("execute active Caddy binary version probe: {error}")))?;
            if !output.status.success() {
                return Err(AppError::upstream(format!(
                    "active Caddy executable version probe exited with {}",
                    output.status
                )));
            }
            let version_output = String::from_utf8_lossy(&output.stdout);
            let (version, parsed) = parse_caddy_version(&version_output)?;
            let rechecked = tokio::task::spawn_blocking(move || find_caddy_admin_process(port))
                .await
                .map_err(|error| AppError::internal(format!("Caddy process recheck task failed: {error}")))??;
            if identity != rechecked {
                return Err(AppError::Conflict(
                    "Caddy admin process",
                    identity.process_start_time_ticks.min(i64::MAX as u64) as i64,
                ));
            }
            if parsed < (2, 11, 1) {
                return Err(AppError::unsupported(format!(
                    "remote upstream activation requires Caddy {} or newer; the active admin process reports {version}. Upgrade to a security-fixed build before enabling remote proxy mutations",
                    MIN_REMOTE_UPSTREAM_CADDY_VERSION
                )));
            }
            Ok(CaddyRuntimePreflight {
                version,
                pid: identity.pid,
                process_start_time_ticks: identity.process_start_time_ticks,
                admin_socket_inode: identity.admin_socket_inode,
            })
        }
    }

    fn remote_identity_dir(&self, upstream: &RemoteUpstream) -> PathBuf {
        self.identity_root
            .join(upstream.server_id.to_string())
            .join(upstream.identity_generation.to_string())
    }

    async fn read_remote_identity_material(
        &self,
        upstream: &RemoteUpstream,
    ) -> Result<(PathBuf, PathBuf, PathBuf, String), AppError> {
        upstream.validate()?;
        let generation_dir = self.remote_identity_dir(upstream);
        if !self.identity_root.is_absolute() {
            return Err(AppError::validation("remote proxy identity root must be absolute"));
        }
        let canonical_root = tokio::fs::canonicalize(&self.identity_root).await
            .map_err(|e| AppError::upstream(format!("canonicalize remote proxy identity root {}: {e}", self.identity_root.display())))?;
        if canonical_root != self.identity_root {
            return Err(AppError::validation("remote proxy identity root path must not contain symlinks or non-canonical components"));
        }
        verify_private_directory(&self.identity_root).await?;
        verify_private_directory(&self.identity_root.join(upstream.server_id.to_string())).await?;
        verify_private_directory(&generation_dir).await?;

        let ca_path = generation_dir.join("ca.pem");
        let client_cert_path = generation_dir.join("client.crt");
        let client_key_path = generation_dir.join("client.key");
        let ca = read_identity_file(&ca_path, IdentityFileKind::CertificateAuthority, 1024 * 1024).await?;
        let cert = read_identity_file(&client_cert_path, IdentityFileKind::ClientCertificate, 128 * 1024).await?;
        // Private key bytes are zeroized as soon as the candidate digest has
        // been computed. The digest detects same-generation file replacement
        // without exposing the key in candidate JSON or diagnostics.
        let key = read_identity_file(&client_key_path, IdentityFileKind::PrivateKey, 128 * 1024).await?;

        let ca_sha = hex::encode(sha2::Sha256::digest(&*ca));
        let cert_sha = hex::encode(sha2::Sha256::digest(&*cert));
        let key_sha = hex::encode(sha2::Sha256::digest(&*key));
        if ca_sha != upstream.trust_bundle_sha256 {
            return Err(AppError::validation("installed remote upstream CA bundle fingerprint does not match host identity metadata"));
        }
        if cert_sha != upstream.client_certificate_sha256 {
            return Err(AppError::validation("installed remote upstream client certificate fingerprint does not match host identity metadata"));
        }
        Ok((ca_path, client_cert_path, client_key_path, key_sha))
    }

    async fn build_remote_candidate_internal(
        &self,
        request: &RemoteRouteRequest,
    ) -> Result<RemoteRouteCandidate, AppError> {
        let host = normalize_host(&request.host)?;
        if host.starts_with("*.")
            || host != request.host
            || !host.contains('.')
            || host.len() > 253
            || host.parse::<std::net::IpAddr>().is_ok()
        {
            return Err(AppError::validation(
                "remote route host must be a canonical, non-wildcard DNS name (not an IP literal)",
            ));
        }
        if !(1..=120).contains(&request.timeout_secs) {
            return Err(AppError::validation("remote route timeout must be between 1 and 120 seconds"));
        }
        let (ca_path, cert_path, key_path, client_key_sha256) =
            self.read_remote_identity_material(&request.upstream).await?;
        let dial = request.upstream.socket_addr().to_string();
        let route_id = Self::route_id(&host);
        let config = json!({
            "@id": route_id,
            "match": [{ "host": [host] }],
            "handle": [{
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": dial }],
                "transport": {
                    "protocol": "http",
                    // Do not let HTTP(S)_PROXY environment variables redirect
                    // the authenticated host connection through an ambient proxy.
                    "network_proxy": { "from": "none" },
                    "dial_timeout": "5s",
                    "read_timeout": format!("{}s", request.timeout_secs),
                    "tls": {
                        "ca": {
                            "provider": "file",
                            "pem_files": [ca_path]
                        },
                        "client_certificate_file": cert_path,
                        "client_certificate_key_file": key_path,
                        "server_name": request.upstream.tls_server_name,
                        "handshake_timeout": "5s"
                    }
                }
            }],
            "terminal": true
        });
        // Hash the complete identity envelope as well as the rendered Caddy
        // JSON. The same dial/host with a different deployment or rotated
        // certificate generation must produce a different candidate digest.
        let digest_envelope = json!({
            "format": RemoteRouteConfigFormat::CaddyJsonV1,
            "host": &host,
            "upstream": &request.upstream,
            "client_key_sha256": &client_key_sha256,
            "config": &config
        });
        let encoded = serde_json::to_vec(&digest_envelope)
            .map_err(|e| AppError::internal(format!("serialize remote proxy candidate: {e}")))?;
        let config_sha256 = hex::encode(sha2::Sha256::digest(&encoded));
        Ok(RemoteRouteCandidate {
            format: RemoteRouteConfigFormat::CaddyJsonV1,
            host,
            upstream: request.upstream.clone(),
            route_id,
            client_key_sha256,
            config_sha256,
            config,
        })
    }

    fn remote_route_observation(
        &self,
        config: &serde_json::Value,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        let server = config.pointer("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::unsupported("Caddy server `srv0` is not configured"))?;
        let marker = match server.get("@id") {
            None => None,
            Some(value) => Some(value.as_str().ok_or_else(|| AppError::unsupported(
                "Caddy server `srv0` contains non-string generation ownership metadata",
            ))?),
        };
        let routes: &[serde_json::Value] = match server.get("routes") {
            Some(value) => value.as_array().ok_or_else(|| AppError::upstream("Caddy server `srv0` routes are not an array"))?,
            None => &[],
        };
        let active_generation = match marker {
            None => 0,
            Some(value) => {
                if let Some((generation, marker_digest)) = Self::parse_remote_server_generation_marker(value) {
                    let actual_digest = Self::caddy_routes_digest(routes)?;
                    if marker_digest != actual_digest {
                        return Err(AppError::Conflict("Caddy remote generation content", generation.min(i64::MAX as u64) as i64));
                    }
                    generation
                } else {
                    Self::parse_server_generation_marker(value)
                        .map(|(generation, _)| generation)
                        .ok_or_else(|| AppError::unsupported("Caddy server generation marker is malformed or externally owned"))?
                }
            }
        };
        let mut matching = routes.iter().filter(|route| {
            route.get("@id").and_then(serde_json::Value::as_str)
                == Some(transaction.candidate.route_id.as_str())
        });
        let found = matching.next();
        if matching.next().is_some() {
            return Err(AppError::upstream("Caddy active config contains duplicate route IDs for the target host"));
        }
        let (route_present, candidate_sha256) = match found {
            None => (false, None),
            Some(route) if route == &transaction.candidate.config => {
                (true, Some(transaction.candidate.config_sha256.clone()))
            }
            Some(route) => {
                let bytes = serde_json::to_vec(route)
                    .map_err(|error| AppError::internal(format!("serialize prior Caddy route observation: {error}")))?;
                (true, Some(hex::encode(sha2::Sha256::digest(bytes))))
            }
        };
        Ok(RemoteProxyEngineObservation { active_generation, route_present, candidate_sha256 })
    }

    fn caddy_routes_digest(routes: &[serde_json::Value]) -> Result<String, AppError> {
        let bytes = serde_json::to_vec(routes)
            .map_err(|error| AppError::internal(format!("serialize Caddy managed routes digest: {error}")))?;
        Ok(hex::encode(sha2::Sha256::digest(bytes)))
    }

    async fn capture_remote_engine_state(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineSnapshot, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Caddy {
            return Err(AppError::validation("Caddy engine snapshot received a non-Caddy transaction"));
        }
        let (config, _) = self.read_config_with_etag().await?;
        let encoded = serde_json::to_vec(&config)
            .map_err(|error| AppError::internal(format!("serialize Caddy rollback snapshot: {error}")))?;
        if encoded.is_empty() || encoded.len() > 16 * 1024 * 1024 {
            return Err(AppError::validation("Caddy rollback snapshot exceeds 16 MiB"));
        }
        let observation = self.remote_route_observation(&config, transaction)?;
        Ok(RemoteProxyEngineSnapshot {
            config: zeroize::Zeroizing::new(encoded.clone()),
            config_sha256: hex::encode(sha2::Sha256::digest(&encoded)),
            active_generation: observation.active_generation,
            previous_route_present: observation.route_present,
            previous_candidate_sha256: observation.candidate_sha256,
        })
    }

    async fn commit_remote_engine_candidate(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Caddy {
            return Err(AppError::validation("Caddy commit received a non-Caddy transaction"));
        }
        let runtime_before = self.preflight_remote_upstream_support().await?;
        let (initial_config, _) = self.read_config_with_etag().await?;
        let initial = self.remote_route_observation(&initial_config, transaction)?;
        if initial.active_generation == transaction.generation
            && initial.route_present
            && initial.candidate_sha256.as_deref() == Some(transaction.candidate.config_sha256.as_str())
        {
            let runtime_after = self.preflight_remote_upstream_support().await?;
            if runtime_before != runtime_after {
                return Err(AppError::Conflict("Caddy admin process changed during idempotent remote commit inspection", 0));
            }
            return Ok(initial);
        }
        if initial.active_generation != transaction.expected_previous_generation {
            return Err(AppError::Conflict("Caddy remote route generation", initial.active_generation.min(i64::MAX as u64) as i64));
        }

        // The full candidate syntax check is repeated immediately before the
        // mutation. Its active-config digest is then bound to the exact ETag
        // read used by the conditional PATCH below.
        let proof = self.preflight_remote_candidate(transaction).await?;
        proof.validate_for(transaction)?;
        let (config, etag) = self.read_config_with_etag().await?;
        let active_bytes = serde_json::to_vec(&config)
            .map_err(|error| AppError::internal(format!("serialize Caddy active config before commit: {error}")))?;
        let active_digest = hex::encode(sha2::Sha256::digest(&active_bytes));
        if active_digest != proof.active_config_sha256 {
            return Err(AppError::Conflict("Caddy config changed after syntax preflight", 0));
        }
        let before = self.remote_route_observation(&config, transaction)?;
        if before.active_generation != transaction.expected_previous_generation {
            return Err(AppError::Conflict("Caddy remote route generation changed after preflight", before.active_generation.min(i64::MAX as u64) as i64));
        }
        // The current Caddy remote-route builder rejects any pre-existing
        // route for this host. This is intentionally fail-closed until a
        // future increment adds a verified replacement policy for old remote
        // route generations; it cannot overwrite operator-owned routes.
        let mut proposed = Self::config_with_remote_candidate(&config, transaction)?;
        let server = proposed.pointer_mut("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::unsupported("Caddy server `srv0` is not configured"))?;
        let routes = server.get("routes").and_then(serde_json::Value::as_array)
            .ok_or_else(|| AppError::upstream("proposed Caddy routes are not an array"))?;
        let digest = Self::caddy_routes_digest(routes)?;
        server["@id"] = serde_json::Value::String(Self::remote_server_generation_marker(transaction.generation, &digest));
        let server = proposed.pointer("/apps/http/servers/srv0")
            .cloned().ok_or_else(|| AppError::internal("proposed Caddy server disappeared"))?;
        let url = format!("{}{}", self.admin_url, CADDY_SERVER_CONFIG_PATH);
        let response = self.client.patch(&url)
            .header(reqwest::header::IF_MATCH, etag)
            .json(&server)
            .send().await
            .map_err(|error| AppError::upstream(format!("Caddy remote proxy generation {} mutation: {error}", transaction.generation)))?;
        Self::finish_mutation_response(response, "remote proxy candidate commit").await?;
        let runtime_after = self.preflight_remote_upstream_support().await?;
        if runtime_before != runtime_after {
            return Err(AppError::upstream("Caddy admin process changed during remote proxy commit; active state requires inspection"));
        }

        let (active, _) = self.read_config_with_etag().await?;
        let observed = self.remote_route_observation(&active, transaction)?;
        if observed.active_generation != transaction.generation
            || !observed.route_present
            || observed.candidate_sha256.as_deref() != Some(transaction.candidate.config_sha256.as_str())
        {
            return Err(AppError::upstream("Caddy accepted remote route mutation but generation/route readback differs from the exact candidate"));
        }
        Ok(observed)
    }

    async fn restore_remote_engine_snapshot(
        &self,
        transaction: &RemoteProxyTransaction,
        previous_config_snapshot: &[u8],
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Caddy
            || expected_active_generation != transaction.generation
            || restore_generation <= transaction.generation
        {
            return Err(AppError::validation("Caddy restore transaction or generation CAS is invalid"));
        }
        if previous_config_snapshot.is_empty() || previous_config_snapshot.len() > 16 * 1024 * 1024 {
            return Err(AppError::validation("Caddy restore snapshot is empty or oversized"));
        }
        let snapshot: serde_json::Value = serde_json::from_slice(previous_config_snapshot)
            .map_err(|_| AppError::validation("Caddy restore snapshot is not valid JSON"))?;
        if !snapshot.is_object() {
            return Err(AppError::validation("Caddy restore snapshot root must be an object"));
        }
        let mut expected_after_commit = Self::config_with_remote_candidate(&snapshot, transaction)?;
        let expected_server = expected_after_commit.pointer_mut("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::unsupported("Caddy rollback snapshot has no `srv0` server"))?;
        let expected_routes = expected_server.get("routes").and_then(serde_json::Value::as_array)
            .ok_or_else(|| AppError::upstream("Caddy expected committed routes are not an array"))?;
        let expected_digest = Self::caddy_routes_digest(expected_routes)?;
        expected_server["@id"] = serde_json::Value::String(Self::remote_server_generation_marker(transaction.generation, &expected_digest));

        let runtime_before = self.preflight_remote_upstream_support().await?;
        let (active, etag) = self.read_config_with_etag().await?;
        let observed = self.remote_route_observation(&active, transaction)?;
        if observed.active_generation != expected_active_generation
            || !observed.route_present
            || observed.candidate_sha256.as_deref() != Some(transaction.candidate.config_sha256.as_str())
        {
            return Err(AppError::Conflict("Caddy remote route restore generation", observed.active_generation.min(i64::MAX as u64) as i64));
        }
        let active_server = active.pointer("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::upstream("Caddy active server disappeared before restore"))?;
        let expected_server = expected_after_commit.pointer("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::internal("expected Caddy server disappeared"))?;
        if active_server != expected_server {
            return Err(AppError::Conflict("Caddy server changed after remote prepare", expected_active_generation.min(i64::MAX as u64) as i64));
        }

        let mut previous_server = snapshot.pointer("/apps/http/servers/srv0")
            .cloned().ok_or_else(|| AppError::unsupported("Caddy rollback snapshot has no `srv0` server"))?;
        let previous_routes: &[serde_json::Value] = match previous_server.get("routes") {
            Some(value) => value.as_array().ok_or_else(|| AppError::upstream("Caddy previous route list is not an array"))?,
            None => &[],
        };
        let previous_digest = Self::caddy_routes_digest(previous_routes)?;
        previous_server["@id"] = serde_json::Value::String(Self::remote_server_generation_marker(restore_generation, &previous_digest));
        let url = format!("{}{}", self.admin_url, CADDY_SERVER_CONFIG_PATH);
        let response = self.client.patch(&url)
            .header(reqwest::header::IF_MATCH, etag)
            .json(&previous_server)
            .send().await
            .map_err(|error| AppError::upstream(format!("Caddy remote proxy restore: {error}")))?;
        Self::finish_mutation_response(response, "remote proxy restore").await?;
        let runtime_after = self.preflight_remote_upstream_support().await?;
        if runtime_before != runtime_after {
            return Err(AppError::upstream("Caddy admin process changed during remote proxy restore; restored state requires inspection"));
        }

        let (restored_config, _) = self.read_config_with_etag().await?;
        let restored = self.remote_route_observation(&restored_config, transaction)?;
        let prior_observation = {
            let previous_server_value = restored_config.pointer("/apps/http/servers/srv0")
                .ok_or_else(|| AppError::upstream("Caddy server disappeared after restore"))?;
            let routes: &[serde_json::Value] = match previous_server_value.get("routes") {
                Some(value) => value.as_array().ok_or_else(|| AppError::upstream("Caddy restored routes are not an array"))?,
                None => &[],
            };
            let mut matching = routes.iter().filter(|route| route.get("@id").and_then(serde_json::Value::as_str) == Some(transaction.candidate.route_id.as_str()));
            let route = matching.next();
            if matching.next().is_some() {
                return Err(AppError::upstream("Caddy restored config contains duplicate target route IDs"));
            }
            let digest = match route {
                None => None,
                Some(route) if route == &transaction.candidate.config => {
                    Some(transaction.candidate.config_sha256.clone())
                }
                Some(route) => Some(hex::encode(sha2::Sha256::digest(serde_json::to_vec(route)
                    .map_err(|error| AppError::internal(format!("serialize restored Caddy route: {error}")))?))),
            };
            RemoteProxyEngineObservation {
                active_generation: restored.active_generation,
                route_present: route.is_some(),
                candidate_sha256: digest,
            }
        };
        if prior_observation.active_generation != restore_generation {
            return Err(AppError::upstream("Caddy restore generation marker readback mismatch"));
        }
        Ok(prior_observation)
    }

    /// Build a complete, non-mutating Caddy config containing the candidate
    /// route. Existing route order is preserved, while the exact-host remote
    /// route is placed first so it cannot be shadowed by a foreign catch-all.
    fn config_with_remote_candidate(
        config: &serde_json::Value,
        transaction: &RemoteProxyTransaction,
    ) -> Result<serde_json::Value, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Caddy {
            return Err(AppError::validation("Caddy preflight received a non-Caddy transaction"));
        }
        let mut proposed = config.clone();
        let server = proposed.pointer_mut("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::unsupported("Caddy server `srv0` is not configured; refusing to invent listener settings"))?;
        if !server.is_object() {
            return Err(AppError::upstream("Caddy server `srv0` config is not an object"));
        }
        let routes = match server.get("routes") {
            Some(value) => value.as_array().cloned().ok_or_else(|| {
                AppError::unsupported("Caddy server `srv0` routes are not a JSON array")
            })?,
            None => Vec::new(),
        };
        for route in &routes {
            let route_id = route.get("@id").and_then(serde_json::Value::as_str);
            let hosts = Self::route_hosts(route);
            if route_id == Some(transaction.candidate.route_id.as_str())
                || Self::route_has_unparsed_host_selector(route)
                || hosts.is_empty()
                || hosts.iter().any(|existing| {
                    Self::host_patterns_conflict(existing, transaction.host())
                })
            {
                return Err(AppError::Conflict("Caddy remote route ownership", 0));
            }
        }
        let mut next_routes = Vec::with_capacity(routes.len() + 1);
        next_routes.push(transaction.candidate.config.clone());
        next_routes.extend(routes);
        server["routes"] = serde_json::Value::Array(next_routes);
        Ok(proposed)
    }

    async fn write_caddy_preflight_config(
        &self,
        operation_id: uuid::Uuid,
        config: &serde_json::Value,
    ) -> Result<PathBuf, AppError> {
        let encoded = serde_json::to_vec(config)
            .map_err(|error| AppError::internal(format!("serialize proposed Caddy config: {error}")))?;
        if encoded.is_empty() || encoded.len() > 16 * 1024 * 1024 {
            return Err(AppError::validation("proposed Caddy config exceeds the 16 MiB preflight limit"));
        }
        verify_private_directory(&self.identity_root).await?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = self.identity_root.join(format!(
            ".remote-proxy-preflight-{operation_id}-{}-{nonce}.json",
            std::process::id(),
        ));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600).custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        let mut file = options.open(&path).await
            .map_err(|error| AppError::upstream(format!("create private Caddy preflight config: {error}")))?;
        if let Err(error) = file.write_all(&encoded).await {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(AppError::upstream(format!("write private Caddy preflight config: {error}")));
        }
        if let Err(error) = file.sync_all().await {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(AppError::upstream(format!("sync private Caddy preflight config: {error}")));
        }
        Ok(path)
    }

    async fn validate_proposed_caddy_config(
        &self,
        runtime: &CaddyRuntimePreflight,
        path: &Path,
    ) -> Result<(), AppError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (runtime, path);
            return Err(AppError::unsupported("Caddy remote candidate preflight requires Linux process attestation"));
        }
        #[cfg(target_os = "linux")]
        {
            let executable = PathBuf::from(format!("/proc/{}/exe", runtime.pid));
            let output = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new(&executable)
                    .env_clear()
                    .arg("validate")
                    .arg("--config")
                    .arg(path)
                    .arg("--adapter")
                    .arg("json")
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .map_err(|_| AppError::upstream("timed out validating the proposed Caddy remote route config"))?
            .map_err(|error| AppError::upstream(format!("execute active Caddy validate: {error}")))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppError::validation(format!(
                    "active Caddy executable rejected the proposed remote route config: {}",
                    stderr.chars().take(500).collect::<String>()
                )));
            }
            Ok(())
        }
    }

    async fn add_route_with_policy(
        &self,
        host: &str,
        upstream_port: u16,
        timeout_secs: Option<u32>,
        limit: Option<sovereign_core::ports::RateLimit>,
    ) -> Result<(), AppError> {
        if limit.is_some() {
            return Err(AppError::unsupported(
                "rate limiting is unsupported on standard Caddy engine",
            ));
        }
        let normalized = normalize_host(host)?;
        let route = Self::local_route_value(&normalized, upstream_port, timeout_secs)?;
        let (config, etag) = self.read_config_with_etag().await?;
        let mut server = config.pointer("/apps/http/servers/srv0")
            .cloned()
            .ok_or_else(|| AppError::unsupported("Caddy server `srv0` is not configured"))?;
        Self::ensure_legacy_route_mutation_mode(&server)?;
        let current_routes = match server.get("routes") {
            Some(value) => value.as_array().cloned().ok_or_else(|| AppError::unsupported(
                "Caddy server `srv0` routes are not a JSON array",
            ))?,
            None => Vec::new(),
        };
        let target_id = Self::route_id(&normalized);
        let existing_index = current_routes.iter().position(|item|
            item.get("@id").and_then(serde_json::Value::as_str) == Some(target_id.as_str())
        );
        if let Some(index) = existing_index {
            let existing = &current_routes[index];
            if !Self::is_managed_local_route(existing)
                || Self::route_hosts(existing).first().copied() != Some(normalized.as_str())
            {
                return Err(AppError::Conflict("Caddy route ownership", 0));
            }
        }
        let conflicting_routes = current_routes.iter().filter(|item| {
            let item_id = item.get("@id").and_then(serde_json::Value::as_str);
            if item_id == Some(target_id.as_str()) && Self::is_managed_local_route(item) {
                return true;
            }
            let hosts = Self::route_hosts(item);
            Self::route_has_unparsed_host_selector(item)
                || hosts.is_empty()
                || hosts.iter().any(|candidate| Self::host_patterns_conflict(candidate, &normalized))
        }).count();
        let expected_conflicts = usize::from(existing_index.is_some());
        if conflicting_routes != expected_conflicts {
            return Err(AppError::Conflict("Caddy route ownership", 0));
        }

        let mut next_routes = current_routes;
        if let Some(index) = existing_index {
            next_routes[index] = route;
        } else {
            next_routes.push(route);
        }
        server["routes"] = serde_json::Value::Array(next_routes);
        let url = format!("{}{}", self.admin_url, CADDY_SERVER_CONFIG_PATH);
        let response = self.client.patch(&url)
            .header(reqwest::header::IF_MATCH, etag)
            .json(&server)
            .send().await
            .map_err(|error| AppError::upstream(format!("Caddy add_route {normalized}: {error}")))?;
        Self::finish_mutation_response(response, "add_route").await?;

        let (readback, _) = self.read_config_with_etag().await?;
        let observations = route_census(&readback);
        let matches = observations.iter().filter(|observation| observation.host == normalized).collect::<Vec<_>>();
        let expected_upstream = format!("127.0.0.1:{upstream_port}");
        if matches.len() != 1
            || matches[0].upstream.as_deref() != Some(expected_upstream.as_str())
            || matches[0].timeout_secs != timeout_secs
        {
            return Err(AppError::upstream("Caddy acknowledged add_route but active-config readback did not verify the requested route"));
        }
        info!(host = %normalized, upstream_port, "caddy route added and verified");
        Ok(())
    }


}

#[async_trait]
impl RemoteProxyCandidatePreflightPort for CaddyProxy {
    fn engine(&self) -> ProxyEngine {
        ProxyEngine::Caddy
    }

    async fn preflight_remote_candidate(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Caddy {
            return Err(AppError::validation("Caddy preflight received a non-Caddy transaction"));
        }
        let runtime_before = self.preflight_remote_upstream_support().await?;
        let (_, _, _, client_key_sha256) = self
            .read_remote_identity_material(&transaction.candidate.upstream)
            .await?;
        if client_key_sha256 != transaction.candidate.client_key_sha256 {
            return Err(AppError::validation(
                "installed remote upstream client private key fingerprint differs from the candidate",
            ));
        }
        let (active_config, _) = self.read_config_with_etag().await?;
        let proposed = Self::config_with_remote_candidate(&active_config, transaction)?;
        let active_config_bytes = serde_json::to_vec(&active_config)
            .map_err(|error| AppError::internal(format!("serialize active Caddy config digest: {error}")))?;
        let active_config_sha256 = hex::encode(sha2::Sha256::digest(&active_config_bytes));
        let path = self.write_caddy_preflight_config(transaction.operation_id, &proposed).await?;
        let validation = self.validate_proposed_caddy_config(&runtime_before, &path).await;
        let _ = tokio::fs::remove_file(&path).await;
        validation?;
        let (config_after, _) = self.read_config_with_etag().await?;
        let config_after_bytes = serde_json::to_vec(&config_after)
            .map_err(|error| AppError::internal(format!("serialize Caddy config after preflight: {error}")))?;
        if hex::encode(sha2::Sha256::digest(&config_after_bytes)) != active_config_sha256 {
            return Err(AppError::Conflict("Caddy active config changed during remote candidate preflight", 0));
        }
        let runtime_after = self.preflight_remote_upstream_support().await?;
        if runtime_before != runtime_after {
            return Err(AppError::Conflict(
                "Caddy admin process changed during remote candidate preflight",
                runtime_before.process_start_time_ticks.min(i64::MAX as u64) as i64,
            ));
        }
        let result = RemoteProxyCandidatePreflight {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256()?,
            engine: ProxyEngine::Caddy,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            active_config_sha256,
            method: RemoteProxyPreflightMethod::CaddyValidateJsonV1,
            validated_at: sovereign_core::domain::Timestamp::now(),
        };
        result.validate_for(transaction)?;
        Ok(result)
    }
}

#[async_trait]
impl RemoteProxyEnginePort for CaddyProxy {
    fn engine(&self) -> ProxyEngine { ProxyEngine::Caddy }

    async fn capture_remote_route_state(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineSnapshot, AppError> {
        self.capture_remote_engine_state(transaction).await
    }

    async fn preflight_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError> {
        CaddyProxy::preflight_remote_candidate(self, transaction).await
    }

    async fn commit_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        self.commit_remote_engine_candidate(transaction).await
    }

    async fn readback_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        let runtime_before = self.preflight_remote_upstream_support().await?;
        let (config, _) = self.read_config_with_etag().await?;
        let runtime_after = self.preflight_remote_upstream_support().await?;
        if runtime_before != runtime_after {
            return Err(AppError::Conflict("Caddy admin process changed during remote route readback", 0));
        }
        self.remote_route_observation(&config, transaction)
    }

    async fn restore_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
        previous_config_snapshot: &[u8],
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        self.restore_remote_engine_snapshot(
            transaction, previous_config_snapshot, expected_active_generation, restore_generation,
        ).await
    }
}

#[async_trait]
impl ProxyPort for CaddyProxy {
    async fn inspect(&self) -> Result<ProxySnapshot, AppError> {
        let url = self.config_url();
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| AppError::upstream(format!("caddy config read from {url}: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::upstream(format!(
                "caddy config read returned {status}: {}",
                body.chars().take(500).collect::<String>()
            )));
        }
        let cfg: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| AppError::upstream(format!("caddy config parse: {e}")))?;
        Ok(ProxySnapshot {
            engine: ProxyEngine::Caddy,
            routes: route_census(&cfg),
        })
    }

    /// Apply an entire managed route generation with one atomic Caddy config
    /// mutation. The generation/digest marker is stored on `srv0` via Caddy's
    /// generic `@id` metadata, so it survives process restarts. The root ETag
    /// protects this server replacement against *all* concurrent config
    /// writers, including clients outside this process.
    async fn apply_candidate(
        &self,
        generation: u64,
        routes: &[DesiredRoute],
    ) -> Result<(), AppError> {
        if generation == 0 {
            return Err(AppError::validation("Caddy route generation must be positive"));
        }
        let mut seen = std::collections::HashSet::new();
        for route in routes {
            let host = normalize_host(&route.host)?;
            if host != route.host {
                return Err(AppError::validation("desired Caddy route hosts must be canonical and lowercase"));
            }
            if !seen.insert(route.host.as_str()) {
                return Err(AppError::validation(format!("duplicate desired Caddy route host {}", route.host)));
            }
            ensure_upstream_port_allowed(route.upstream_port)?;
            if route.timeout_secs.is_some_and(|timeout| !(1..=120).contains(&timeout)) {
                return Err(AppError::validation("desired Caddy route timeout must be between 1 and 120 seconds"));
            }
            if route.limit.is_some() {
                return Err(AppError::unsupported("rate limiting is unsupported on standard Caddy engine"));
            }
        }
        let digest = Self::desired_routes_digest(routes)?;
        let marker = Self::server_generation_marker(generation, &digest);
        let (config, etag) = self.read_config_with_etag().await?;
        let mut server = config.pointer("/apps/http/servers/srv0").cloned()
            .ok_or_else(|| AppError::unsupported("Caddy server `srv0` is not configured; refusing to invent listener settings"))?;
        if !server.is_object() {
            return Err(AppError::upstream("Caddy server `srv0` config is not an object"));
        }
        Self::validate_generation_fence(
            server.get("@id").and_then(serde_json::Value::as_str),
            generation,
            &digest,
        )?;
        let current_routes = server.get("routes").and_then(serde_json::Value::as_array)
            .cloned().unwrap_or_default();
        if server.get("routes").is_some() && !server.get("routes").is_some_and(serde_json::Value::is_array) {
            return Err(AppError::unsupported("Caddy server `srv0` routes are not a JSON array"));
        }
        let next_routes = Self::build_managed_route_array(&current_routes, routes)?;
        let expected_foreign_routes = next_routes.iter()
            .skip(routes.len())
            .cloned()
            .collect::<Vec<_>>();
        server["routes"] = serde_json::Value::Array(next_routes);
        server["@id"] = serde_json::Value::String(marker.clone());

        let url = format!("{}{}", self.admin_url, CADDY_SERVER_CONFIG_PATH);
        let response = self.client.patch(&url)
            .header(reqwest::header::IF_MATCH, etag)
            .json(&server)
            .send().await
            .map_err(|error| AppError::upstream(format!("Caddy atomic route generation {generation}: {error}")))?;
        Self::finish_mutation_response(response, "atomic route generation apply").await?;

        let (readback, _) = self.read_config_with_etag().await?;
        let active_server = readback.pointer("/apps/http/servers/srv0")
            .ok_or_else(|| AppError::upstream("Caddy accepted route generation but `srv0` disappeared from active config"))?;
        if active_server.get("@id").and_then(serde_json::Value::as_str) != Some(marker.as_str()) {
            return Err(AppError::upstream("Caddy accepted route generation but generation marker readback does not match"));
        }
        let active_routes = active_server.get("routes").and_then(serde_json::Value::as_array)
            .ok_or_else(|| AppError::upstream("Caddy active route generation is not an array"))?;
        Self::verify_managed_route_set(active_routes, routes)?;
        let active_foreign_routes = active_routes.iter()
            .filter(|route| !Self::is_managed_local_route(route))
            .cloned()
            .collect::<Vec<_>>();
        if active_foreign_routes != expected_foreign_routes {
            return Err(AppError::upstream("Caddy route generation readback changed an unowned route; refusing to credit the generation"));
        }
        info!(generation, route_count = routes.len(), digest = %digest, "caddy route generation applied and verified");
        Ok(())
    }

    async fn add_route(&self, host: &str, upstream_port: u16) -> Result<(), AppError> {
        self.add_route_with_policy(host, upstream_port, None, None).await
    }

    async fn remove_route(&self, host: &str) -> Result<(), AppError> {
        let normalized = normalize_host(host)?;
        let (config, etag) = self.read_config_with_etag().await?;
        let Some(mut server) = config.pointer("/apps/http/servers/srv0").cloned() else {
            return Ok(());
        };
        Self::ensure_legacy_route_mutation_mode(&server)?;
        let mut routes = match server.get("routes") {
            Some(value) => value.as_array().cloned().ok_or_else(|| AppError::unsupported(
                "Caddy server `srv0` routes are not a JSON array",
            ))?,
            None => return Ok(()),
        };
        let target_id = Self::route_id(&normalized);
        let target_index = routes.iter().position(|route|
            route.get("@id").and_then(serde_json::Value::as_str) == Some(target_id.as_str())
        );
        let Some(index) = target_index else {
            if routes.iter().any(|route| {
                let hosts = Self::route_hosts(route);
                Self::route_has_unparsed_host_selector(route)
                    || hosts.is_empty()
                    || hosts.iter().any(|candidate| Self::host_patterns_conflict(candidate, &normalized))
            }) {
                return Err(AppError::Conflict("Caddy route ownership", 0));
            }
            return Ok(());
        };
        let target = &routes[index];
        if !Self::is_managed_local_route(target) || Self::route_hosts(target).first().copied() != Some(normalized.as_str()) {
            return Err(AppError::Conflict("Caddy route ownership", 0));
        }
        if routes.iter().enumerate().any(|(other_index, route)| {
            if other_index == index { return false; }
            let hosts = Self::route_hosts(route);
            Self::route_has_unparsed_host_selector(route)
                || hosts.is_empty()
                || hosts.iter().any(|candidate| Self::host_patterns_conflict(candidate, &normalized))
        }) {
            return Err(AppError::Conflict("Caddy route ownership", 0));
        }
        routes.remove(index);
        server["routes"] = serde_json::Value::Array(routes);
        let url = format!("{}{}", self.admin_url, CADDY_SERVER_CONFIG_PATH);
        let response = self.client.patch(&url)
            .header(reqwest::header::IF_MATCH, etag)
            .json(&server)
            .send().await
            .map_err(|error| AppError::upstream(format!("Caddy remove_route {normalized}: {error}")))?;
        Self::finish_mutation_response(response, "remove_route").await?;

        let (readback, _) = self.read_config_with_etag().await?;
        if route_census(&readback).iter().any(|observation| observation.host == normalized) {
            return Err(AppError::upstream("Caddy acknowledged remove_route but active-config readback still contains the route"));
        }
        info!(host = %normalized, "caddy route removed and verified");
        Ok(())
    }

    async fn reload(&self) -> Result<(), AppError> {
        // V0: Caddy applies admin-API mutations live (no `caddy reload`
        // is required). The trait method exists for V1 fail-over; we
        // no-op with an info log so operators can see the call happened.
        info!("caddy reload called (no-op in V0; admin-API mutations are live)");
        Ok(())
    }

    async fn build_remote_candidate(
        &self,
        request: &RemoteRouteRequest,
    ) -> Result<RemoteRouteCandidate, AppError> {
        self.build_remote_candidate_internal(request).await
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CaddyProcessIdentity {
    pid: u32,
    process_start_time_ticks: u64,
    admin_socket_inode: u64,
}

#[cfg(target_os = "linux")]
fn parse_loopback_admin_port(admin_url: &str) -> Result<u16, AppError> {
    let authority = admin_url
        .strip_prefix("http://")
        .ok_or_else(|| AppError::validation("remote proxy preflight requires an HTTP loopback Caddy admin URL"))?;
    if authority.contains('/') || authority.contains('@') || authority.contains('?') || authority.contains('#') {
        return Err(AppError::validation("Caddy admin URL must contain only a loopback socket authority"));
    }
    let address: std::net::SocketAddr = authority
        .parse()
        .map_err(|_| AppError::validation("Caddy admin URL must use an explicit IPv4 loopback socket address"))?;
    if address.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        return Err(AppError::validation("Caddy admin URL must be bound to 127.0.0.1 for remote-upstream preflight"));
    }
    Ok(address.port())
}

#[cfg(target_os = "linux")]
fn parse_proc_tcp_listener_inode(contents: &str, port: u16) -> Result<u64, AppError> {
    let mut matches = Vec::new();
    for line in contents.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[3] != "0A" {
            continue;
        }
        let Some((address_hex, port_hex)) = fields[1].rsplit_once(':') else {
            continue;
        };
        let Ok(found_port) = u16::from_str_radix(port_hex, 16) else {
            continue;
        };
        if found_port != port {
            continue;
        }
        let Ok(address_num) = u32::from_str_radix(address_hex, 16) else {
            continue;
        };
        let address = std::net::Ipv4Addr::from(address_num.to_le_bytes());
        // Do not attest a wildcard-bound or non-loopback admin API. The
        // default admin surface is a local-only control interface.
        if address != std::net::Ipv4Addr::LOCALHOST {
            continue;
        }
        let inode = fields[9].parse::<u64>()
            .map_err(|_| AppError::upstream("invalid socket inode in /proc/net/tcp"))?;
        if inode == 0 {
            return Err(AppError::upstream("Caddy admin listener has an invalid socket inode"));
        }
        matches.push(inode);
    }
    matches.sort_unstable();
    matches.dedup();
    match matches.as_slice() {
        [inode] => Ok(*inode),
        [] => Err(AppError::upstream(format!("no 127.0.0.1:{port} Caddy admin listener found in /proc/net/tcp"))),
        _ => Err(AppError::upstream(format!("multiple 127.0.0.1:{port} admin listeners found; refusing ambiguous Caddy process attestation"))),
    }
}

#[cfg(target_os = "linux")]
fn process_start_time_ticks(pid: u32) -> Result<u64, AppError> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|error| AppError::upstream(format!("read Caddy process stat: {error}")))?;
    let close = stat.rfind(')')
        .ok_or_else(|| AppError::upstream("malformed /proc process stat record"))?;
    // The remaining record begins with field 3 (state); starttime is field 22.
    stat[close + 1..]
        .split_whitespace()
        .nth(19)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| AppError::upstream("Caddy process start-time field is missing or malformed"))
}

#[cfg(target_os = "linux")]
fn find_pid_owning_socket(inode: u64) -> Result<u32, AppError> {
    let entries = std::fs::read_dir("/proc")
        .map_err(|error| AppError::upstream(format!("enumerate /proc for Caddy admin socket owner: {error}")))?;
    let target = format!("socket:[{inode}]");
    let mut owners = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        let owns = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .ok()
                .is_some_and(|path| path.to_string_lossy() == target)
        });
        if owns {
            owners.push(pid);
        }
    }
    owners.sort_unstable();
    owners.dedup();
    match owners.as_slice() {
        [pid] => Ok(*pid),
        [] => Err(AppError::upstream("cannot identify process owning the Caddy admin socket; /proc fd access is restricted or the listener disappeared")),
        _ => Err(AppError::upstream("multiple processes own the Caddy admin socket; refusing ambiguous version attestation")),
    }
}

#[cfg(target_os = "linux")]
fn find_caddy_admin_process(port: u16) -> Result<CaddyProcessIdentity, AppError> {
    let tcp = std::fs::read_to_string("/proc/net/tcp")
        .map_err(|error| AppError::upstream(format!("read /proc/net/tcp for Caddy admin listener: {error}")))?;
    let inode = parse_proc_tcp_listener_inode(&tcp, port)?;
    let pid = find_pid_owning_socket(inode)?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map_err(|error| AppError::upstream(format!("read active Caddy process name: {error}")))?;
    if comm.trim() != "caddy" {
        return Err(AppError::upstream(format!("admin socket owner process name is `{}`, not `caddy`", comm.trim())));
    }
    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map_err(|error| AppError::upstream(format!("resolve active Caddy executable: {error}")))?;
    if executable.to_string_lossy().ends_with(" (deleted)") {
        return Err(AppError::upstream("active Caddy executable has been deleted/replaced on disk; restart Caddy before remote route activation"));
    }
    let metadata = std::fs::metadata(format!("/proc/{pid}/exe"))
        .map_err(|error| AppError::upstream(format!("inspect active Caddy executable: {error}")))?;
    if !metadata.is_file() || metadata.mode() & 0o022 != 0 || metadata.uid() != 0 {
        return Err(AppError::validation("active Caddy executable must be a root-owned regular file without group/world write permissions"));
    }
    Ok(CaddyProcessIdentity {
        pid,
        process_start_time_ticks: process_start_time_ticks(pid)?,
        admin_socket_inode: inode,
    })
}

fn parse_caddy_version(output: &str) -> Result<(String, (u64, u64, u64)), AppError> {
    let token = output.split_whitespace().next()
        .ok_or_else(|| AppError::upstream("active Caddy version output is empty"))?;
    let version = token.strip_prefix('v').unwrap_or(token);
    if version.contains('-') || version.contains('+') {
        return Err(AppError::unsupported("prerelease or build-suffixed Caddy versions are not accepted for remote-upstream activation"));
    }
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u64>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
    let patch = parts.next().and_then(|part| part.parse::<u64>().ok());
    if parts.next().is_some() {
        return Err(AppError::upstream("active Caddy version has an unexpected format"));
    }
    let parsed = match (major, minor, patch) {
        (Some(major), Some(minor), Some(patch)) => (major, minor, patch),
        _ => return Err(AppError::upstream("active Caddy version is not a stable semantic version")),
    };
    Ok((version.to_string(), parsed))
}

#[derive(Clone, Copy)]
enum IdentityFileKind {
    CertificateAuthority,
    ClientCertificate,
    PrivateKey,
}

async fn verify_private_directory(path: &Path) -> Result<(), AppError> {
    let metadata = tokio::fs::symlink_metadata(path).await
        .map_err(|e| AppError::upstream(format!("remote proxy identity directory {} unavailable: {e}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::validation(format!("remote proxy identity path {} must be a real directory, not a symlink", path.display())));
    }
    #[cfg(unix)]
    {
        if metadata.mode() & 0o022 != 0 {
            return Err(AppError::validation(format!("remote proxy identity directory {} is group/world writable", path.display())));
        }
    }
    #[cfg(not(unix))]
    {
        return Err(AppError::unsupported("remote proxy mTLS identity validation currently requires Unix permissions"));
    }
    Ok(())
}

async fn read_identity_file(
    path: &Path,
    kind: IdentityFileKind,
    max_bytes: usize,
) -> Result<zeroize::Zeroizing<Vec<u8>>, AppError> {
    #[cfg(not(unix))]
    {
        let _ = (path, kind, max_bytes);
        return Err(AppError::unsupported(
            "remote proxy mTLS identity validation currently requires Unix no-follow file opens",
        ));
    }
    #[cfg(unix)]
    {
        // O_NOFOLLOW closes the symlink-swap window between path validation
        // and open. All metadata checks below are performed on the opened
        // file descriptor, not on a second path lookup.
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        let mut file = match options.open(path).await {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(AppError::validation(format!(
                    "remote proxy identity file {} must not be a symlink", path.display()
                )));
            }
            Err(error) => {
                return Err(AppError::upstream(format!(
                    "remote proxy identity file {} unavailable: {error}", path.display()
                )));
            }
        };
        let metadata = file.metadata().await
            .map_err(|e| AppError::upstream(format!("stat remote proxy identity file {}: {e}", path.display())))?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes as u64 {
            return Err(AppError::validation(format!(
                "remote proxy identity file {} must be a bounded, non-empty regular file", path.display()
            )));
        }
        if metadata.nlink() != 1 || metadata.mode() & 0o022 != 0 || metadata.mode() & 0o400 == 0 {
            return Err(AppError::validation(format!(
                "remote proxy identity file {} has unsafe hardlinks or permissions", path.display()
            )));
        }
        if matches!(kind, IdentityFileKind::PrivateKey) && metadata.mode() & 0o077 != 0 {
            return Err(AppError::validation(
                "remote proxy client private key must have owner-only permissions",
            ));
        }

        // Reserve the full read ceiling before touching private-key bytes. If
        // the file grows after fstat, Vec must not reallocate and free an old
        // buffer containing key material before Zeroizing can clear it.
        let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(max_bytes.saturating_add(1)));
        (&mut file).take(max_bytes as u64 + 1).read_to_end(&mut *bytes).await
            .map_err(|e| AppError::upstream(format!("read remote proxy identity file {}: {e}", path.display())))?;
        if bytes.is_empty() || bytes.len() > max_bytes {
            return Err(AppError::validation("remote proxy identity file changed size while being read"));
        }
        let content = std::str::from_utf8(&*bytes)
            .map_err(|_| AppError::validation("remote proxy identity material must be PEM text"))?;
        match kind {
            IdentityFileKind::CertificateAuthority | IdentityFileKind::ClientCertificate => {
                if !content.contains("-----BEGIN CERTIFICATE-----") {
                    return Err(AppError::validation("remote proxy certificate material is not a PEM certificate"));
                }
            }
            IdentityFileKind::PrivateKey => {
                if !(content.contains("-----BEGIN PRIVATE KEY-----")
                    || content.contains("-----BEGIN RSA PRIVATE KEY-----")
                    || content.contains("-----BEGIN EC PRIVATE KEY-----"))
                {
                    return Err(AppError::validation("remote proxy client key is not a recognized PEM private key"));
                }
            }
        }
        Ok(bytes)
    }
}

/// Extract the live route census from Caddy's `/config/` document.
///
/// Caddy's active config represents routes as an array; some older test
/// fixtures and exported documents use an object keyed by route id. Both
/// representations are observed. This is deliberately a *best-effort
/// observation*: a route whose shape the parser does not recognize still
/// has to appear in the census — silently skipping it would hide drift from
/// the reconciler and could turn "absent → create" into a duplicate-route
/// decision instead. Unparsed array entries are reported by `@id` or index.
pub fn route_census(config: &serde_json::Value) -> Vec<RouteObservation> {
    let Some(routes) = config.pointer("/apps/http/servers/srv0/routes") else {
        return Vec::new();
    };
    let entries: Vec<(String, &serde_json::Value)> = match routes {
        serde_json::Value::Array(items) => items.iter().enumerate().map(|(index, route)| {
            let id = route.get("@id").and_then(serde_json::Value::as_str)
                .map(str::to_string).unwrap_or_else(|| format!("route-index-{index}"));
            (id, route)
        }).collect(),
        serde_json::Value::Object(items) => items.iter().map(|(id, route)| (id.clone(), route)).collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::with_capacity(entries.len());
    for (id, route) in entries {
        let hosts = CaddyProxy::route_hosts(route);
        let observed_hosts = if hosts.is_empty() {
            tracing::warn!(route_id = %id, "caddy route without a recognized host match; reporting it under its route id");
            vec![id.clone()]
        } else {
            hosts.into_iter().map(str::to_string).collect()
        };
        let upstream = route
            .pointer("/handle/0/upstreams/0/dial")
            .and_then(|d| d.as_str())
            .map(str::to_string);
        let timeout_secs = route
            .pointer("/handle/0/transport/read_timeout")
            .and_then(|t| t.as_str())
            .and_then(|s| s.strip_suffix('s'))
            .and_then(|s| s.parse::<u32>().ok());
        for host in observed_hosts {
            out.push(RouteObservation { host, upstream: upstream.clone(), timeout_secs, limit: None });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_id_replaces_unsafe_chars() {
        assert_eq!(CaddyProxy::route_id("example.com"), "route-example_com");
        assert_eq!(CaddyProxy::route_id("a-b-c"), "route-a-b-c");
        assert_eq!(CaddyProxy::route_id("a/b?c#d"), "route-a_b_c_d");
    }

    #[test]
    fn route_path_is_stable() {
        assert_eq!(
            CaddyProxy::route_path("abc12345.sovereign.local"),
            "/config/apps/http/servers/srv0/routes/route-abc12345_sovereign_local"
        );
    }

    #[test]
    fn route_id_starts_with_route_prefix() {
        // The prefix is what makes it grep-able in `curl http://127.0.0.1:2019/config/`.
        assert!(CaddyProxy::route_id("foo").starts_with("route-"));
    }

    // The real round-trip (PUT + curl + DELETE) is covered by the
    // `testcontainers` integration test in `tests/caddy_integration.rs`
    // and is gated on the dev machine having a Docker daemon — see
    // the test file for the skip conditions.

    #[tokio::test]
    async fn add_route_rejects_empty_host() {
        // No Caddy needed — this is a validation path.
        let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
        let err = proxy.add_route("", 8080).await.unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn add_route_rejects_zero_port() {
        let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
        let err = proxy.add_route("foo.example", 0).await.unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn add_route_rejects_platform_reserved_port() {
        let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
        // 2019 is Caddy's own admin listener: routing a public host at
        // it would expose config mutation as an app.
        let err = proxy.add_route("foo.example", 2019).await.unwrap_err();
        assert!(
            matches!(&err, AppError::Validation(m) if m.contains("reserved")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn apply_candidate_rejects_reserved_port_before_touching_caddy() {
        // admin_url points at nothing: if the guard did not abort first,
        // the error would be Upstream from the inspect call, not
        // Validation. A rejected candidate must never partially apply.
        let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
        let routes = [
            DesiredRoute::new("ok.example", 8080),
            DesiredRoute::new("bad.example", 2375),
        ];
        let err = proxy.apply_candidate(7, &routes).await.unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn connect_to_missing_caddy_returns_upstream_error() {
        // Port 1 is reserved and not bound on any sane system.
        let err = CaddyProxy::connect("http://127.0.0.1:1").await.unwrap_err();
        match err {
            AppError::Upstream(msg) => {
                assert!(msg.contains("caddy admin API not reachable"));
            }
            other => panic!("expected Upstream, got {other:?}"),
        }
    }

    /// A document that matches what this adapter writes (each `add_route`
    /// body) must round-trip: host + dial upstream, sorted in engine
    /// order, with the Caddy engine marker on the snapshot.
    #[test]
    fn census_reads_routes_written_by_this_adapter() {
        let cfg = json!({
            "apps": { "http": { "servers": { "srv0": { "routes": {
                "route-app_sovereign_local": {
                    "match": [{ "host": ["app.sovereign.local"] }],
                    "handle": [{
                        "handler": "reverse_proxy",
                        "upstreams": [{ "dial": "127.0.0.1:8080" }]
                    }],
                    "terminal": true
                }
            } } } } }
        });
        let snap = ProxySnapshot {
            engine: ProxyEngine::Caddy,
            routes: route_census(&cfg),
        };
        assert_eq!(snap.engine, ProxyEngine::Caddy);
        assert_eq!(snap.routes.len(), 1);
        assert_eq!(snap.routes[0].host, "app.sovereign.local");
        assert_eq!(snap.routes[0].upstream.as_deref(), Some("127.0.0.1:8080"));
    }

    /// A healthy Caddy with no routes is a legitimate state — the
    /// reconciler's input, not an error.
    #[test]
    fn census_of_an_empty_or_unrecognized_document_is_empty() {
        assert!(route_census(&json!({})).is_empty());
        assert!(route_census(&json!({ "apps": { "http": { "servers": {} } } })).is_empty());
    }

    /// A route we cannot parse must not vanish from the census: it is
    /// reported under its route id so drift analysis can see it (and
    /// warn) instead of treating the config as routeless.
    #[test]
    fn unrecognized_routes_surface_under_their_route_id() {
        let cfg = json!({
            "apps": { "http": { "servers": { "srv0": { "routes": {
                "route-mystery": { "handle": [] }
            } } } } }
        });
        let routes = route_census(&cfg);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].host, "route-mystery");
        assert_eq!(routes[0].upstream, None);
    }

    #[test]
    fn route_census_reads_the_actual_caddy_array_shape() {
        let cfg = json!({
            "apps": { "http": { "servers": { "srv0": { "routes": [
                {
                    "@id": "route-app_example_com",
                    "match": [{ "host": ["app.example.com"] }],
                    "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": "127.0.0.1:8080" }] }],
                    "terminal": true
                }
            ] } } } }
        });
        let routes = route_census(&cfg);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].host, "app.example.com");
        assert_eq!(routes[0].upstream.as_deref(), Some("127.0.0.1:8080"));
    }

    #[test]
    fn route_census_reports_every_host_matcher_value() {
        let config = json!({
            "apps": { "http": { "servers": { "srv0": { "routes": [{
                "@id": "operator-multi-host",
                "match": [
                    { "path": ["/health"] },
                    { "host": ["one.example.com", "two.example.com"] }
                ],
                "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": "127.0.0.1:8099" }] }]
            }] } } } }
        });
        let census = route_census(&config);
        assert_eq!(census.len(), 2);
        assert_eq!(census[0].host, "one.example.com");
        assert_eq!(census[1].host, "two.example.com");
    }

    #[test]
    fn server_generation_marker_is_durable_and_strictly_parsed() {
        let digest = "a".repeat(64);
        let marker = CaddyProxy::server_generation_marker(41, &digest);
        assert_eq!(CaddyProxy::parse_server_generation_marker(&marker), Some((41, digest.as_str())));
        assert!(CaddyProxy::parse_server_generation_marker("sovereign-proxy-generation-0-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_none());
        assert!(CaddyProxy::parse_server_generation_marker("sovereign-proxy-generation-41-not-a-digest").is_none());
        assert!(CaddyProxy::parse_server_generation_marker("external-server-id").is_none());
    }

    #[test]
    fn remote_generation_marker_binds_the_exact_remote_route_array() {
        use sovereign_core::domain::{AppId, DeploymentId, ServerId};
        use sovereign_core::ports::{RemoteRouteCandidate, RemoteRouteConfigFormat, RemoteUpstream};

        let route_id = "route-app_example_com".to_string();
        let route = json!({
            "@id": route_id,
            "match": [{ "host": ["app.example.com"] }],
            "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": "10.20.30.40:9443" }] }],
            "terminal": true
        });
        let upstream = RemoteUpstream {
            app_id: AppId::generate(),
            deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(),
            address: "10.20.30.40".parse().unwrap(),
            port: 9443,
            tls_server_name: "agent-01.fleet.internal".into(),
            identity_generation: 4,
            trust_bundle_sha256: "a".repeat(64),
            client_certificate_sha256: "b".repeat(64),
        };
        let candidate = RemoteRouteCandidate {
            format: RemoteRouteConfigFormat::CaddyJsonV1,
            host: "app.example.com".into(),
            upstream,
            route_id,
            client_key_sha256: "c".repeat(64),
            config_sha256: "d".repeat(64),
            config: route.clone(),
        };
        let transaction = RemoteProxyTransaction {
            schema_version: 1,
            operation_id: uuid::Uuid::new_v4(),
            engine: ProxyEngine::Caddy,
            generation: 9,
            expected_previous_generation: 8,
            deployment_fence: 1,
            candidate,
        };
        let routes = vec![route];
        let digest = CaddyProxy::caddy_routes_digest(&routes).unwrap();
        let marker = CaddyProxy::remote_server_generation_marker(9, &digest);
        assert_eq!(CaddyProxy::parse_remote_server_generation_marker(&marker), Some((9, digest.as_str())));
        assert!(CaddyProxy::parse_server_generation_marker(&marker).is_none(),
            "remote and local generation ownership namespaces must not overlap");

        let mut active = json!({
            "apps": { "http": { "servers": { "srv0": {
                "@id": marker,
                "routes": routes
            }}}}
        });
        let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
        let observed = proxy.remote_route_observation(&active, &transaction).unwrap();
        let expected_candidate_sha256 = "d".repeat(64);
        assert_eq!(observed.active_generation, 9);
        assert!(observed.route_present);
        assert_eq!(observed.candidate_sha256.as_deref(), Some(expected_candidate_sha256.as_str()));

        active["apps"]["http"]["servers"]["srv0"]["routes"][0]["handle"][0]["upstreams"][0]["dial"] = json!("10.20.30.41:9443");
        assert!(proxy.remote_route_observation(&active, &transaction).is_err(),
            "a route mutation without a generation-marker update must fail closed");
    }

    #[test]
    fn generation_fence_rejects_stale_and_same_generation_different_intent() {
        let digest = "a".repeat(64);
        let marker = CaddyProxy::server_generation_marker(9, &digest);
        assert!(CaddyProxy::validate_generation_fence(Some(&marker), 8, &digest).is_err());
        assert!(CaddyProxy::validate_generation_fence(Some(&marker), 9, &"b".repeat(64)).is_err());
        assert!(CaddyProxy::validate_generation_fence(Some(&marker), 9, &digest).is_ok());
        assert!(CaddyProxy::validate_generation_fence(Some(&marker), 10, &"c".repeat(64)).is_ok());
        assert!(CaddyProxy::validate_generation_fence(Some("operator-owned-server-id"), 10, &digest).is_err());
        assert!(CaddyProxy::validate_generation_fence(None, 0, &digest).is_err());
    }

    #[test]
    fn managed_route_generation_preserves_foreign_routes_and_replaces_only_owned_routes() {
        let foreign = json!({
            "@id": "operator-static-site",
            "match": [{ "host": ["static.example.com"] }],
            "handle": [{ "handler": "static_response", "body": "external" }]
        });
        let previous = CaddyProxy::local_route_value("old.example.com", 8080, None).unwrap();
        let desired = vec![DesiredRoute::new("new.example.com", 8081)];
        let next = CaddyProxy::build_managed_route_array(&[foreign.clone(), previous], &desired).unwrap();
        assert_eq!(next.len(), 2);
        assert_eq!(next[0].pointer("/match/0/host/0").and_then(serde_json::Value::as_str), Some("new.example.com"));
        assert_eq!(next[1], foreign, "unmanaged route must be preserved byte-for-byte as JSON value");
    }

    #[test]
    fn managed_route_generation_rejects_foreign_host_collision() {
        let foreign = json!({
            "@id": "operator-route",
            "match": [{ "host": ["app.example.com"] }],
            "handle": [{ "handler": "static_response", "body": "operator" }]
        });
        let desired = vec![DesiredRoute::new("app.example.com", 8080)];
        assert!(CaddyProxy::build_managed_route_array(&[foreign], &desired).is_err());
    }

    #[test]
    fn host_collision_detection_covers_all_matchers_and_wildcards() {
        let foreign_multi_matcher = json!({
            "@id": "operator-multi",
            "match": [
                { "path": ["/health"] },
                { "host": ["api.example.com"] }
            ],
            "handle": [{ "handler": "static_response", "body": "operator" }]
        });
        let desired = vec![DesiredRoute::new("api.example.com", 8088)];
        assert!(CaddyProxy::build_managed_route_array(&[foreign_multi_matcher], &desired).is_err());

        let foreign_wildcard = json!({
            "@id": "operator-wildcard",
            "match": [{ "host": ["*.example.com"] }],
            "handle": [{ "handler": "static_response", "body": "operator" }]
        });
        let desired = vec![DesiredRoute::new("api.example.com", 8088)];
        assert!(CaddyProxy::build_managed_route_array(&[foreign_wildcard], &desired).is_err());

        let foreign_regex = json!({
            "@id": "operator-host-regex",
            "match": [{ "host_regexp": { "name": "app", "pattern": ".*\\.example\\.com" } }],
            "handle": [{ "handler": "static_response", "body": "operator" }]
        });
        assert!(CaddyProxy::build_managed_route_array(&[foreign_regex], &desired).is_err());

        let malformed_host_array = json!({
            "@id": "operator-malformed-host",
            "match": [{ "host": [42] }],
            "handle": [{ "handler": "static_response", "body": "operator" }]
        });
        assert!(CaddyProxy::build_managed_route_array(&[malformed_host_array], &desired).is_err());
    }

    #[test]
    fn managed_route_classifier_does_not_claim_extended_foreign_routes() {
        let extended = json!({
            "@id": "route-app_example_com",
            "match": [{ "host": ["app.example.com"], "path": ["/internal"] }],
            "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": "127.0.0.1:8080" }] }],
            "terminal": true
        });
        assert!(!CaddyProxy::is_managed_local_route(&extended));
    }

    #[test]
    fn legacy_route_mutations_stop_after_reconciler_or_foreign_owner_claims_server() {
        let legacy = json!({"listen": [":443"], "routes": []});
        assert!(CaddyProxy::ensure_legacy_route_mutation_mode(&legacy).is_ok());

        let managed = json!({
            "@id": CaddyProxy::server_generation_marker(7, &"a".repeat(64)),
            "routes": []
        });
        assert!(matches!(
            CaddyProxy::ensure_legacy_route_mutation_mode(&managed),
            Err(AppError::Unsupported(message)) if message.contains("durable route reconciler")
        ));

        let foreign = json!({"@id": "operator-owned-srv0", "routes": []});
        assert!(matches!(
            CaddyProxy::ensure_legacy_route_mutation_mode(&foreign),
            Err(AppError::Unsupported(message)) if message.contains("external Caddy configuration owner")
        ));

        let malformed = json!({"@id": 42, "routes": []});
        assert!(matches!(
            CaddyProxy::ensure_legacy_route_mutation_mode(&malformed),
            Err(AppError::Unsupported(_))
        ));
    }

    #[test]
    fn route_digest_is_independent_of_input_order() {
        let a = DesiredRoute::new("a.example.com", 8080);
        let b = DesiredRoute::new("b.example.com", 8081);
        assert_eq!(CaddyProxy::desired_routes_digest(&[a.clone(), b.clone()]).unwrap(),
                   CaddyProxy::desired_routes_digest(&[b, a]).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn caddy_version_parser_enforces_security_fixed_floor() {
        assert_eq!(parse_caddy_version("v2.11.1 h1:example").unwrap(), ("2.11.1".into(), (2, 11, 1)));
        assert_eq!(parse_caddy_version("v2.12.0 h1:example").unwrap().1, (2, 12, 0));
        assert!(parse_caddy_version("v2.10.9 h1:example").unwrap().1 < (2, 11, 1));
        assert!(parse_caddy_version("v2.11.1-beta.1 h1:example").is_err());
        assert!(parse_caddy_version("not-caddy").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_tcp_parser_requires_exact_loopback_listener_and_unique_socket() {
        let header = "sl local_address rem_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode\n";
        let valid = format!("{header} 0: 0100007F:07E3 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 12345 1\n");
        assert_eq!(parse_proc_tcp_listener_inode(&valid, 2019).unwrap(), 12345);
        let wildcard = format!("{header} 0: 00000000:07E3 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 12345 1\n");
        assert!(parse_proc_tcp_listener_inode(&wildcard, 2019).is_err());
        let not_listening = format!("{header} 0: 0100007F:07E3 00000000:0000 01 00000000:00000000 00:00000000 00000000 1000 0 12345 1\n");
        assert!(parse_proc_tcp_listener_inode(&not_listening, 2019).is_err());
        let ambiguous = format!("{header} 0: 0100007F:07E3 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 12345 1\n 1: 0100007F:07E3 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 23456 1\n");
        assert!(parse_proc_tcp_listener_inode(&ambiguous, 2019).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_preflight_rejects_non_loopback_admin_authority() {
        assert_eq!(parse_loopback_admin_port("http://127.0.0.1:2019").unwrap(), 2019);
        assert!(parse_loopback_admin_port("http://0.0.0.0:2019").is_err());
        assert!(parse_loopback_admin_port("http://10.0.0.5:2019").is_err());
        assert!(parse_loopback_admin_port("https://127.0.0.1:2019").is_err());
        assert!(parse_loopback_admin_port("http://127.0.0.1:2019/config/").is_err());
    }

    #[cfg(unix)]
    fn write_identity_fixture(root: &std::path::Path, upstream: &RemoteUpstream) {
        use std::os::unix::fs::PermissionsExt;
        let server_dir = root.join(upstream.server_id.to_string());
        let gen = server_dir.join(upstream.identity_generation.to_string());
        std::fs::create_dir_all(&gen).unwrap();
        for dir in [root, server_dir.as_path(), gen.as_path()] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let ca = b"-----BEGIN CERTIFICATE-----\nCAFIXTURE\n-----END CERTIFICATE-----\n";
        let cert = b"-----BEGIN CERTIFICATE-----\nCERTFIXTURE\n-----END CERTIFICATE-----\n";
        let key = b"-----BEGIN PRIVATE KEY-----\nKEYFIXTURE\n-----END PRIVATE KEY-----\n";
        for (name, bytes) in [("ca.pem", ca.as_slice()), ("client.crt", cert.as_slice()), ("client.key", key.as_slice())] {
            let path = gen.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_candidate_builds_mtls_transport_without_mutating_caddy() {
        use std::os::unix::fs::PermissionsExt;
        use sovereign_core::domain::{AppId, DeploymentId, ServerId};
        use sovereign_core::ports::RemoteUpstream;
        let root = std::env::temp_dir().join(format!("sovereign-caddy-identity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ca = b"-----BEGIN CERTIFICATE-----\nCAFIXTURE\n-----END CERTIFICATE-----\n";
        let cert = b"-----BEGIN CERTIFICATE-----\nCERTFIXTURE\n-----END CERTIFICATE-----\n";
        let upstream = RemoteUpstream {
            app_id: AppId::generate(), deployment_id: DeploymentId::generate(), server_id: ServerId::generate(),
            address: "10.20.30.40".parse().unwrap(), port: 9443, tls_server_name: "agent-01.fleet.internal".into(),
            identity_generation: 7, trust_bundle_sha256: hex::encode(sha2::Sha256::digest(ca)),
            client_certificate_sha256: hex::encode(sha2::Sha256::digest(cert)),
        };
        write_identity_fixture(&root, &upstream);
        let proxy = CaddyProxy::new_unconnected_with_identity_root("http://127.0.0.1:1", &root);
        let candidate = proxy.build_remote_candidate_internal(&RemoteRouteRequest {
            host: "app.example.com".into(), upstream: upstream.clone(), timeout_secs: 30,
        }).await.unwrap();
        assert_eq!(candidate.format, sovereign_core::ports::RemoteRouteConfigFormat::CaddyJsonV1);
        assert_eq!(candidate.host, "app.example.com");
        assert_eq!(candidate.upstream, upstream);
        assert_eq!(candidate.config.pointer("/handle/0/upstreams/0/dial").and_then(|v| v.as_str()), Some("10.20.30.40:9443"));
        assert_eq!(candidate.config.pointer("/handle/0/transport/tls/server_name").and_then(|v| v.as_str()), Some("agent-01.fleet.internal"));
        assert!(candidate.config.pointer("/handle/0/transport/tls/insecure_skip_verify").is_none());
        assert_eq!(candidate.config.pointer("/handle/0/transport/network_proxy/from").and_then(|v| v.as_str()), Some("none"));
        assert_eq!(candidate.config.pointer("/handle/0/transport/tls/ca/provider").and_then(|v| v.as_str()), Some("file"));
        assert_eq!(candidate.config.pointer("/handle/0/transport/tls/ca/pem_files/0").and_then(|v| v.as_str()), Some(root.join(upstream.server_id.to_string()).join("7").join("ca.pem").to_str().unwrap()));
        assert_eq!(candidate.config_sha256.len(), 64);

        let transaction = RemoteProxyTransaction {
            schema_version: 1,
            operation_id: uuid::Uuid::new_v4(),
            engine: ProxyEngine::Caddy,
            generation: 1,
            expected_previous_generation: 0,
            deployment_fence: 1,
            candidate: candidate.clone(),
        };
        let active = json!({
            "apps": { "http": { "servers": {
                "srv0": { "listen": [":443"], "routes": [] }
            }}}
        });
        let proposed = CaddyProxy::config_with_remote_candidate(&active, &transaction).unwrap();
        assert_eq!(active.pointer("/apps/http/servers/srv0/routes").unwrap().as_array().unwrap().len(), 0,
            "preflight assembly must not mutate the active config input");
        assert_eq!(proposed.pointer("/apps/http/servers/srv0/routes/0/@id").and_then(serde_json::Value::as_str),
            Some(transaction.candidate.route_id.as_str()));
        let conflicting = json!({
            "apps": { "http": { "servers": {
                "srv0": { "listen": [":443"], "routes": [{
                    "@id": "operator-route",
                    "match": [{ "host": ["*.example.com"] }],
                    "handle": [{ "handler": "static_response", "body": "operator" }]
                }] }
            }}}
        });
        assert!(CaddyProxy::config_with_remote_candidate(&conflicting, &transaction).is_err(),
            "foreign wildcard ownership must block remote candidate preflight");

        let mut different_deployment = candidate.upstream.clone();
        different_deployment.deployment_id = sovereign_core::domain::DeploymentId::generate();
        let second = proxy.build_remote_candidate_internal(&RemoteRouteRequest {
            host: "app.example.com".into(), upstream: different_deployment, timeout_secs: 30,
        }).await.unwrap();
        assert_ne!(candidate.config_sha256, second.config_sha256, "candidate digest must bind deployment identity");

        // Rotating/replacing the private key without bumping the host identity
        // generation must still change the digest, while the key bytes never
        // appear in the candidate representation.
        let key_path = root.join(upstream.server_id.to_string()).join("7").join("client.key");
        std::fs::write(&key_path, b"-----BEGIN PRIVATE KEY-----\nROTATED-KEY\n-----END PRIVATE KEY-----\n").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let third = proxy.build_remote_candidate_internal(&RemoteRouteRequest {
            host: "app.example.com".into(), upstream: upstream.clone(), timeout_secs: 30,
        }).await.unwrap();
        assert_ne!(candidate.config_sha256, third.config_sha256, "candidate digest must bind private-key bytes");
        assert!(!serde_json::to_string(&third.config).unwrap().contains("ROTATED-KEY"));

        for invalid_host in ["127.0.0.1", "10.20.30.40", "*.example.com", "app.example.com."] {
            let result = proxy.build_remote_candidate_internal(&RemoteRouteRequest {
                host: invalid_host.into(), upstream: upstream.clone(), timeout_secs: 30,
            }).await;
            assert!(result.is_err(), "accepted invalid remote route host {invalid_host}");
        }
        std::fs::remove_dir_all(&root).unwrap();

        // The candidate builder does not activate the route; it only builds a
        // deterministic config object and never contacts the admin API.
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_candidate_rejects_identity_symlinks_and_fingerprint_mismatch() {
        use sovereign_core::domain::{AppId, DeploymentId, ServerId};
        use sovereign_core::ports::RemoteUpstream;
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("sovereign-caddy-identity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let upstream = RemoteUpstream {
            app_id: AppId::generate(), deployment_id: DeploymentId::generate(), server_id: ServerId::generate(),
            address: "10.1.2.3".parse().unwrap(), port: 8080, tls_server_name: "agent.fleet.internal".into(),
            identity_generation: 1, trust_bundle_sha256: "a".repeat(64), client_certificate_sha256: "b".repeat(64),
        };
        let server_dir = root.join(upstream.server_id.to_string());
        std::fs::create_dir(&server_dir).unwrap();
        std::fs::set_permissions(&server_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let generation_dir = server_dir.join("1");
        std::fs::create_dir(&generation_dir).unwrap();
        std::fs::set_permissions(&generation_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let outside = root.join("outside.pem");
        std::fs::write(&outside, b"-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----").unwrap();
        std::os::unix::fs::symlink(&outside, generation_dir.join("ca.pem")).unwrap();
        let proxy = CaddyProxy::new_unconnected_with_identity_root("http://127.0.0.1:1", &root);
        let request = RemoteRouteRequest { host: "app.example.com".into(), upstream, timeout_secs: 30 };
        assert!(proxy.build_remote_candidate_internal(&request).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

}
