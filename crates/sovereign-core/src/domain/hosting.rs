// Hosting-mode types: the per-server proxy engine and TLS ownership
// mode that make proxy/TLS changes an explicit, durable decision
// instead of an implicit one made during an upgrade (V0.6 hosting
// blueprint §2).
//
// The two hard invariants encoded here:
//
//   1. A server runs exactly ONE public ingress engine. Two
//      independent proxies cannot both bind ports 80/443 on the same
//      IP, so the engine is a single exclusive column on `server`,
//      and switching it is an audited migration operation.
//   2. TLS ownership never fragments silently. `caddy_native` means
//      Caddy keeps managing certificates (today's behavior, the
//      default); `sovereign_acme` means Sovereign owns issuance and
//      delivery. A Caddy-native TLS mode may only be selected on a
//      Caddy server — an nginx listener has no native manager to
//      delegate to.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::AppError;

/// Which proxy engine terminates public HTTP(S) traffic for a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, Default)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum ProxyEngine {
    /// The existing Caddy adapter (admin API on :2019). The V0 default
    /// and what every installation that has upgraded so far runs.
    #[default]
    Caddy,
    /// The performance-oriented option (generated vhosts + graceful
    /// reload). Opt-in per server; see the migration workflow before
    /// switching a live listener.
    Nginx,
}

impl fmt::Display for ProxyEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Caddy => "caddy",
            Self::Nginx => "nginx",
        };
        f.write_str(s)
    }
}

impl FromStr for ProxyEngine {
    type Err = AppError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "caddy" => Ok(Self::Caddy),
            "nginx" => Ok(Self::Nginx),
            _ => Err(AppError::validation(format!(
                "unknown proxy engine `{s}` (supported: caddy, nginx)"
            ))),
        }
    }
}

/// Who owns the certificate lifecycle for a server's public hostnames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, Default)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum TlsMode {
    /// Caddy manages HTTPS end to end (its built-in ACME / internal
    /// CA). The status quo for every existing deployment — using it
    /// outside a Caddy listener is a configuration error, because
    /// there is no second engine to delegate certificate management
    /// to.
    #[default]
    CaddyNative,
    /// Sovereign is the certificate lifecycle authority: issuance,
    /// inventory, renewal, and delivery to the active proxy. Required
    /// for nginx; also selectable on Caddy after an explicit
    /// migration of its routes to externally supplied material.
    SovereignAcme,
}

impl fmt::Display for TlsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::CaddyNative => "caddy_native",
            Self::SovereignAcme => "sovereign_acme",
        };
        f.write_str(s)
    }
}

impl FromStr for TlsMode {
    type Err = AppError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "caddy_native" | "caddynative" => Ok(Self::CaddyNative),
            "sovereign_acme" | "sovereign" => Ok(Self::SovereignAcme),
            _ => Err(AppError::validation(format!(
                "unknown TLS mode `{s}` (supported: caddy_native, sovereign_acme)"
            ))),
        }
    }
}

impl TlsMode {
    /// The TLS mode a server gets when the operator picks `engine`
    /// and expresses no further preference: today's behavior for
    /// Caddy, Sovereign-managed issuance for nginx.
    pub fn default_for(engine: ProxyEngine) -> Self {
        match engine {
            ProxyEngine::Caddy => Self::CaddyNative,
            ProxyEngine::Nginx => Self::SovereignAcme,
        }
    }

    /// The pairing invariant: `caddy_native` is only ever valid on a
    /// Caddy listener. The two TLS managers must never compete for
    /// the same assignment (V0.6 §2).
    pub fn is_compatible_with(self, engine: ProxyEngine) -> bool {
        match (engine, self) {
            (ProxyEngine::Caddy, _) => true,
            (ProxyEngine::Nginx, Self::CaddyNative) => false,
            (ProxyEngine::Nginx, Self::SovereignAcme) => true,
        }
    }
}

/// A route as the proxy engine actually reports it (an observation,
/// not a desired-state record). Pure data; adapters fill it from
/// their own config surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteObservation {
    /// The (normalized) hostname the engine matches on.
    pub host: String,
    /// Where the engine forwards this host — a `dial`/upstream string
    /// such as `127.0.0.1:8080`. `None` when the route has no
    /// upstream (e.g. a redirect-only route).
    pub upstream: Option<String>,
    /// Observed upstream timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u32>,
    /// Observed rate limit policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<crate::ports::RateLimit>,
}

/// A point-in-time census of one engine's live configuration. The
/// reconciler compares this against desired state; `hosting route
/// apply` verifies it after applying a generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxySnapshot {
    /// The engine that produced the snapshot (set by the adapter).
    pub engine: ProxyEngine,
    /// Every route currently live in the engine's config, in engine
    /// order. Empty when the proxy runs but serves no routes (or the
    /// engine is healthy but its route table could not be read —
    /// callers decide via the returned error.
    pub routes: Vec<RouteObservation>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_parse_roundtrip() {
        assert_eq!(ProxyEngine::from_str("caddy").unwrap(), ProxyEngine::Caddy);
        assert_eq!(ProxyEngine::from_str("Nginx ").unwrap(), ProxyEngine::Nginx);
        assert_eq!(ProxyEngine::Caddy.to_string(), "caddy");
    }

    #[test]
    fn unknown_engine_is_a_validation_error() {
        let err = ProxyEngine::from_str("traefik").unwrap_err();
        assert!(
            err.to_string().contains("unknown proxy engine"),
            "got {err:?}"
        );
    }

    #[test]
    fn tls_mode_accepts_both_spellings() {
        assert_eq!(
            TlsMode::from_str("sovereign").unwrap(),
            TlsMode::SovereignAcme
        );
        assert_eq!(
            TlsMode::from_str("caddy_native").unwrap(),
            TlsMode::CaddyNative
        );
        assert_eq!(TlsMode::CaddyNative.to_string(), "caddy_native");
    }

    #[test]
    fn defaults_preserve_the_status_quo() {
        // The upgrade-invariant: a fresh Caddy install and an upgraded
        // server land on the same explicit pair — Caddy + caddy_native.
        assert_eq!(ProxyEngine::default(), ProxyEngine::Caddy);
        assert_eq!(
            TlsMode::default_for(ProxyEngine::Caddy),
            TlsMode::CaddyNative
        );
        // ...and a NEW nginx server is explicit about who owns TLS.
        assert_eq!(
            TlsMode::default_for(ProxyEngine::Nginx),
            TlsMode::SovereignAcme
        );
    }

    #[test]
    fn caddy_native_never_applies_to_nginx() {
        assert!(TlsMode::CaddyNative.is_compatible_with(ProxyEngine::Caddy));
        assert!(!TlsMode::CaddyNative.is_compatible_with(ProxyEngine::Nginx));
        assert!(TlsMode::SovereignAcme.is_compatible_with(ProxyEngine::Nginx));
        assert!(TlsMode::SovereignAcme.is_compatible_with(ProxyEngine::Caddy));
    }

    #[test]
    fn engine_types_serialize_as_snake_case() {
        // The sqlite TEXT representation and any JSON envelope must
        // agree on the same wire spelling.
        let json = serde_json::to_string(&TlsMode::SovereignAcme).unwrap();
        assert_eq!(json, "\"sovereign_acme\"");
    }
}
