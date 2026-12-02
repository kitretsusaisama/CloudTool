// `Certificate` — the durable lifecycle record for one public
// certificate: issuance, delivery to the active proxy, renewal, and
// failure bookkeeping (V0.6 hosting blueprint §4.3).
//
// The state machine is the product's answer to the #1 TLS failure
// mode — a control plane that records success while the server still
// serves something else. `Active` means the verified-served
// generation; every edge into it passes through `Deploying`, and a
// failed delivery goes back to `Issued`, never forward. The private
// key itself never lives here: only its material references and
// metadata (invariant 8: audit without secrets).

use super::id::{CertificateId, ServerId};
use serde::{Deserialize, Serialize};

/// The certificate lifecycle. Every transition must be allowed by
/// [`CertificateStatus::can_transition_to`]; the storage layer is the
/// single point of enforcement, same as the other FSMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum CertificateStatus {
    /// Row created; no ACME order submitted yet.
    Pending,
    /// An issuance or renewal order is in flight.
    Issuing,
    /// Material exists and verified (chain, coverage, key match) but
    /// is not what the proxy is serving.
    Issued,
    /// Being delivered to the deployment target; the *previous*
    /// material is still live until this reaches `Active`.
    Deploying,
    /// Verified as the served generation on the target proxy.
    Active,
    /// Inside the configured renewal window; renewal not yet started.
    RenewalDue,
    /// A renewal attempt failed; `failure_reason`/`retry_after` carry
    /// the plan. The old certificate is still `Active`-served until
    /// expiry flips this to `Expired`.
    RenewalFailed,
    /// Served but unhealthy (delivery verification failing, key
    /// mismatch detected, target degraded).
    Degraded,
    /// `not_after` has passed. Recoverable by reissuance.
    Expired,
    /// Explicitly revoked. Terminal; kept for audit.
    Revoked,
}

impl CertificateStatus {
    pub fn can_transition_to(self, other: Self) -> bool {
        use CertificateStatus::*;
        matches!(
            (self, other),
            (Pending, Issuing)
                // Issuance failed → back to Pending for the retry
                // schedule; the attempt itself is an operation row.
                | (Issuing, Issued)
                | (Issuing, Pending)
                | (Issued, Deploying)
                // Delivery failed: keep the material, retry later.
                // A failed activation must never destroy the working
                // certificate (invariant 5), and must never mark the
                // new one Active (invariant 7).
                | (Deploying, Active)
                | (Deploying, Issued)
                | (Active, RenewalDue)
                | (Active, Degraded)
                | (RenewalDue, Issuing)
                | (RenewalDue, RenewalFailed)
                | (RenewalFailed, Issuing)
                | (Degraded, Active)
                | (Degraded, RenewalDue)
                | (Expired, Issuing)
                // Anything that holds material can lapse or be revoked.
                | (Issued, Expired)
                | (Active, Expired)
                | (RenewalDue, Expired)
                | (RenewalFailed, Expired)
                | (Degraded, Expired)
                | (Issued, Revoked)
                | (Deploying, Revoked)
                | (Active, Revoked)
                | (RenewalDue, Revoked)
                | (RenewalFailed, Revoked)
                | (Degraded, Revoked)
                | (Expired, Revoked)
        )
    }

    /// `Expired` deliberately is NOT terminal: reissuance is the
    /// recovery path the renewal pipeline drives.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Revoked)
    }

    /// Whether this status may be what a live listener serves.
    pub fn is_served_state(self) -> bool {
        matches!(self, Self::Active | Self::Degraded | Self::RenewalDue | Self::RenewalFailed | Self::Expired)
    }
}

impl std::fmt::Display for CertificateStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Pending => "pending",
            Self::Issuing => "issuing",
            Self::Issued => "issued",
            Self::Deploying => "deploying",
            Self::Active => "active",
            Self::RenewalDue => "renewal_due",
            Self::RenewalFailed => "renewal_failed",
            Self::Degraded => "degraded",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        };
        f.write_str(s)
    }
}

impl std::str::FromStr for CertificateStatus {
    type Err = crate::error::AppError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        use CertificateStatus::*;
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Pending),
            "issuing" => Ok(Issuing),
            "issued" => Ok(Issued),
            "deploying" => Ok(Deploying),
            "active" => Ok(Active),
            "renewal_due" => Ok(RenewalDue),
            "renewal_failed" => Ok(RenewalFailed),
            "degraded" => Ok(Degraded),
            "expired" => Ok(Expired),
            "revoked" => Ok(Revoked),
            _ => Err(crate::error::AppError::validation(format!(
                "unknown certificate status `{s}`"
            ))),
        }
    }
}

/// Who issued the certificate: an internal authority (LAN/local) or ACME (public).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, Default)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum IssuerKind {
    #[default]
    Internal,
    Acme,
}

impl std::fmt::Display for IssuerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Internal => write!(f, "internal"),
            Self::Acme => write!(f, "acme"),
        }
    }
}

