//! The certificate inventory port (V0.6 hosting blueprint §4.3/§8).
//!
//! Deliberately separate from [`crate::ports::StoragePort`]: the
//! blueprint warns against turning storage into "a giant collection
//! of unrelated operations", and certificate lifecycle has exactly
//! one interesting invariant — the FSM is enforced where the row is
//! written. Implementations MUST refuse a status change that
//! [`crate::domain::CertificateStatus::can_transition_to`] forbids,
//! the same way deployment transitions are enforced at the storage
//! chokepoint.
//!
//! Private keys never pass through this port: only material
//! *metadata* (fingerprint, validity window, generations). Key files
//! live in the protected certificate directory (invariant 8).

use async_trait::async_trait;

use crate::domain::{Certificate, CertificateId, CertificateStatus, NewCertificate, ServerId};
use crate::error::AppError;

/// One lifecycle change request. `error`/`retry_after` are populated
/// on failure edges (`Issuing -> Pending`, `RenewalDue ->
/// RenewalFailed`) so the retry schedule is durable, not in-memory.
#[derive(Debug, Clone)]
pub struct CertificateEvent {
    pub to: CertificateStatus,
    pub error: Option<String>,
    pub retry_after: Option<i64>,
    pub actor: String,
}

/// Verified material from a successful ACME order.
#[derive(Debug, Clone)]
pub struct CertificateMaterial {
    /// SHA-256 of the DER leaf certificate.
    pub fingerprint_sha256: String,
    pub not_before: i64,
    pub not_after: i64,
    /// Verified that the private key matches the public certificate.
    pub key_matches: bool,
    /// Optional hostnames covered by the leaf certificate.
    pub covered_hostnames: Option<Vec<String>>,
}

impl CertificateMaterial {
    pub fn new(fingerprint_sha256: impl Into<String>, not_before: i64, not_after: i64) -> Self {
        Self {
            fingerprint_sha256: fingerprint_sha256.into(),
            not_before,
            not_after,
            key_matches: true,
            covered_hostnames: None,
        }
    }
}

/// A durable checkpoint for one external step (order, DNS change,
/// proxy delivery). Every attempt gets a row BEFORE the attempt, so
/// a crash between "tried" and "recorded" is visible to the
/// reconciler (invariant 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
}

impl OperationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

/// The certificate inventory. Storage-backed implementations
/// enforce the FSM and append audit rows for every mutation.
#[async_trait]
pub trait CertificateStorePort: Send + Sync {
    /// Open an inventory row in `Pending`. Hostnames must be sorted
    /// and normalized by the caller (the use case owns policy; the
    /// port owns durability).
    async fn add_certificate(
        &self,
        new: NewCertificate,
        actor: &str,
    ) -> Result<Certificate, AppError>;

    async fn get_certificate(
        &self,
        id: CertificateId,
    ) -> Result<Option<Certificate>, AppError>;

    /// All rows, or only one server's rows when `server_id` is given.
    async fn list_certificates(
        &self,
        server_id: Option<ServerId>,
    ) -> Result<Vec<Certificate>, AppError>;

    /// The single chokepoint for status changes: refuses transitions
    /// not allowed by the FSM with `Validation`, records `error` /
    /// `retry_after`, and audits the edge. Mirrors
    /// `StoragePort::transition_deployment`.
    async fn transition_certificate(
        &self,
        id: CertificateId,
        event: CertificateEvent,
    ) -> Result<Certificate, AppError>;

    /// Attach verified material to an `Issued` row (the order
    /// completed and the chain/coverage/key checks passed).
    async fn set_certificate_material(
        &self,
        id: CertificateId,
        material: &CertificateMaterial,
        actor: &str,
    ) -> Result<Certificate, AppError>;

    /// Bump the delivered generation and stamp the last verified
    /// reload, alongside (not instead of) the `Deploying -> Active`
    /// transition.
    async fn record_certificate_delivery(
        &self,
        id: CertificateId,
        generation: i64,
        reloaded_at: i64,
        actor: &str,
    ) -> Result<Certificate, AppError>;

    /// Open a durable operation checkpoint. Returns the row id.
    async fn begin_certificate_operation(
        &self,
        certificate_id: CertificateId,
        kind: &str,
    ) -> Result<i64, AppError>;

    /// Close a checkpoint. `Running` keeps the row open for the crash
    /// window; only `Succeeded`/`Failed` end it.
    async fn finish_certificate_operation(
        &self,
        operation_id: i64,
        status: OperationStatus,
        error: Option<&str>,
    ) -> Result<(), AppError>;
}
