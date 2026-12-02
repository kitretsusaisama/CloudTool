//! Authenticated, replay-resistant host activation protocol (P11.28f).
//!
//! This protocol is intended to run *inside* a mutually authenticated TLS
//! session. `RemoteProxyVerifiedPeer` must be constructed only from the TLS
//! layer's verified client certificate and validated SPIFFE URI. The HMAC is
//! an additional message-integrity and audience-binding layer; it is not a
//! replacement for certificate-chain validation, revocation, or mTLS.
//!
//! Requests are bound to one proxy peer, one host, one immutable transaction,
//! one action, a short validity window, and a single-use nonce. A durable
//! [`RemoteProxyActivationReplayPort`] must atomically consume that nonce
//! before an activation handler is allowed to dispatch an effect.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    error::AppError,
    ports::{
        RemoteProxyJournalPhase, RemoteProxyReadback, RemoteProxyReceipt, RemoteProxyReceiptPhase, RemoteProxyTransaction,
    },
};

const PROTOCOL_VERSION: u16 = 1;
const MIN_TTL_SECS: i64 = 5;
const MAX_TTL_SECS: i64 = 120;
const MAX_CLOCK_SKEW_SECS: i64 = 30;
const MAC_CONTEXT: &str = "sovereign.remote-proxy.activation.v1";
const STATIC_TEST_KEY_ID: &str = "static-v1";

/// Operation requested from the authenticated host proxy controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteProxyActivationAction {
    /// Validate policy, capture prior state and durably prepare without activation.
    Prepare,
    /// Read the host's durable operation journal without mutation.
    Inspect,
    /// Activate only the exact candidate already recorded as prepared.
    Commit,
    /// Read back the active route from the selected proxy engine.
    Readback,
    /// Restore an exact prior snapshot using a generation compare-and-swap.
    Restore,
}

/// Verified client identity supplied by the mTLS acceptor.
///
/// The value must be created only after chain, EKU, validity, revocation and
/// exact SPIFFE URI checks have succeeded. It is not itself a certificate
/// verifier; the constructor's name makes that boundary explicit.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteProxyVerifiedPeer {
    spiffe_id: String,
    certificate_sha256: String,
}

impl fmt::Debug for RemoteProxyVerifiedPeer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteProxyVerifiedPeer")
            .field("spiffe_id", &self.spiffe_id)
            .field("certificate_sha256", &self.certificate_sha256)
            .finish()
    }
}

impl RemoteProxyVerifiedPeer {
    /// Construct a peer identity from an already verified mTLS client
    /// certificate. `spiffe_id` is checked again against the target host for
    /// every request; the certificate digest must be lowercase SHA-256 hex.
    pub fn from_verified_mtls(
        spiffe_id: impl Into<String>,
        certificate_sha256: impl Into<String>,
    ) -> Result<Self, AppError> {
        let spiffe_id = spiffe_id.into();
        let certificate_sha256 = certificate_sha256.into();
        if spiffe_id.len() > 256
            || !spiffe_id.starts_with("spiffe://sovereign/proxy/")
            || spiffe_id.chars().any(|character| matches!(character, '?' | '#' | '\\'))
        {
            return Err(AppError::validation("verified proxy peer has an invalid SPIFFE identity"));
        }
        validate_sha256(&certificate_sha256, "peer certificate")?;
        Ok(Self { spiffe_id, certificate_sha256 })
    }

    /// Exact SPIFFE identity asserted by the mTLS layer.
    pub fn spiffe_id(&self) -> &str { &self.spiffe_id }

    /// SHA-256 fingerprint of the verified leaf certificate.
    pub fn certificate_sha256(&self) -> &str { &self.certificate_sha256 }
}

