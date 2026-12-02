// The proxy port. Implemented by `sovereign-proxy-caddy` (Caddy's
// admin API on `:2019`); future adapters (Nginx, Envoy, Traefik) plug
// in here without use-case changes.
//
// Per `docs/phase-00-mvp.md` §F6, the proxy owns: hostname -> upstream
// routing, TLS termination (V0: Caddy's `tls internal`; V1: ACME), and
// hot reload. The proxy MUST be a pure port — it does not know about
// storage, audit, or the container runtime. A use case composes the
// proxy with storage and runtime.
//
// All methods return `AppError::Upstream` on transport/HTTP errors and
// `AppError::Validation` on bad inputs. The HTTP layer maps
// `AppError::Upstream` to 502 and `Validation` to 400.

use async_trait::async_trait;
use std::net::{IpAddr, SocketAddr};

use crate::{
    domain::{AppId, DeploymentId, ServerId},
    error::AppError,
};

/// TCP ports that answer for platform services on the loopback and
/// must never be a route upstream (blueprint §5.1: a tenant must not
/// reach the control-plane API, the Docker socket, or the proxy's own
/// admin listener through a public hostname). A denylist rather than
/// an allowlist because deployment host ports are ephemeral and
/// dynamically assigned — the set of legitimate upstreams is open,
/// the set of privileged platform endpoints is not.
pub const PLATFORM_RESERVED_PORTS: &[u16] = &[
    2019, // Caddy admin API
    20190, // Nginx loopback-only local active-generation probe
    20191, // Nginx loopback-only remote-route generation probe
    2375, // Docker daemon, plain TCP
    2376, // Docker daemon, TLS
    7878, // Sovereign control-plane API (CLI `--url` default)
    7879, // Sovereign UI server
    8443, // Sovereign daemon default listen (`DEFAULT_LISTEN`)
];

/// Validate and normalize a hostname for config rendering.
///
/// Allowed: lowercase letters, digits, dots, dashes; an optional
/// leading `*.` wildcard (DNS-01 certificates can cover it; HTTP-01
/// cannot). Everything else â€” schemes, paths, selector characters,
/// whitespace inside the name, duplicate dots, empty labels â€” is
/// rejected with the offending value named. Never escaping, always
/// rejecting: an attacker-controlled hostname must never reach the
/// config, not "reach it escaped".
pub fn normalize_host(raw: &str) -> Result<String, AppError> {
    let mut host = raw.trim().to_string();
    while host.ends_with('.') {
        host.pop();
    }
    if host.is_empty() {
        return Err(AppError::validation("host is empty"));
    }
    let host = host.to_ascii_lowercase();

    let (wildcard, rest) = if let Some(rest) = host.strip_prefix("*.") {
        (true, rest)
    } else {
        (false, host.as_str())
    };

    let ok_label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };

    let labels: Vec<&str> = rest.split('.').collect();
    if labels.iter().any(|l| !ok_label(l)) {
        return Err(AppError::validation(format!(
            "host `{raw}` contains characters outside [a-z0-9.-], an empty \
             label, or a malformed label â€” rejected, not escaped"
        )));
    }
    if wildcard && labels.len() != 2 {
        return Err(AppError::validation(format!(
            "host `{raw}` is not an apex wildcard; only `*.example.com` \
             (two labels, wildcard leftmost) is accepted"
        )));
    }

    Ok(if wildcard { format!("*.{rest}") } else { host })
}

/// Guard an upstream port before it reaches a proxy engine: zero is
/// never a dial target, and platform-reserved ports are rejected with
/// the same `Validation` error the adapters already map to 400. Pure;
/// shared by every adapter so the policy cannot drift per engine.
pub fn ensure_upstream_port_allowed(port: u16) -> Result<(), AppError> {
    if port == 0 {
        return Err(AppError::validation("upstream_port is zero"));
    }
    if PLATFORM_RESERVED_PORTS.contains(&port) {
        return Err(AppError::validation(format!(
            "upstream_port {port} is reserved by a platform service and \
             cannot be used as a route upstream"
        )));
    }
    Ok(())
}

/// Guard an upstream port against both platform denylist AND an optional PortPolicy allowlist.
pub fn ensure_upstream_port_allowed_with_policy(
    port: u16,
    policy: Option<&crate::domain::PortPolicy>,
) -> Result<(), AppError> {
    ensure_upstream_port_allowed(port)?;
    if let Some(crate::domain::PortPolicy::Allowlist(allowed)) = policy {
        if !allowed.contains(&port) {
            return Err(AppError::validation(format!(
                "upstream port {port} is not allowed by app port allowlist: {allowed:?}"
            )));
        }
    }
    Ok(())
}

