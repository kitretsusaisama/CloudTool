//! Enrolled identity registry for remote-proxy mTLS peers.
//!
//! A certificate is trusted for activation only when its SHA-256 fingerprint
//! is enrolled for the exact host and CA/trust generation. The transport
//! layer still validates the X.509 chain, validity, and client-auth EKU.

use crate::{
    domain::ServerId,
    error::AppError,
};

/// Durable enrollment record for one exact proxy client certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProxyPeerCertificateRecord {
    /// Sovereign server whose proxy identity this certificate represents.
    pub server_id: ServerId,
    /// Lowercase SHA-256 of the complete leaf certificate DER.
    pub certificate_sha256: String,
    /// CA/trust generation under which this certificate was enrolled.
    pub trust_generation: u64,
    /// Inclusive X.509 not-before timestamp (Unix seconds).
    pub not_before_unix: i64,
    /// Exclusive X.509 not-after timestamp (Unix seconds).
    pub not_after_unix: i64,
    /// Revocation timestamp, if the certificate has been revoked.
    pub revoked_at_unix: Option<i64>,
}

impl RemoteProxyPeerCertificateRecord {
    /// Return the canonical URI SAN expected for this enrolled server.
    pub fn expected_spiffe_id(&self) -> String {
        format!("spiffe://sovereign/proxy/{}", self.server_id)
    }

    /// Validate immutable identity fields and the time window.
    pub fn validate_for(
        &self,
        certificate_sha256: &str,
        trust_generation: u64,
        now_unix: i64,
    ) -> Result<(), AppError> {
        if self.server_id.is_nil()
            || self.certificate_sha256.len() != 64
            || !self.certificate_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.certificate_sha256 != certificate_sha256
            || self.trust_generation == 0
            || self.trust_generation != trust_generation
            || self.not_before_unix <= 0
            || self.not_after_unix <= self.not_before_unix
            || now_unix < self.not_before_unix
            || now_unix >= self.not_after_unix
        {
            return Err(AppError::Unauthenticated("proxy certificate is not enrolled for the active trust generation".into()));
        }
        if self.revoked_at_unix.is_some() {
            return Err(AppError::Unauthenticated("proxy certificate has been revoked".into()));
        }
        Ok(())
    }
}

/// Read-only registry consulted for every new mTLS activation connection.
#[async_trait::async_trait]
pub trait RemoteProxyPeerCertificateRegistryPort: Send + Sync {
    /// Look up the exact leaf fingerprint. The caller must still validate the
    /// returned trust generation, validity interval, revocation marker and
    /// certificate URI SAN before trusting the peer.
    async fn get_remote_proxy_peer_certificate(
        &self,
        certificate_sha256: &str,
    ) -> Result<Option<RemoteProxyPeerCertificateRecord>, AppError>;
}