/// One signed activation command. Its transaction is always included so the
/// receiving host can independently recompute and validate the request digest.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyActivationRequest {
    /// Wire protocol version.
    pub schema_version: u16,
    /// Unique request ID for audit and correlation.
    pub request_id: Uuid,
    /// Single-use random nonce consumed by the durable replay ledger.
    pub nonce: Uuid,
    /// Unix seconds when the sender created the request.
    pub issued_at_unix: i64,
    /// Exclusive expiry boundary in Unix seconds.
    pub expires_at_unix: i64,
    /// Requested operation.
    pub action: RemoteProxyActivationAction,
    /// Immutable target transaction.
    pub transaction: RemoteProxyTransaction,
    /// Required only for restore; must exceed the candidate generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_generation: Option<u64>,
}

impl fmt::Debug for RemoteProxyActivationRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationRequest")
            .field("schema_version", &self.schema_version)
            .field("request_id", &self.request_id)
            .field("nonce", &"[REDACTED]")
            .field("issued_at_unix", &self.issued_at_unix)
            .field("expires_at_unix", &self.expires_at_unix)
            .field("action", &self.action)
            .field("operation_id", &self.transaction.operation_id)
            .field("server_id", &self.transaction.server_id())
            .field("generation", &self.transaction.generation)
            .field("restore_generation", &self.restore_generation)
            .finish()
    }
}

impl RemoteProxyActivationRequest {
    /// Construct a protocol request with a bounded lifetime and fresh IDs.
    pub fn new(
        action: RemoteProxyActivationAction,
        transaction: RemoteProxyTransaction,
        issued_at_unix: i64,
        ttl_secs: i64,
        restore_generation: Option<u64>,
    ) -> Result<Self, AppError> {
        if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&ttl_secs) {
            return Err(AppError::validation("activation request TTL must be between 5 and 120 seconds"));
        }
        let expires_at_unix = issued_at_unix.checked_add(ttl_secs)
            .ok_or_else(|| AppError::validation("activation request expiry overflow"))?;
        let request = Self {
            schema_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4(),
            nonce: Uuid::new_v4(),
            issued_at_unix,
            expires_at_unix,
            action,
            transaction,
            restore_generation,
        };
        request.validate_shape()?;
        Ok(request)
    }

    /// Validate immutable request and action-specific generation constraints.
    pub fn validate_shape(&self) -> Result<(), AppError> {
        if self.schema_version != PROTOCOL_VERSION {
            return Err(AppError::validation("unsupported remote proxy activation protocol version"));
        }
        if self.request_id.is_nil() || self.nonce.is_nil() {
            return Err(AppError::validation("activation request and nonce UUIDs must be non-nil"));
        }
        if self.issued_at_unix <= 0 || self.expires_at_unix <= self.issued_at_unix {
            return Err(AppError::validation("activation request validity interval is invalid"));
        }
        let ttl = self.expires_at_unix - self.issued_at_unix;
        if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&ttl) {
            return Err(AppError::validation("activation request validity interval exceeds its bound"));
        }
        self.transaction.validate()?;
        match (self.action, self.restore_generation) {
            (RemoteProxyActivationAction::Restore, Some(generation))
                if generation > self.transaction.generation && generation <= i64::MAX as u64 => {}
            (RemoteProxyActivationAction::Restore, _) => {
                return Err(AppError::validation("restore action requires a generation newer than the candidate"));
            }
            (_, None) => {}
            (_, Some(_)) => {
                return Err(AppError::validation("restore_generation is only valid for a restore action"));
            }
        }
        Ok(())
    }
}

/// Signed activation request. The MAC covers the request and the exact peer
/// SPIFFE identity plus leaf certificate fingerprint (audience binding).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyActivationEnvelope {
    /// Identifier of the host key used to authenticate this message. The ID
    /// is itself covered by the HMAC and selects an active or grace-period key.
    pub key_id: String,
    /// Signed request body.
    pub request: RemoteProxyActivationRequest,
    /// Lowercase HMAC-SHA-256 digest over the peer-bound canonical frame.
    pub mac_sha256: String,
}

impl fmt::Debug for RemoteProxyActivationEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationEnvelope")
            .field("key_id", &self.key_id)
            .field("request", &self.request)
            .field("mac_sha256", &"[REDACTED]")
            .finish()
    }
}