/// The hostname scheme Sovereign issues for V0. We do not own a public
/// wildcard DNS zone in V0, so deployments get a `.sovereign.local`
/// hostname that the operator resolves via `/etc/hosts` (or
/// `curl --resolve`). V1 will switch this to a real wildcard once
/// ACME DNS-01 is wired.
pub const V0_DEFAULT_HOST_SUFFIX: &str = "sovereign.local";

/// The proxy port. The proxy is the only component that knows the
/// outside-public hostname; the use cases only know the app identity.
#[async_trait]
pub trait ProxyPort: Send + Sync {
    /// Legacy/bootstrap-only route mutation from `host` to a single
    /// loopback TCP port. Once a proxy adapter has accepted an authoritative
    /// route generation, direct single-route mutations must fail closed;
    /// production changes are persisted as desired state and applied through
    /// `apply_candidate`. This method remains for pre-reconciler bootstrap
    /// and migration compatibility only.
    ///
    /// `host` MUST be a fully-qualified DNS name (no scheme, no path).
    /// The proxy adapter is responsible for any per-hostname policy
    /// (e.g. lowercase, IDNA encode).
    async fn add_route(&self, host: &str, upstream_port: u16) -> Result<(), AppError>;

    /// Remove a route during legacy/bootstrap mode only. Once the durable
    /// route reconciler owns the server, use a new desired generation rather
    /// than bypassing its checkpoint/fencing contract. Removing an absent
    /// route is idempotent in legacy mode.
    async fn remove_route(&self, host: &str) -> Result<(), AppError>;

    /// Force the proxy to reload its config from disk. V0 implementations
    /// may no-op (Caddy's admin-API mutations are already hot-applied);
    /// V1 uses this for fail-over to a fresh Caddy.
    async fn reload(&self) -> Result<(), AppError>;

    /// Observe what the engine is *actually* serving right now — the
    /// snapshot the reconciler compares against desired state, and the
    /// verification `route apply` probes after a reload (a successful
    /// reload alone does not prove the domain serves the right app).
    ///
    /// This is an observation of the proxy's own configuration
    /// surface, not of DNS or TLS reachability; callers that need the
    /// full "did the route really go live" verdict combine it with a
    /// live probe. Adapters must not fail the snapshot for an empty
    /// route table — a healthy proxy with no routes is a legitimate
    /// state and a meaningful reconciler finding.
    async fn inspect(&self) -> Result<crate::domain::ProxySnapshot, AppError>;

    /// Apply a *candidate configuration* as one operation: converge
    /// the engine's managed route set to exactly `routes`, tagged with the
    /// caller's monotonic `generation`, and return only after engine readback
    /// verifies the active result. After the first accepted generation this
    /// is the only supported route mutation path.
    ///
    /// This is the blueprint's "fast path" (§5.3): build a deterministic
    /// candidate from the typed route model (never tenant-supplied
    /// directives), validate it against the engine, and only then
    /// replace the live configuration. On any failure the previously
    /// working configuration REMAINS ACTIVE — the error carries the
    /// engine's own diagnostic so the operator sees why.
    ///
    /// The two engines converge differently (Caddy: admin-API diff;
    /// nginx: whole-file rendering, test, atomic publish, graceful
    /// reload) but the caller-visible contract is identical, which is
    /// what makes shared contract tests possible.
    async fn apply_candidate(
        &self,
        generation: u64,
        routes: &[DesiredRoute],
    ) -> Result<(), AppError>;

    /// Build (but do not activate) a remote-upstream route candidate. The
    /// default is fail-closed so adapters which only support loopback routes
    /// cannot silently downgrade remote traffic to plaintext or arbitrary IPs.
    /// A candidate is not a commit receipt and MUST NOT advance a deployment
    /// saga into `promoted` or `committed`.
    async fn build_remote_candidate(
        &self,
        _request: &RemoteRouteRequest,
    ) -> Result<RemoteRouteCandidate, AppError> {
        Err(AppError::unsupported(
            "this proxy adapter does not support authenticated remote upstream candidates",
        ))
    }
}

/// Build the default V0 hostname for an app id. Pure function; no I/O.
/// The form is `<short-id>.sovereign.local` where the short id is the
/// first 8 hex chars of the app's UUID — readable in terminal output
/// (`https://abc12345.sovereign.local`) while remaining unguessable
/// for the duration of a deploy.
///
/// `app_id` is a UUID string in canonical 8-4-4-4-12 form. We do not
/// validate the format here — bad input is a `Validation` at the use-
/// case boundary.
pub fn default_v0_host(app_id: &str) -> String {
    let short = app_id.split('-').next().unwrap_or(app_id);
    let short = &short[..short.len().min(8)];
    format!("{short}.{V0_DEFAULT_HOST_SUFFIX}")
}

