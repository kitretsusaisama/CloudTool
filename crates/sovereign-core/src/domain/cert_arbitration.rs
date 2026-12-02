//! Certificate challenge mode arbitration for the app fleet (Phase 09.4).
//!
//! Pure functions: testable without a CA or network connectivity.

use serde::{Deserialize, Serialize};

/// The arbitrated challenge mode for certificate issuance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArbitrationMode {
    /// DNS-01 challenge: used when the operator configured a DNS provider for the zone.
    Dns01,
    /// HTTP-01 challenge: used when port 80 is reachable from the internet for the host.
    Http01,
    /// Internal CA (Caddy's internal CA): used when neither DNS nor port 80 is available.
    /// The certificate is explicitly marked `Internal`, not `Valid`.
    Internal,
}

impl std::fmt::Display for ArbitrationMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dns01 => write!(f, "dns-01"),
            Self::Http01 => write!(f, "http-01"),
            Self::Internal => write!(f, "internal"),
        }
    }
}

/// Arbitrate certificate issuance mode based on environment capability.
///
/// | Situation | Mode |
/// |---|---|
/// | the operator configured a DNS provider for the zone | `dns-01` |
/// | port 80 is reachable from the internet for this host | `http-01` |
/// | neither | `internal` (Caddy's internal CA, marked `internal`) |
pub fn arbitrate_challenge_mode(has_dns_provider: bool, port_80_reachable: bool) -> ArbitrationMode {
    if has_dns_provider {
        ArbitrationMode::Dns01
    } else if port_80_reachable {
        ArbitrationMode::Http01
    } else {
        ArbitrationMode::Internal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_provider_wins_over_port_80() {
        assert_eq!(
            arbitrate_challenge_mode(true, true),
            ArbitrationMode::Dns01
        );
        assert_eq!(
            arbitrate_challenge_mode(true, false),
            ArbitrationMode::Dns01
        );
    }

    #[test]
    fn port_80_selected_when_no_dns_provider() {
        assert_eq!(
            arbitrate_challenge_mode(false, true),
            ArbitrationMode::Http01
        );
    }

    #[test]
    fn fallback_to_internal_when_neither_available() {
        assert_eq!(
            arbitrate_challenge_mode(false, false),
            ArbitrationMode::Internal
        );
    }
}