/// Authenticated request after MAC, TLS-principal binding, expiry and replay
/// checks have all succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedRemoteProxyActivation {
    request: RemoteProxyActivationRequest,
    peer: RemoteProxyVerifiedPeer,
}

impl AuthenticatedRemoteProxyActivation {
    /// Validated request body; callers may dispatch only this value, never the
    /// untrusted envelope supplied by the network.
    pub fn request(&self) -> &RemoteProxyActivationRequest { &self.request }

    /// Authenticated peer identity.
    pub fn peer(&self) -> &RemoteProxyVerifiedPeer { &self.peer }
}


/// Typed result returned by the host after an authenticated activation RPC.
/// The response intentionally carries receipts/readback only; it never returns
/// private proxy configuration or snapshot plaintext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyActivationDispatchResult {
    /// Dispatch result schema version.
    pub schema_version: u16,
    /// Request identifier from the authenticated request.
    pub request_id: Uuid,
    /// Immutable operation identifier.
    pub operation_id: Uuid,
    /// Action that was authenticated and dispatched.
    pub action: RemoteProxyActivationAction,
    /// Durable coordinator phase, when the action addresses a journaled operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_phase: Option<RemoteProxyJournalPhase>,
    /// Identity-bound host operation receipt, where applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<RemoteProxyReceipt>,
    /// Independent worker observation for a readback action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readback: Option<RemoteProxyReadback>,
}

impl RemoteProxyActivationDispatchResult {
    /// Validate response identity and action-specific result shape against the
    /// authenticated request before a network response is emitted.
    pub fn validate_for(
        &self,
        activation: &AuthenticatedRemoteProxyActivation,
    ) -> Result<(), AppError> {
        let request = activation.request();
        if self.schema_version != PROTOCOL_VERSION
            || self.request_id != request.request_id
            || self.operation_id != request.transaction.operation_id
            || self.action != request.action
        {
            return Err(AppError::validation("remote proxy activation result identity mismatch"));
        }
        match request.action {
            RemoteProxyActivationAction::Readback => {
                if self.readback.is_none() || self.receipt.is_some() || self.journal_phase.is_some() {
                    return Err(AppError::validation("readback result has an invalid response shape"));
                }
            }
            RemoteProxyActivationAction::Inspect => {
                if self.readback.is_some() {
                    return Err(AppError::validation("inspect result cannot contain a worker readback"));
                }
            }
            RemoteProxyActivationAction::Prepare
            | RemoteProxyActivationAction::Commit
            | RemoteProxyActivationAction::Restore => {
                if self.readback.is_some() || self.receipt.is_none() || self.journal_phase.is_none() {
                    return Err(AppError::validation("mutating activation result is missing journal evidence"));
                }
            }
        }
        if let Some(receipt) = &self.receipt {
            let transaction = &request.transaction;
            if receipt.operation_id != self.operation_id
                || receipt.operation_sha256 != transaction.request_sha256()?
                || receipt.server_id != transaction.server_id()
                || receipt.app_id != transaction.app_id()
                || receipt.deployment_id != transaction.deployment_id()
                || receipt.deployment_fence != transaction.deployment_fence
                || receipt.engine != transaction.engine
                || receipt.host != transaction.host()
                || receipt.generation != transaction.generation
                || receipt.expected_previous_generation != transaction.expected_previous_generation
                || receipt.candidate_sha256 != transaction.candidate.config_sha256
            {
                return Err(AppError::validation("remote proxy activation receipt transaction mismatch"));
            }
            if request.action != RemoteProxyActivationAction::Inspect {
                let phase_matches = matches!(
                    (receipt.phase, self.journal_phase),
                    (RemoteProxyReceiptPhase::Prepared, Some(RemoteProxyJournalPhase::Prepared))
                        | (RemoteProxyReceiptPhase::Committed, Some(RemoteProxyJournalPhase::Committed))
                        | (RemoteProxyReceiptPhase::Restored, Some(RemoteProxyJournalPhase::Restored))
                        | (RemoteProxyReceiptPhase::NeedsOperator, Some(RemoteProxyJournalPhase::NeedsOperator))
                );
                if !phase_matches {
                    return Err(AppError::validation("remote proxy activation receipt phase differs from journal phase"));
                }
            }
            if request.action == RemoteProxyActivationAction::Restore
                && receipt.phase == RemoteProxyReceiptPhase::Restored
                && receipt.restore_generation != request.restore_generation
            {
                return Err(AppError::validation("remote proxy activation restore generation mismatch"));
            }
        }
        if let Some(readback) = &self.readback {
            let transaction = &request.transaction;
            if readback.server_id != transaction.server_id()
                || readback.app_id != transaction.app_id()
                || readback.deployment_id != transaction.deployment_id()
                || readback.deployment_fence != transaction.deployment_fence
                || readback.engine != transaction.engine
                || readback.host != transaction.host()
            {
                return Err(AppError::validation("remote proxy activation readback target mismatch"));
            }
        }
        Ok(())
    }
}