/// Authenticated, deployment-bound remote TCP upstream. This value is a
/// control-plane product of authoritative host/deployment lookup; it must not
/// be accepted directly from tenant or agent-controlled request JSON.
///
/// The address is an IP literal, never a hostname, to prevent DNS rebinding.
/// Only RFC1918 IPv4 or IPv6 ULA addresses are accepted. The TLS server name
/// is checked independently against the server certificate identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteUpstream {
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub server_id: ServerId,
    pub address: IpAddr,
    pub port: u16,
    pub tls_server_name: String,
    /// Monotonic host identity material generation. Old generations are
    /// invalidated when a host certificate or trust bundle rotates.
    pub identity_generation: u64,
    /// SHA-256 of the exact PEM trust bundle bytes installed for Caddy.
    pub trust_bundle_sha256: String,
    /// SHA-256 of the exact PEM client certificate bytes installed for Caddy.
    pub client_certificate_sha256: String,
}

impl RemoteUpstream {
    pub fn validate(&self) -> Result<(), AppError> {
        if self.app_id.is_nil() || self.deployment_id.is_nil() || self.server_id.is_nil() {
            return Err(AppError::validation("remote upstream identities must be non-nil"));
        }
        if !is_private_unicast_upstream(self.address) {
            return Err(AppError::validation(
                "remote upstream address must be a private unicast IP literal (RFC1918 or IPv6 ULA)",
            ));
        }
        ensure_upstream_port_allowed(self.port)?;
        if self.port < 1024 {
            return Err(AppError::validation("remote workload upstream port must be an unprivileged port (1024–65535)"));
        }
        if self.identity_generation == 0 {
            return Err(AppError::validation("remote upstream identity generation must be positive"));
        }
        let normalized = normalize_host(&self.tls_server_name)?;
        if self.tls_server_name.parse::<IpAddr>().is_ok()
            || normalized.starts_with("*.")
            || normalized != self.tls_server_name
            || !normalized.contains('.')
        {
            return Err(AppError::validation(
                "remote upstream TLS server name must be a canonical, non-wildcard DNS name",
            ));
        }
        validate_sha256_fingerprint(&self.trust_bundle_sha256, "trust bundle")?;
        validate_sha256_fingerprint(&self.client_certificate_sha256, "client certificate")?;
        Ok(())
    }

    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.address, self.port)
    }
}

/// Typed request to render a remote route candidate. Building the candidate
/// is a read-only operation; live routing requires a separate atomic proxy
/// prepare/commit/readback protocol which is not enabled in this increment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRouteRequest {
    pub host: String,
    pub upstream: RemoteUpstream,
    pub timeout_secs: u32,
}

/// Identifies the engine-specific serialization carried by a remote route
/// candidate. The format is explicit so a future activation coordinator cannot
/// mistake an Nginx snippet for Caddy JSON (or vice versa).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteRouteConfigFormat {
    CaddyJsonV1,
    NginxHttpSnippetV1,
}

/// A deterministic, secret-free proxy configuration candidate. Its digest
/// binds the exact engine format, host, deployment, upstream and TLS identity
/// material, but it is NOT proof that the proxy accepted or is serving this
/// route. `config` is Caddy route JSON for `CaddyJsonV1`; for
/// `NginxHttpSnippetV1` it is an object containing the exact rendered `text`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteRouteCandidate {
    pub format: RemoteRouteConfigFormat,
    pub host: String,
    pub upstream: RemoteUpstream,
    pub route_id: String,
    /// SHA-256 of the installed client private-key bytes. The key itself is
    /// never included in the candidate or transaction envelope.
    pub client_key_sha256: String,
    pub config_sha256: String,
    pub config: serde_json::Value,
}

fn validate_sha256_fingerprint(value: &str, label: &str) -> Result<(), AppError> {
    if value.len() != 64
        || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(AppError::validation(format!(
            "remote upstream {label} fingerprint must be 64 lowercase hexadecimal characters"
        )));
    }
    Ok(())
}

fn is_private_unicast_upstream(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
        }
        IpAddr::V6(ip) => {
            ip.is_unique_local()
                && !ip.is_loopback()
                && !ip.is_unicast_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
        }
    }
}

/// One desired public route: `host` answers for the engine, requests
/// reverse-proxy to the loopback `upstream_port`. This is the whole
/// typed input surface for generated proxy configuration — there are
/// no arbitrary directives for tenants, by construction (hosting
/// blueprint §3.2).
/// Route-level rate limit policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct RateLimit {
    /// Allowed requests per second.
    pub rps: u32,
    /// Maximum burst size above the rate limit.
    pub burst: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DesiredRoute {
    /// Hostname (or `*.wildcard`) the engine routes on. Normalized by
    /// the adapter; callers may rely on lowercase FQDN output.
    pub host: String,
    /// Loopback TCP port the application listens on. The engine is
    /// expected to proxy to `127.0.0.1:<port>`, never to arbitrary
    /// hosts -- platform boundary, not a tenant option.
    pub upstream_port: u16,
    /// Optional upstream timeout in seconds (Phase 09.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u32>,
    /// Optional rate limit policy (Phase 09.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<RateLimit>,
}

