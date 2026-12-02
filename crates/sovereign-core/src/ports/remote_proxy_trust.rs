//! Durable monotonic trust-generation state for remote proxy activation.
//!
//! The listener must not silently restart with an older CA/CRL bundle. The
//! storage adapter persists the active generation and exact trust-bundle hash
//! before a replacement TLS verifier is made active. This database-backed
//! high-water mark survives ordinary process restarts but is not a hardware or
//! remote anti-rollback anchor: restoring an older database snapshot can also
//! restore an older generation. Environments requiring restore resistance must
//! additionally pin the generation in an independently protected authority.

use crate::{domain::ServerId, error::AppError};

/// Immutable record describing the currently authorized mTLS trust bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProxyTrustGenerationRecord {
    /// Exact Sovereign server whose host activation listener owns this trust set.
    pub server_id: ServerId,
    /// Monotonic trust generation for this server. Zero is reserved and invalid.
    pub generation: u64,
    /// SHA-256 of the canonical root-certificate and CRL set.
    pub bundle_sha256: String,
    /// Unix time at which this generation was first durably activated.
    pub activated_at_unix: i64,
}

impl RemoteProxyTrustGenerationRecord {
    /// Validate the persisted trust-generation identity.
    pub fn validate(&self) -> Result<(), AppError> {
        if self.server_id.is_nil()
            || self.generation == 0
            || self.generation > i64::MAX as u64
            || self.activated_at_unix <= 0
            || self.bundle_sha256.len() != 64
            || !self.bundle_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(AppError::validation("remote proxy trust-generation record is invalid"));
        }
        Ok(())
    }
}

/// Durable trust-generation high-water mark.
///
/// `initialize_or_confirm` is used only at host startup: it creates the first
/// record if absent, otherwise it requires an exact generation/digest match.
/// `advance` is a compare-and-swap and must never permit generation rollback.
#[async_trait::async_trait]
pub trait RemoteProxyTrustGenerationPort: Send + Sync {
    /// Return the current generation, or `None` before first bootstrap.
    async fn current_remote_proxy_trust_generation(
        &self,
        server_id: ServerId,
    ) -> Result<Option<RemoteProxyTrustGenerationRecord>, AppError>;

    /// Initialize the trust state or confirm that startup material exactly
    /// matches the already-persisted generation and digest.
    async fn initialize_or_confirm_remote_proxy_trust_generation(
        &self,
        record: &RemoteProxyTrustGenerationRecord,
        actor: &str,
    ) -> Result<RemoteProxyTrustGenerationRecord, AppError>;

    /// Atomically advance from `expected_generation` to a strictly newer
    /// generation. Retrying the exact same target generation/digest is
    /// idempotent, including after a process crash between persistence and
    /// TLS activation.
    async fn advance_remote_proxy_trust_generation(
        &self,
        expected_generation: u64,
        record: &RemoteProxyTrustGenerationRecord,
        actor: &str,
    ) -> Result<RemoteProxyTrustGenerationRecord, AppError>;
}