/// Authenticated command dispatch boundary. Implementations must accept only
/// [`AuthenticatedRemoteProxyActivation`] values and must revalidate durable
/// operation identity, fencing and host policy before invoking any effect.
#[async_trait]
pub trait RemoteProxyActivationDispatchPort: Send + Sync {
    /// Dispatch one authenticated command to the host transaction coordinator.
    async fn dispatch(
        &self,
        activation: AuthenticatedRemoteProxyActivation,
    ) -> Result<RemoteProxyActivationDispatchResult, AppError>;
}

/// Durable nonce-replay protection. `consume_nonce` must be one atomic
/// insert-if-absent operation keyed by `(certificate_sha256, nonce)` and must
/// reject duplicates. Expired rows may be pruned in the same transaction.
#[async_trait]
pub trait RemoteProxyActivationReplayPort: Send + Sync {
    /// Atomically claim a nonce until `expires_at_unix`. Returns `true` only
    /// for the first claimant and `false` for a replay.
    async fn consume_nonce(
        &self,
        certificate_sha256: &str,
        nonce: Uuid,
        expires_at_unix: i64,
        now_unix: i64,
    ) -> Result<bool, AppError>;
}

/// Activation authentication failures. Do not include MACs, keys, request
/// bodies or proxy configuration in these errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RemoteProxyActivationError {
    /// Request shape, transaction, audience or time window is invalid.
    #[error("remote proxy activation request rejected: {0}")]
    Invalid(&'static str),
    /// Request authentication failed.
    #[error("remote proxy activation authentication failed")]
    Authentication,
    /// Request nonce was already consumed.
    #[error("remote proxy activation request replay detected")]
    Replay,
    /// Persistent replay ledger unavailable.
    #[error("remote proxy activation replay ledger unavailable: {0}")]
    ReplayLedger(String),
}