impl DesiredRoute {
    pub fn new(host: impl Into<String>, upstream_port: u16) -> Self {
        Self {
            host: host.into(),
            upstream_port,
            timeout_secs: None,
            limit: None,
        }
    }

    pub fn with_policy(mut self, timeout_secs: Option<u32>, limit: Option<RateLimit>) -> Self {
        self.timeout_secs = timeout_secs;
        self.limit = limit;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_v0_host_truncates_uuid_to_8_chars() {
        let id = "abc12345-1234-1234-1234-123456789012";
        assert_eq!(default_v0_host(id), "abc12345.sovereign.local");
    }

    #[test]
    fn default_v0_host_keeps_short_input_intact() {
        let id = "abc";
        assert_eq!(default_v0_host(id), "abc.sovereign.local");
    }

    #[test]
    fn default_v0_host_handles_no_dash() {
        let id = "0123456789abcdef";
        assert_eq!(default_v0_host(id), "01234567.sovereign.local");
    }

    #[test]
    fn zero_upstream_port_is_rejected() {
        let err = ensure_upstream_port_allowed(0).unwrap_err();
        assert!(
            matches!(err, AppError::Validation(_)),
            "zero must be a Validation, got {err:?}"
        );
    }

    #[test]
    fn every_platform_reserved_port_is_rejected() {
        for &port in PLATFORM_RESERVED_PORTS {
            let err = ensure_upstream_port_allowed(port).unwrap_err();
            assert!(
                matches!(err, AppError::Validation(_)),
                "reserved port {port} must be a Validation, got {err:?}"
            );
        }
    }

    #[test]
    fn ordinary_app_ports_are_allowed() {
        // The ephemeral range Docker hands out, plus the conventional
        // app port from the V0 examples, must pass — a guard that
        // blocks real deployments is worse than no guard.
        for port in [1u16, 80, 443, 8080, 49152, 65535] {
            assert!(
                !PLATFORM_RESERVED_PORTS.contains(&port),
                "{port} must not be platform-reserved"
            );
            ensure_upstream_port_allowed(port).unwrap();
        }
    }
}

#[cfg(test)]
mod remote_upstream_tests {
    use super::*;
    fn valid_remote() -> RemoteUpstream {
        RemoteUpstream {
            app_id: AppId::generate(),
            deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(),
            address: "10.20.30.40".parse().unwrap(),
            port: 9443,
            tls_server_name: "agent-01.fleet.internal".into(),
            identity_generation: 7,
            trust_bundle_sha256: "a".repeat(64),
            client_certificate_sha256: "b".repeat(64),
        }
    }

    #[test]
    fn remote_route_config_format_serialization_is_explicit_and_stable() {
        assert_eq!(
            serde_json::to_string(&RemoteRouteConfigFormat::CaddyJsonV1).unwrap(),
            "\"caddy_json_v1\""
        );
        assert_eq!(
            serde_json::to_string(&RemoteRouteConfigFormat::NginxHttpSnippetV1).unwrap(),
            "\"nginx_http_snippet_v1\""
        );
    }

    #[test]
    fn remote_upstream_accepts_private_v4_and_ula_v6() {
        let mut remote = valid_remote();
        assert!(remote.validate().is_ok());
        remote.address = "fd12:3456:789a::10".parse().unwrap();
        assert!(remote.validate().is_ok());
    }

    #[test]
    fn remote_upstream_rejects_public_and_special_addresses() {
        for address in ["8.8.8.8", "127.0.0.1", "169.254.169.254", "0.0.0.0", "224.0.0.1"] {
            let mut remote = valid_remote();
            remote.address = address.parse().unwrap();
            assert!(remote.validate().is_err(), "accepted {address}");
        }
    }

    #[test]
    fn remote_upstream_rejects_invalid_ports_and_identity_metadata() {
        let mut remote = valid_remote();
        remote.port = 2019;
        assert!(remote.validate().is_err());
        remote = valid_remote();
        remote.port = 443;
        assert!(remote.validate().is_err());
        remote = valid_remote();
        remote.identity_generation = 0;
        assert!(remote.validate().is_err());
        remote = valid_remote();
        remote.trust_bundle_sha256 = "A".repeat(64);
        assert!(remote.validate().is_err());
    }

    #[test]
    fn tls_name_rejects_wildcards_and_noncanonical_names() {
        let mut remote = valid_remote();
        remote.tls_server_name = "*.fleet.internal".into();
        assert!(remote.validate().is_err());
        remote.tls_server_name = "AGENT-01.FLEET.INTERNAL".into();
        assert!(remote.validate().is_err());
    }
}