/// How ownership of a hostname was proven for an order. Mirrors the
/// two ACME methods the platform supports; stored as TEXT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeMethod {
    Dns01,
    Http01,
}

impl std::fmt::Display for ChallengeMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dns01 => "dns-01",
            Self::Http01 => "http-01",
        })
    }
}

/// The durable certificate inventory row (§4.3 field list). Private
/// keys live in the protected certificate directory, never here.
///
/// No `sqlx::FromRow`: `hostnames` and `challenge` are TEXT columns
/// that need explicit JSON/`FromStr` mapping, done by the storage
/// adapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Certificate {
    pub id: CertificateId,
    pub server_id: ServerId,
    /// The hostname set the material covers, sorted and normalized.
    /// JSON-encoded TEXT column.
    pub hostnames: Vec<String>,
    /// Issuer identity, e.g. `letsencrypt` / `letsencrypt-staging`.
    pub issuer: String,
    #[serde(default)]
    pub issuer_kind: IssuerKind,
    pub challenge: ChallengeMethod,
    /// ACME account reference (directory URL + kid), not credentials.
    pub acme_account_ref: Option<String>,
    /// DNS provider config id for dns-01, not credentials.
    pub dns_provider_ref: Option<String>,
    /// SHA-256 fingerprint of the DER leaf, once issued.
    pub fingerprint_sha256: Option<String>,
    pub not_before: Option<i64>,
    pub not_after: Option<i64>,
    pub status: CertificateStatus,
    /// Where verified material is served, e.g. `proxy:server-01`.
    pub deployment_target: Option<String>,
    /// Monotonically increasing delivered-material generation
    /// (distinct from route generations).
    pub generation: i64,
    pub last_successful_reload: Option<i64>,
    pub failure_reason: Option<String>,
    /// Earliest next attempt; the retry schedule, not a lock.
    pub retry_after: Option<i64>,
    /// Whether the expiry/renewal-failure alert already fired, so
    /// the background path does not re-alert every sweep.
    pub alert_dispatched: bool,
    /// Who last wrote this row (opener or latest lifecycle actor).
    /// Audit is per-event; this is the cheap "current owner of the
    /// pen" for operator display.
    pub actor: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Input for opening an inventory row (always `Pending` until an
/// order is submitted).
#[derive(Debug, Clone)]
pub struct NewCertificate {
    pub server_id: ServerId,
    pub hostnames: Vec<String>,
    pub issuer: String,
    pub issuer_kind: IssuerKind,
    pub challenge: ChallengeMethod,
    pub acme_account_ref: Option<String>,
    pub dns_provider_ref: Option<String>,
    pub deployment_target: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn happy_path_walks_the_documented_chain() {
        use CertificateStatus::*;
        let chain = [Pending, Issuing, Issued, Deploying, Active, RenewalDue, Issuing];
        for pair in chain.windows(2) {
            assert!(
                pair[0].can_transition_to(pair[1]),
                "{} -> {} must be allowed",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn failed_delivery_returns_to_issued_not_active() {
        // The success edge is only ever taken on a verified delivery;
        // the failure edge keeps the material and stays short of
        // `Active` (invariants 5 and 7).
        assert!(CertificateStatus::Deploying.can_transition_to(CertificateStatus::Active));
        assert!(CertificateStatus::Deploying.can_transition_to(CertificateStatus::Issued));
        assert!(!CertificateStatus::Issuing.can_transition_to(CertificateStatus::Active));
    }

    #[test]
    fn no_skips_into_issued_or_active() {
        use CertificateStatus::*;
        // `Degraded` is deliberately absent: it holds material that
        // was once verified-served, so re-verification returns it to
        // `Active` without a new order.
        for from in [Pending, RenewalDue, RenewalFailed, Expired] {
            assert!(!from.can_transition_to(Active), "{from} -> Active must be refused");
            assert!(!from.can_transition_to(Issued), "{from} -> Issued must be refused");
        }
        assert!(!Issuing.can_transition_to(Deploying));
        assert!(!Pending.can_transition_to(Deploying));
    }

    #[test]
    fn revoked_is_the_only_terminal() {
        for status in [
            CertificateStatus::Pending,
            CertificateStatus::Active,
            CertificateStatus::Expired,
        ] {
            assert!(!status.is_terminal(), "{status} must not be terminal");
        }
        assert!(CertificateStatus::Revoked.is_terminal());
        // Nothing leaves Revoked.
        use CertificateStatus::*;
        for to in [Pending, Issuing, Issued, Deploying, Active, RenewalDue, Expired] {
            assert!(!Revoked.can_transition_to(to));
        }
    }

    #[test]
    fn status_parse_roundtrip() {
        use CertificateStatus::*;
        for s in [
            Pending, Issuing, Issued, Deploying, Active, RenewalDue, RenewalFailed, Degraded,
            Expired, Revoked,
        ] {
            assert_eq!(s.to_string().parse::<CertificateStatus>().unwrap(), s);
        }
        assert!("sha256".parse::<CertificateStatus>().is_err());
    }
}