/// Zeroizing host activation HMAC key material.
pub struct RemoteProxyActivationKeyMaterial {
    key_id: String,
    key: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for RemoteProxyActivationKeyMaterial {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationKeyMaterial")
            .field("key_id", &self.key_id)
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl RemoteProxyActivationKeyMaterial {
    /// Construct material from a provider-owned 256-bit key.
    pub fn new(key_id: impl Into<String>, key: [u8; 32]) -> Result<Self, AppError> {
        Self::from_zeroizing(key_id, Zeroizing::new(key))
    }

    /// Construct from an already-zeroizing buffer without creating an
    /// unprotected intermediate copy.
    pub fn from_zeroizing(
        key_id: impl Into<String>,
        key: Zeroizing<[u8; 32]>,
    ) -> Result<Self, AppError> {
        let key_id = key_id.into();
        validate_activation_key_id(&key_id)?;
        Ok(Self { key_id, key })
    }

    /// Opaque stable key identifier; never a path or secret.
    pub fn key_id(&self) -> &str { &self.key_id }

    /// Borrow the key only for the immediate HMAC operation.
    pub fn key_bytes(&self) -> &[u8; 32] { &self.key }
}

/// Protected host key lifecycle boundary. Implementations must return the
/// active key for signing and only return historical keys while their bounded
/// overlap period remains valid. Key bytes must be zeroized on drop.
pub trait RemoteProxyActivationKeyProviderPort: Send + Sync {
    /// Current key used for new outbound activation envelopes.
    fn current_key(&self) -> Result<RemoteProxyActivationKeyMaterial, AppError>;

    /// Resolve an exact key ID for inbound verification at `now_unix`.
    fn key_by_id(
        &self,
        key_id: &str,
        now_unix: i64,
    ) -> Result<RemoteProxyActivationKeyMaterial, AppError>;
}

struct StaticActivationKeyProvider {
    key_id: String,
    key: Zeroizing<[u8; 32]>,
}

impl RemoteProxyActivationKeyProviderPort for StaticActivationKeyProvider {
    fn current_key(&self) -> Result<RemoteProxyActivationKeyMaterial, AppError> {
        RemoteProxyActivationKeyMaterial::from_zeroizing(self.key_id.clone(), Zeroizing::new(*self.key))
    }

    fn key_by_id(&self, key_id: &str, _now_unix: i64) -> Result<RemoteProxyActivationKeyMaterial, AppError> {
        if key_id != self.key_id {
            return Err(AppError::Unauthenticated("activation key identifier is unavailable".into()));
        }
        self.current_key()
    }
}

/// Canonical serialized frame authenticated by HMAC. `key_id` is covered so
/// a wire envelope cannot switch verification keys without invalidating MAC.
#[derive(Serialize)]
struct SigningFrame<'a> {
    context: &'static str,
    key_id: &'a str,
    peer_spiffe_id: &'a str,
    peer_certificate_sha256: &'a str,
    request: &'a RemoteProxyActivationRequest,
}

/// Host-specific HMAC authenticator. Production construction must use a
/// protected [`RemoteProxyActivationKeyProviderPort`]; the fixed-key
/// constructor remains for isolated tests and compatibility only.
pub struct RemoteProxyActivationAuthenticator {
    key_provider: Arc<dyn RemoteProxyActivationKeyProviderPort>,
    max_ttl_secs: i64,
    clock_skew_secs: i64,
}

impl fmt::Debug for RemoteProxyActivationAuthenticator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationAuthenticator")
            .field("key_provider", &"[PROTECTED KEY PROVIDER]")
            .field("max_ttl_secs", &self.max_ttl_secs)
            .field("clock_skew_secs", &self.clock_skew_secs)
            .finish_non_exhaustive()
    }
}

impl RemoteProxyActivationAuthenticator {
    /// Construct with a fixed host-specific 256-bit HMAC key. This constructor
    /// is intended for tests; production must call [`with_key_provider`].
    pub fn new(
        key: [u8; 32],
        max_ttl_secs: i64,
        clock_skew_secs: i64,
    ) -> Result<Self, AppError> {
        let key = Zeroizing::new(key);
        let provider = StaticActivationKeyProvider {
            key_id: STATIC_TEST_KEY_ID.to_owned(),
            key,
        };
        Self::with_key_provider(Arc::new(provider), max_ttl_secs, clock_skew_secs)
    }

