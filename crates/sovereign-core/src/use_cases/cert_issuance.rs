//! Certificate issuance and renewal worker (Phase 09.4).
//!
//! Drives the certificate lifecycle FSM:
//!   - `Pending -> Issuing -> Issued`
//!   - `RenewalDue -> Issuing -> Issued`
//!   - On failure: classifies error (permanent vs retryable) and moves to `Pending` / `RenewalFailed`.

use sha2::{Digest, Sha256};
use tracing::{error, info, warn};

use crate::domain::{
    arbitrate_challenge_mode, ArbitrationMode, Certificate, CertificateStatus, Timestamp,
};
use crate::error::AppError;
use crate::ports::{CertificateEvent, CertificateMaterial, CertificateStorePort};

/// Classification of certificate issuance failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssuanceFailureKind {
    /// Retryable: rate limits, network timeouts, temporary CA outages.
    Retryable,
    /// Permanent: NXDOMAIN, CAA record refusal, authorization rejected.
    Permanent,
}

impl IssuanceFailureKind {
    pub fn classify(error_msg: &str) -> Self {
        let lower = error_msg.to_ascii_lowercase();
        if lower.contains("rate limit")
            || lower.contains("timeout")
            || lower.contains("connection refused")
            || lower.contains("try again")
            || lower.contains("temporary")
        {
            Self::Retryable
        } else {
            Self::Permanent
        }
    }

    pub fn retry_delay_secs(self) -> Option<i64> {
        match self {
            Self::Retryable => Some(300), // 5 minutes
            Self::Permanent => None,      // Operator intervention needed
        }
    }
}

/// Simulated or pluggable certificate generator for issuance.
pub trait CertIssuer: Send + Sync {
    fn issue(
        &self,
        cert: &Certificate,
        mode: ArbitrationMode,
    ) -> Result<CertificateMaterial, AppError>;
}

/// Default software issuer generating mock/internal certificate materials for testing & local engine.
#[derive(Debug, Default, Clone)]
pub struct LocalInternalIssuer;

impl CertIssuer for LocalInternalIssuer {
    fn issue(
        &self,
        cert: &Certificate,
        _mode: ArbitrationMode,
    ) -> Result<CertificateMaterial, AppError> {
        let now = Timestamp::now().as_secs();
        // 90-day validity window
        let not_before = now;
        let not_after = now + 90 * 86400;

        let mut hasher = Sha256::new();
        hasher.update(cert.id.as_uuid().as_bytes());
        hasher.update(now.to_be_bytes());
        let hash = hasher.finalize();
        let fingerprint = hash.iter().map(|b| format!("{:02x}", b)).collect::<String>();

        let mut material = CertificateMaterial::new(fingerprint, not_before, not_after);
        material.covered_hostnames = Some(cert.hostnames.clone());
        material.key_matches = true;
        Ok(material)
    }
}

/// Drive one tick of certificate issuance and renewal across all active assignments.
pub async fn drive_cert_issuance(
    store: &dyn CertificateStorePort,
    issuer: &dyn CertIssuer,
    has_dns_provider: bool,
    port_80_reachable: bool,
    actor: &str,
) -> Result<usize, AppError> {
    let certificates = store.list_certificates(None).await?;
    let mut processed = 0;

    for cert in certificates {
        match cert.status {
            CertificateStatus::Pending => {
                if process_issuance(
                    store,
                    issuer,
                    &cert,
                    has_dns_provider,
                    port_80_reachable,
                    actor,
                    false,
                )
                .await?
                {
                    processed += 1;
                }
            }
            CertificateStatus::RenewalDue => {
                if process_issuance(
                    store,
                    issuer,
                    &cert,
                    has_dns_provider,
                    port_80_reachable,
                    actor,
                    true,
                )
                .await?
                {
                    processed += 1;
                }
            }
            _ => {}
        }
    }

    Ok(processed)
}

async fn process_issuance(
    store: &dyn CertificateStorePort,
    issuer: &dyn CertIssuer,
    cert: &Certificate,
    has_dns_provider: bool,
    port_80_reachable: bool,
    actor: &str,
    is_renewal: bool,
) -> Result<bool, AppError> {
    let mode = arbitrate_challenge_mode(has_dns_provider, port_80_reachable);
    info!(
        cert_id = %cert.id,
        hostnames = ?cert.hostnames,
        %mode,
        is_renewal,
        "initiating certificate issuance"
    );

    // 1. Move to Issuing
    let claimed = store
        .transition_certificate(
            cert.id,
            CertificateEvent {
                to: CertificateStatus::Issuing,
                error: None,
                retry_after: None,
                actor: actor.to_string(),
            },
        )
        .await;

    if let Err(e) = claimed {
        warn!(cert_id = %cert.id, error = %e, "could not claim certificate for issuance");
        return Ok(false);
    }

    // 2. Request material from issuer
    match issuer.issue(cert, mode) {
        Ok(material) => {
            // 3. Attach and validate material
            if let Err(e) = store.set_certificate_material(cert.id, &material, actor).await {
                error!(cert_id = %cert.id, error = %e, "material validation failed");
                let failure = IssuanceFailureKind::Permanent;
                let _ = store
                    .transition_certificate(
                        cert.id,
                        CertificateEvent {
                            to: if is_renewal {
                                CertificateStatus::RenewalFailed
                            } else {
                                CertificateStatus::Pending
                            },
                            error: Some(e.to_string()),
                            retry_after: failure.retry_delay_secs(),
                            actor: actor.to_string(),
                        },
                    )
                    .await;
                return Err(e);
            }

            // 4. Transition to Issued
            store
                .transition_certificate(
                    cert.id,
                    CertificateEvent {
                        to: CertificateStatus::Issued,
                        error: None,
                        retry_after: None,
                        actor: actor.to_string(),
                    },
                )
                .await?;

            info!(cert_id = %cert.id, "certificate successfully issued and verified");
            Ok(true)
        }
        Err(e) => {
            let err_str = e.to_string();
            let failure = IssuanceFailureKind::classify(&err_str);
            error!(
                cert_id = %cert.id,
                error = %err_str,
                ?failure,
                "issuance failed; recording failure transition"
            );

            let _ = store
                .transition_certificate(
                    cert.id,
                    CertificateEvent {
                        to: if is_renewal {
                            CertificateStatus::RenewalFailed
                        } else {
                            CertificateStatus::Pending
                        },
                        error: Some(err_str),
                        retry_after: failure.retry_delay_secs(),
                        actor: actor.to_string(),
                    },
                )
                .await;

            Ok(false)
        }
    }
}