    /// Construct with a host-protected, rotatable key provider.
    pub fn with_key_provider(
        key_provider: Arc<dyn RemoteProxyActivationKeyProviderPort>,
        max_ttl_secs: i64,
        clock_skew_secs: i64,
    ) -> Result<Self, AppError> {
        if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&max_ttl_secs) {
            return Err(AppError::validation("activation authenticator max TTL must be between 5 and 120 seconds"));
        }
        if !(0..=MAX_CLOCK_SKEW_SECS).contains(&clock_skew_secs) {
            return Err(AppError::validation("activation authenticator clock skew must be between 0 and 30 seconds"));
        }
        Ok(Self { key_provider, max_ttl_secs, clock_skew_secs })
    }

    /// Sign a request for the exact peer certificate and SPIFFE identity which
    /// the receiver will observe on its verified mTLS connection. The key ID
    /// is included in the signed canonical frame.
    pub fn sign(
        &self,
        request: RemoteProxyActivationRequest,
        peer: &RemoteProxyVerifiedPeer,
    ) -> Result<RemoteProxyActivationEnvelope, AppError> {
        self.validate_peer_audience(&request, peer)?;
        request.validate_shape()?;
        let ttl = request.expires_at_unix - request.issued_at_unix;
        if ttl > self.max_ttl_secs {
            return Err(AppError::validation("activation request TTL exceeds authenticator policy"));
        }
        let key = self.key_provider.current_key()?;
        let frame = SigningFrame {
            context: MAC_CONTEXT,
            key_id: key.key_id(),
            peer_spiffe_id: peer.spiffe_id(),
            peer_certificate_sha256: peer.certificate_sha256(),
            request: &request,
        };
        let bytes = serde_json::to_vec(&frame)
            .map_err(|error| AppError::internal(format!("serialize remote proxy activation frame: {error}")))?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key.key_bytes())
            .map_err(|_| AppError::internal("invalid remote proxy activation HMAC key"))?;
        mac.update(&bytes);
        let mac_sha256 = hex::encode(mac.finalize().into_bytes());
        Ok(RemoteProxyActivationEnvelope { key_id: key.key_id().to_owned(), request, mac_sha256 })
    }

    /// Verify a received request and atomically consume its nonce. `now_unix`
    /// is supplied by the server clock so tests can exercise boundary cases.
    /// The `peer` must come from the mTLS acceptor, not from request JSON.
    pub async fn authenticate_and_claim(
        &self,
        envelope: RemoteProxyActivationEnvelope,
        peer: RemoteProxyVerifiedPeer,
        replay: &dyn RemoteProxyActivationReplayPort,
        now_unix: i64,
    ) -> Result<AuthenticatedRemoteProxyActivation, RemoteProxyActivationError> {
        envelope.request.validate_shape()
            .map_err(|_| RemoteProxyActivationError::Invalid("request shape or transaction"))?;
        validate_activation_key_id(&envelope.key_id)
            .map_err(|_| RemoteProxyActivationError::Authentication)?;
        self.validate_peer_audience(&envelope.request, &peer)
            .map_err(|_| RemoteProxyActivationError::Invalid("peer audience"))?;
        let ttl = envelope.request.expires_at_unix - envelope.request.issued_at_unix;
        // Clock skew is tolerated only for a sender timestamp slightly ahead
        // of the receiver. Expiry itself is strict.
        if ttl > self.max_ttl_secs
            || now_unix < envelope.request.issued_at_unix.saturating_sub(self.clock_skew_secs)
            || now_unix >= envelope.request.expires_at_unix
        {
            return Err(RemoteProxyActivationError::Invalid("request expired or outside the allowed clock window"));
        }
        if envelope.mac_sha256.len() != 64
            || !envelope.mac_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(RemoteProxyActivationError::Authentication);
        }
        let key = self.key_provider.key_by_id(&envelope.key_id, now_unix)
            .map_err(|_| RemoteProxyActivationError::Authentication)?;
        let frame = SigningFrame {
            context: MAC_CONTEXT,
            key_id: &envelope.key_id,
            peer_spiffe_id: peer.spiffe_id(),
            peer_certificate_sha256: peer.certificate_sha256(),
            request: &envelope.request,
        };
        let bytes = serde_json::to_vec(&frame)
            .map_err(|_| RemoteProxyActivationError::Invalid("request serialization"))?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key.key_bytes())
            .map_err(|_| RemoteProxyActivationError::Authentication)?;
        mac.update(&bytes);
        let decoded = hex::decode(&envelope.mac_sha256)
            .map_err(|_| RemoteProxyActivationError::Authentication)?;
        mac.verify_slice(&decoded)
            .map_err(|_| RemoteProxyActivationError::Authentication)?;

        let claimed = replay.consume_nonce(
            peer.certificate_sha256(),
            envelope.request.nonce,
            envelope.request.expires_at_unix,
            now_unix,
        ).await.map_err(|error| RemoteProxyActivationError::ReplayLedger(error.to_string()))?;
        if !claimed {
            return Err(RemoteProxyActivationError::Replay);
        }
        Ok(AuthenticatedRemoteProxyActivation { request: envelope.request, peer })
    }

    fn validate_peer_audience(
        &self,
        request: &RemoteProxyActivationRequest,
        peer: &RemoteProxyVerifiedPeer,
    ) -> Result<(), AppError> {
        let expected = format!("spiffe://sovereign/proxy/{}", request.transaction.server_id());
        if peer.spiffe_id() != expected {
            return Err(AppError::validation("mTLS proxy peer identity does not match the target server"));
        }
        validate_sha256(peer.certificate_sha256(), "peer certificate")
    }
}

fn validate_activation_key_id(value: &str) -> Result<(), AppError> {
    if value.is_empty() || value.len() > 64
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(AppError::validation("activation key ID is invalid"));
    }
    Ok(())
}

/// Convenience boundary for a protocol service: verifies the envelope and
/// produces a dispatchable request only after durable replay protection.
pub async fn authenticate_remote_proxy_activation(
    authenticator: &RemoteProxyActivationAuthenticator,
    envelope: RemoteProxyActivationEnvelope,
    peer: RemoteProxyVerifiedPeer,
    replay: Arc<dyn RemoteProxyActivationReplayPort>,
    now_unix: i64,
) -> Result<AuthenticatedRemoteProxyActivation, RemoteProxyActivationError> {
    authenticator.authenticate_and_claim(envelope, peer, replay.as_ref(), now_unix).await
}

fn validate_sha256(value: &str, label: &str) -> Result<(), AppError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(AppError::validation(format!("remote proxy {label} digest must be lowercase SHA-256 hex")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryReplay(std::sync::Mutex<std::collections::HashSet<(String, Uuid)>>);

    #[async_trait]
    impl RemoteProxyActivationReplayPort for MemoryReplay {
        async fn consume_nonce(
            &self,
            certificate_sha256: &str,
            nonce: Uuid,
            _expires_at_unix: i64,
            _now_unix: i64,
        ) -> Result<bool, AppError> {
            let mut entries = self.0.lock().map_err(|_| AppError::internal("test replay mutex poisoned"))?;
            Ok(entries.insert((certificate_sha256.to_string(), nonce)))
        }
    }

    // Full transaction fixtures live beside the transaction contract's tests;
    // these protocol tests are completed in the storage adapter's integration
    // suite using a validated fixture builder.
    #[test]
    fn protocol_bounds_are_strict() {
        assert!(RemoteProxyActivationAuthenticator::new([7; 32], 4, 0).is_err());
        assert!(RemoteProxyActivationAuthenticator::new([7; 32], 121, 0).is_err());
        assert!(RemoteProxyActivationAuthenticator::new([7; 32], 30, 31).is_err());
        assert!(RemoteProxyActivationAuthenticator::new([7; 32], 30, 2).is_ok());
    }

    #[test]
    fn verified_peer_rejects_non_proxy_namespace_and_bad_fingerprint() {
        assert!(RemoteProxyVerifiedPeer::from_verified_mtls(
            "spiffe://sovereign/agent/123", "a".repeat(64)
        ).is_err());
        assert!(RemoteProxyVerifiedPeer::from_verified_mtls(
            "spiffe://sovereign/proxy/123", "A".repeat(64)
        ).is_err());
        assert!(RemoteProxyVerifiedPeer::from_verified_mtls(
            "spiffe://sovereign/proxy/123", "a".repeat(64)
        ).is_ok());
    }
}
