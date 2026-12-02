//! Fenced two-phase lifecycle for deployment-bound remote proxy routes.
//!
//! Candidate rendering is intentionally separate from activation. This port
//! defines the control-plane/host-adapter contract for prepare, commit,
//! independent active readback, and restoration. Implementations must persist
//! their prepared snapshot before acknowledging `Prepared`, serialize writers
//! across processes, and never infer a successful effect from a timeout.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    domain::{AppId, DeploymentId, ProxyEngine, ServerId, Timestamp},
    error::AppError,
};

use super::{RemoteRouteCandidate, RemoteRouteConfigFormat};

/// Immutable intent for one remote proxy route transaction.
///
/// `expected_previous_generation` is a compare-and-swap precondition. Zero
/// means that no Sovereign-managed generation is currently active; it does
/// not mean that the proxy's entire configuration is empty or operator-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyTransaction {
    pub schema_version: u16,
    pub operation_id: uuid::Uuid,
    pub engine: ProxyEngine,
    pub generation: u64,
    pub expected_previous_generation: u64,
    pub deployment_fence: i64,
    pub candidate: RemoteRouteCandidate,
}

impl RemoteProxyTransaction {
    /// Validate all identity, generation, format and candidate-content
    /// invariants before any adapter is allowed to touch its live config.
    pub fn validate(&self) -> Result<(), AppError> {
        if self.schema_version != 1 {
            return Err(AppError::validation("unsupported remote proxy transaction schema"));
        }
        if self.operation_id.is_nil() {
            return Err(AppError::validation("remote proxy operation_id must be non-nil"));
        }
        if self.deployment_fence < 1 {
            return Err(AppError::validation("remote proxy deployment fence must be positive"));
        }
        if self.generation == 0 || self.generation <= self.expected_previous_generation {
            return Err(AppError::validation(
                "remote proxy generation must be positive and greater than expected_previous_generation",
            ));
        }
        if self.generation > i64::MAX as u64 || self.expected_previous_generation > i64::MAX as u64 {
            return Err(AppError::validation("remote proxy generation exceeds the durable SQLite integer range"));
        }

        self.candidate.upstream.validate()?;
        let host = super::normalize_host(&self.candidate.host)?;
        if host != self.candidate.host
            || host.starts_with("*.")
            || !host.contains('.')
            || host.len() > 253
            || host.parse::<std::net::IpAddr>().is_ok()
        {
            return Err(AppError::validation(
                "remote proxy transaction host must be canonical, non-wildcard DNS",
            ));
        }
        if self.candidate.route_id != route_id_for_host(&host) {
            return Err(AppError::validation("remote proxy candidate route_id does not match its canonical host"));
        }
        validate_sha256(&self.candidate.client_key_sha256, "client key")?;
        validate_sha256(&self.candidate.config_sha256, "candidate config")?;

        match (self.engine, self.candidate.format) {
            (ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1) => {
                validate_caddy_candidate(&self.candidate)?;
            }
            (ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1) => {
                validate_nginx_candidate(&self.candidate)?;
            }
            _ => return Err(AppError::validation(
                "remote proxy candidate format does not match the selected proxy engine",
            )),
        }

        let expected_digest = candidate_digest(&self.candidate)?;
        if expected_digest != self.candidate.config_sha256 {
            return Err(AppError::validation(
                "remote proxy candidate digest does not match its canonical identity and configuration",
            ));
        }
        Ok(())
    }

    /// Canonical digest of the complete transaction identity. This is an
    /// idempotency key input, not an authentication signature.
    pub fn request_sha256(&self) -> Result<String, AppError> {
        self.validate()?;
        let encoded = serde_json::to_vec(self)
            .map_err(|error| AppError::internal(format!("serialize remote proxy transaction: {error}")))?;
        Ok(hex::encode(Sha256::digest(encoded)))
    }

    pub fn server_id(&self) -> ServerId { self.candidate.upstream.server_id }
    pub fn app_id(&self) -> AppId { self.candidate.upstream.app_id }
    pub fn deployment_id(&self) -> DeploymentId { self.candidate.upstream.deployment_id }
    pub fn host(&self) -> &str { &self.candidate.host }
}

/// Host-side transaction lifecycle. `NeedsOperator` is terminal until an
/// explicit inspection/recovery operation resolves the unknown effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteProxyReceiptPhase {
    Prepared,
    Committed,
    Restored,
    NeedsOperator,
}

// Transactions are persisted as JSON and must be rehydrated during recovery.
// Do not make RemoteUpstream or RemoteRouteCandidate generally deserializable:
// their construction is an authoritative control-plane operation. This
// private wire DTO is scoped to the persisted transaction and immediately
// runs the same validation before the value escapes storage.
impl<'de> Deserialize<'de> for RemoteProxyTransaction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct UpstreamWire {
            app_id: AppId,
            deployment_id: DeploymentId,
            server_id: ServerId,
            address: std::net::IpAddr,
            port: u16,
            tls_server_name: String,
            identity_generation: u64,
            trust_bundle_sha256: String,
            client_certificate_sha256: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct CandidateWire {
            format: RemoteRouteConfigFormat,
            host: String,
            upstream: UpstreamWire,
            route_id: String,
            client_key_sha256: String,
            config_sha256: String,
            config: serde_json::Value,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TransactionWire {
            schema_version: u16,
            operation_id: uuid::Uuid,
            engine: ProxyEngine,
            generation: u64,
            expected_previous_generation: u64,
            deployment_fence: i64,
            candidate: CandidateWire,
        }

        let wire = TransactionWire::deserialize(deserializer)?;
        let candidate = wire.candidate;
        let upstream = candidate.upstream;
        let transaction = Self {
            schema_version: wire.schema_version,
            operation_id: wire.operation_id,
            engine: wire.engine,
            generation: wire.generation,
            expected_previous_generation: wire.expected_previous_generation,
            deployment_fence: wire.deployment_fence,
            candidate: RemoteRouteCandidate {
                format: candidate.format,
                host: candidate.host,
                upstream: super::RemoteUpstream {
                    app_id: upstream.app_id,
                    deployment_id: upstream.deployment_id,
                    server_id: upstream.server_id,
                    address: upstream.address,
                    port: upstream.port,
                    tls_server_name: upstream.tls_server_name,
                    identity_generation: upstream.identity_generation,
                    trust_bundle_sha256: upstream.trust_bundle_sha256,
                    client_certificate_sha256: upstream.client_certificate_sha256,
                },
                route_id: candidate.route_id,
                client_key_sha256: candidate.client_key_sha256,
                config_sha256: candidate.config_sha256,
                config: candidate.config,
            },
        };
        transaction.validate().map_err(serde::de::Error::custom)?;
        Ok(transaction)
    }
}

/// Evidence returned by the host adapter after a durable transaction step.
/// The receipt is identity-bound but is not self-authenticating; an outer
/// mTLS/session-authenticated transport must authenticate its origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyReceipt {
    pub schema_version: u16,
    pub operation_id: uuid::Uuid,
    pub operation_sha256: String,
    pub engine: ProxyEngine,
    pub server_id: ServerId,
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub deployment_fence: i64,
    pub host: String,
    pub generation: u64,
    pub expected_previous_generation: u64,
    pub candidate_sha256: String,
    pub phase: RemoteProxyReceiptPhase,
    /// Generation observed from the running proxy, not only from disk.
    pub observed_generation: u64,
    /// Digest identifying the route content currently observed for this host,
    /// when the selected engine can derive it independently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_candidate_sha256: Option<String>,
    /// Whether a Sovereign-managed route for this exact hostname existed in
    /// the prior active generation. This is distinct from unrelated operator
    /// routes elsewhere in the proxy configuration.
    pub previous_route_present: bool,
    /// Exact prior managed route digest. `None` is only valid when the route
    /// was absent before prepare; this makes rollback prove the old route (or
    /// its absence), not merely that the attempted candidate disappeared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_candidate_sha256: Option<String>,
    /// Digest of the exact prior host-proxy config snapshot retained for
    /// restoration. It is mandatory for every prepared operation.
    pub previous_config_sha256: String,
    /// Monotonic generation used to publish a restored snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_generation: Option<u64>,
    pub observed_at: Timestamp,
}

impl RemoteProxyReceipt {
    /// Validate the first durable acknowledgement. Later phases must be
    /// checked with `validate_transition_from_prepared` so their rollback
    /// snapshot cannot be substituted or detached from the prepare receipt.
    pub fn validate_for(&self, transaction: &RemoteProxyTransaction) -> Result<(), AppError> {
        self.validate_phase_for(transaction)?;
        if self.phase != RemoteProxyReceiptPhase::Prepared {
            return Err(AppError::validation(
                "non-prepare proxy receipts require validation against the durable prepared receipt",
            ));
        }
        Ok(())
    }

    fn validate_phase_for(&self, transaction: &RemoteProxyTransaction) -> Result<(), AppError> {
        transaction.validate()?;
        let request_sha256 = transaction.request_sha256()?;
        if self.schema_version != 1
            || self.operation_id != transaction.operation_id
            || self.operation_sha256 != request_sha256
            || self.engine != transaction.engine
            || self.server_id != transaction.server_id()
            || self.app_id != transaction.app_id()
            || self.deployment_id != transaction.deployment_id()
            || self.deployment_fence != transaction.deployment_fence
            || self.host != transaction.host()
            || self.generation != transaction.generation
            || self.expected_previous_generation != transaction.expected_previous_generation
            || self.candidate_sha256 != transaction.candidate.config_sha256
        {
            return Err(AppError::validation("remote proxy receipt does not match the immutable transaction identity"));
        }
        validate_sha256(&self.previous_config_sha256, "previous proxy config")?;
        match (self.previous_route_present, self.previous_candidate_sha256.as_deref()) {
            (true, Some(value)) => validate_sha256(value, "previous route")?,
            (false, None) => {},
            _ => return Err(AppError::validation(
                "previous route presence and previous route digest are inconsistent",
            )),
        }
        match self.phase {
            RemoteProxyReceiptPhase::Prepared => {
                if self.observed_generation != transaction.expected_previous_generation
                    || self.observed_candidate_sha256.as_deref() != self.previous_candidate_sha256.as_deref()
                    || self.restore_generation.is_some()
                {
                    return Err(AppError::validation(
                        "prepared receipt must prove the exact previous generation and route remain active",
                    ));
                }
            }
            RemoteProxyReceiptPhase::Committed => {
                if self.observed_generation != transaction.generation
                    || self.observed_candidate_sha256.as_deref() != Some(transaction.candidate.config_sha256.as_str())
                    || self.restore_generation.is_some()
                {
                    return Err(AppError::validation(
                        "committed receipt must prove the exact candidate is active at the requested generation",
                    ));
                }
            }
            RemoteProxyReceiptPhase::Restored => {
                let restore_generation = self.restore_generation.ok_or_else(|| {
                    AppError::validation("restored receipt is missing its restore_generation")
                })?;
                if restore_generation <= transaction.generation
                    || self.observed_generation != restore_generation
                    || self.observed_candidate_sha256.as_deref() != self.previous_candidate_sha256.as_deref()
                {
                    return Err(AppError::validation(
                        "restored receipt must prove the exact prior managed route (or its absence) at a newer generation",
                    ));
                }
            }
            RemoteProxyReceiptPhase::NeedsOperator => {
                if self.restore_generation.is_some() {
                    return Err(AppError::validation("operator-hold receipt cannot claim a restore generation"));
                }
            }
        }
        Ok(())
    }

    /// Require a later receipt to preserve the snapshot captured by the
    /// durable prepare acknowledgement. A host cannot silently substitute a
    /// different rollback point between prepare and commit/restore.
    pub fn validate_transition_from_prepared(
        &self,
        transaction: &RemoteProxyTransaction,
        prepared: &RemoteProxyReceipt,
    ) -> Result<(), AppError> {
        prepared.validate_for(transaction)?;
        self.validate_phase_for(transaction)?;
        if prepared.phase != RemoteProxyReceiptPhase::Prepared
            || !matches!(self.phase, RemoteProxyReceiptPhase::Committed | RemoteProxyReceiptPhase::Restored | RemoteProxyReceiptPhase::NeedsOperator)
            || self.previous_route_present != prepared.previous_route_present
            || self.previous_candidate_sha256 != prepared.previous_candidate_sha256
            || self.previous_config_sha256 != prepared.previous_config_sha256
        {
            return Err(AppError::validation(
                "remote proxy receipt does not preserve the durable prepared rollback snapshot",
            ));
        }
        Ok(())
    }
}

/// Engine-specific syntax preflight method. A preflight is not a prepare
/// receipt and cannot be used as evidence that a route is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteProxyPreflightMethod {
    /// The complete proposed Caddy JSON config was validated by the exact
    /// Caddy executable owning the adapter's loopback admin socket.
    CaddyValidateJsonV1,
    /// The generated Nginx mTLS snippet was validated in a standalone HTTP
    /// configuration by the configured Nginx executable.
    NginxTestHttpV1,
}

/// Evidence that an engine-specific candidate syntax check completed. The
/// active-config digest is diagnostic evidence only; this value does not
/// authorize commit, prove a route is active, or replace a durable prepare
/// receipt and worker readback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyCandidatePreflight {
    pub schema_version: u16,
    pub operation_id: uuid::Uuid,
    pub operation_sha256: String,
    pub engine: ProxyEngine,
    pub server_id: ServerId,
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub deployment_fence: i64,
    pub host: String,
    pub candidate_sha256: String,
    pub active_config_sha256: String,
    pub method: RemoteProxyPreflightMethod,
    pub validated_at: Timestamp,
}

impl RemoteProxyCandidatePreflight {
    /// Verify that this syntax-preflight result belongs to the exact immutable
    /// transaction supplied by the control plane.
    pub fn validate_for(&self, transaction: &RemoteProxyTransaction) -> Result<(), AppError> {
        let operation_sha256 = transaction.request_sha256()?;
        validate_sha256(&self.operation_sha256, "preflight operation")?;
        validate_sha256(&self.candidate_sha256, "preflight candidate")?;
        validate_sha256(&self.active_config_sha256, "preflight active config")?;
        let method_matches = matches!(
            (self.engine, self.method),
            (ProxyEngine::Caddy, RemoteProxyPreflightMethod::CaddyValidateJsonV1)
                | (ProxyEngine::Nginx, RemoteProxyPreflightMethod::NginxTestHttpV1)
        );
        if self.schema_version != 1
            || self.operation_id != transaction.operation_id
            || self.operation_sha256 != operation_sha256
            || self.engine != transaction.engine
            || self.server_id != transaction.server_id()
            || self.app_id != transaction.app_id()
            || self.deployment_id != transaction.deployment_id()
            || self.deployment_fence != transaction.deployment_fence
            || self.host != transaction.host()
            || self.candidate_sha256 != transaction.candidate.config_sha256
            || self.validated_at.as_secs() <= 0
            || !method_matches
        {
            return Err(AppError::validation(
                "remote proxy preflight evidence does not match the immutable transaction",
            ));
        }
        Ok(())
    }
}

/// Optional engine-level syntax preflight. Implementations must not mutate
/// live proxy state. Callers must still persist an exact rollback snapshot,
/// prepare a host operation, commit through a fenced journal, and verify an
/// independent active-worker readback before promoting traffic.
#[async_trait]
pub trait RemoteProxyCandidatePreflightPort: Send + Sync {
    fn engine(&self) -> ProxyEngine;

    async fn preflight_remote_candidate(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError>;
}

/// Independent observation of one hostname on a running proxy worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyReadback {
    pub engine: ProxyEngine,
    pub server_id: ServerId,
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub deployment_fence: i64,
    pub host: String,
    pub observed_generation: u64,
    pub route_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha256: Option<String>,
    pub observed_at: Timestamp,
}

impl RemoteProxyReadback {
    pub fn validate_committed(&self, transaction: &RemoteProxyTransaction) -> Result<(), AppError> {
        transaction.validate()?;
        if self.engine != transaction.engine
            || self.server_id != transaction.server_id()
            || self.app_id != transaction.app_id()
            || self.deployment_id != transaction.deployment_id()
            || self.deployment_fence != transaction.deployment_fence
            || self.host != transaction.host()
            || self.observed_generation != transaction.generation
            || !self.route_present
            || self.candidate_sha256.as_deref() != Some(transaction.candidate.config_sha256.as_str())
        {
            return Err(AppError::validation(
                "active proxy readback does not prove the exact route, engine, host and generation",
            ));
        }
        Ok(())
    }
}


/// Exact pre-mutation engine state captured under the engine's cross-process
/// mutation lock. Configuration bytes are zeroized on drop and are never
/// formatted for diagnostics. The snapshot is subsequently encrypted by the
/// host controller before its `Prepared` receipt is persisted.
pub struct RemoteProxyEngineSnapshot {
    pub config: Zeroizing<Vec<u8>>,
    pub config_sha256: String,
    pub active_generation: u64,
    pub previous_route_present: bool,
    pub previous_candidate_sha256: Option<String>,
}

impl std::fmt::Debug for RemoteProxyEngineSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RemoteProxyEngineSnapshot")
            .field("config", &"[REDACTED]")
            .field("config_sha256", &self.config_sha256)
            .field("active_generation", &self.active_generation)
            .field("previous_route_present", &self.previous_route_present)
            .field("previous_candidate_sha256", &self.previous_candidate_sha256)
            .finish()
    }
}

/// Minimal observation from the live engine. `candidate_sha256` is the
/// transaction's full candidate digest when the exact candidate is active;
/// for a restored prior route it is the canonical digest captured at prepare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProxyEngineObservation {
    pub active_generation: u64,
    pub route_present: bool,
    pub candidate_sha256: Option<String>,
}

/// Engine-specific live mutation boundary used by the durable host controller.
/// Implementations must hold their cross-process mutation lock across capture,
/// generation CAS, atomic publication/reload and independent worker readback.
/// `restore` must reject any config snapshot that does not match the previously
/// captured digest and must preserve unrelated/operator-owned state by refusing
/// restoration after an out-of-band configuration change.
#[async_trait]
pub trait RemoteProxyEnginePort: Send + Sync {
    fn engine(&self) -> ProxyEngine;

    async fn capture_remote_route_state(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineSnapshot, AppError>;

    async fn preflight_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError>;

    async fn commit_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError>;

    async fn readback_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError>;

    async fn restore_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
        previous_config_snapshot: &[u8],
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyEngineObservation, AppError>;
}

/// Operations a host-side proxy controller must implement. Before prepare,
/// the adapter must re-resolve the current host/deployment policy and verify
/// that the requested host identity generation is still authorized. It must
/// reopen CA, certificate and private-key files beneath its configured
/// identity root with no-follow/private-file checks, then recompute all three
/// material fingerprints (including `candidate.client_key_sha256`). The
/// prepare call must persist both candidate and exact previous state before
/// returning. Commit must be idempotent by operation ID and digest and may
/// only apply the durable prepared record. Restore must use a generation CAS
/// and verify the restored worker state before acknowledging.
#[async_trait]
pub trait RemoteProxyLifecyclePort: Send + Sync {
    fn engine(&self) -> ProxyEngine;

    async fn prepare_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyReceipt, AppError>;

    async fn commit_remote_route(
        &self,
        operation_id: uuid::Uuid,
        operation_sha256: &str,
    ) -> Result<RemoteProxyReceipt, AppError>;

    /// Read the durable operation journal without changing proxy state. A
    /// missing row may be returned only when the host can prove that no
    /// external mutation was dispatched for this operation; uncertain effects
    /// must return a `NeedsOperator` receipt rather than `None`.
    async fn inspect_remote_route_operation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<Option<RemoteProxyReceipt>, AppError>;

    async fn readback_remote_route(
        &self,
        server_id: ServerId,
        host: &str,
    ) -> Result<RemoteProxyReadback, AppError>;

    async fn restore_remote_route(
        &self,
        operation_id: uuid::Uuid,
        operation_sha256: &str,
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyReceipt, AppError>;
}

fn candidate_digest(candidate: &RemoteRouteCandidate) -> Result<String, AppError> {
    let envelope = serde_json::json!({
        "format": candidate.format,
        "host": &candidate.host,
        "upstream": &candidate.upstream,
        "client_key_sha256": &candidate.client_key_sha256,
        "config": &candidate.config,
    });
    let encoded = serde_json::to_vec(&envelope)
        .map_err(|error| AppError::internal(format!("serialize remote route candidate: {error}")))?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

fn route_id_for_host(host: &str) -> String {
    let mut route_id = String::with_capacity(host.len() + 6);
    route_id.push_str("route-");
    for character in host.chars() {
        if character.is_ascii_alphanumeric() || character == '-' {
            route_id.push(character);
        } else {
            route_id.push('_');
        }
    }
    route_id
}

fn validate_sha256(value: &str, label: &str) -> Result<(), AppError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(AppError::validation(format!("remote proxy {label} digest must be lowercase SHA-256 hex")));
    }
    Ok(())
}

fn validate_identity_material_path(
    value: &str,
    upstream: &super::RemoteUpstream,
    expected_filename: &str,
    label: &str,
) -> Result<(), AppError> {
    let path = std::path::Path::new(value);
    let generation = upstream.identity_generation.to_string();
    let server_id = upstream.server_id.to_string();
    let suffix_matches = path.file_name().and_then(std::ffi::OsStr::to_str) == Some(expected_filename)
        && path.parent().and_then(std::path::Path::file_name).and_then(std::ffi::OsStr::to_str) == Some(generation.as_str())
        && path.parent()
            .and_then(std::path::Path::parent)
            .and_then(std::path::Path::file_name)
            .and_then(std::ffi::OsStr::to_str) == Some(server_id.as_str());
    if !path.is_absolute()
        || value.split('/').any(|component| component == "." || component == "..")
        || path.components().any(|component| matches!(component, std::path::Component::ParentDir | std::path::Component::CurDir))
        || !suffix_matches
    {
        return Err(AppError::validation(format!(
            "remote proxy {label} path must be the {expected_filename} file under the exact server and identity-generation directory"
        )));
    }
    Ok(())
}

fn caddy_timeout_valid(value: Option<&str>) -> bool {
    value
        .and_then(|value| value.strip_suffix('s'))
        .and_then(|value| value.parse::<u32>().ok())
        .is_some_and(|seconds| (1..=120).contains(&seconds))
}

fn validate_caddy_candidate(candidate: &RemoteRouteCandidate) -> Result<(), AppError> {
    let config = &candidate.config;
    let exact_keys = |value: &serde_json::Value, keys: &[&str]| -> bool {
        value.as_object().is_some_and(|object| {
            object.len() == keys.len() && object.keys().all(|key| keys.contains(&key.as_str()))
        })
    };
    if !exact_keys(config, &["@id", "match", "handle", "terminal"])
        || config.get("@id").and_then(serde_json::Value::as_str) != Some(candidate.route_id.as_str())
        || config.pointer("/match/0/host/0").and_then(serde_json::Value::as_str) != Some(candidate.host.as_str())
        || config.pointer("/match").and_then(serde_json::Value::as_array).is_none_or(|items| items.len() != 1)
        || config.pointer("/match/0/host").and_then(serde_json::Value::as_array).is_none_or(|hosts| hosts.len() != 1)
        || !exact_keys(&config["match"][0], &["host"])
        || config.pointer("/handle").and_then(serde_json::Value::as_array).is_none_or(|items| items.len() != 1)
        || config.pointer("/handle/0/handler").and_then(serde_json::Value::as_str) != Some("reverse_proxy")
        || config.pointer("/handle/0/upstreams").and_then(serde_json::Value::as_array).is_none_or(|items| items.len() != 1)
        || config.pointer("/handle/0/upstreams/0/dial").and_then(serde_json::Value::as_str)
            != Some(candidate.upstream.socket_addr().to_string().as_str())
        || config.pointer("/handle/0/transport/network_proxy/from").and_then(serde_json::Value::as_str) != Some("none")
        || config.pointer("/handle/0/transport/tls/server_name").and_then(serde_json::Value::as_str)
            != Some(candidate.upstream.tls_server_name.as_str())
        || config.pointer("/handle/0/transport/tls/insecure_skip_verify").is_some()
        || config.get("terminal").and_then(serde_json::Value::as_bool) != Some(true)
        || !exact_keys(&config["handle"][0], &["handler", "upstreams", "transport"])
        || !exact_keys(&config["handle"][0]["upstreams"][0], &["dial"])
        || !exact_keys(&config["handle"][0]["transport"], &["protocol", "network_proxy", "dial_timeout", "read_timeout", "tls"])
        || config.pointer("/handle/0/transport/protocol").and_then(serde_json::Value::as_str) != Some("http")
        || config.pointer("/handle/0/transport/dial_timeout").and_then(serde_json::Value::as_str) != Some("5s")
        || config.pointer("/handle/0/transport/tls/handshake_timeout").and_then(serde_json::Value::as_str) != Some("5s")
        || !caddy_timeout_valid(config.pointer("/handle/0/transport/read_timeout").and_then(serde_json::Value::as_str))
        || !exact_keys(&config["handle"][0]["transport"]["network_proxy"], &["from"])
        || !exact_keys(&config["handle"][0]["transport"]["tls"], &["ca", "client_certificate_file", "client_certificate_key_file", "server_name", "handshake_timeout"])
        || !exact_keys(&config["handle"][0]["transport"]["tls"]["ca"], &["provider", "pem_files"])
        || config.pointer("/handle/0/transport/tls/ca/provider").and_then(serde_json::Value::as_str) != Some("file")
        || config.pointer("/handle/0/transport/tls/ca/pem_files").and_then(serde_json::Value::as_array).is_none_or(|items| items.len() != 1)
    {
        return Err(AppError::validation("Caddy remote candidate is not the exact constrained mTLS route shape"));
    }
    let ca_path = config.pointer("/handle/0/transport/tls/ca/pem_files/0").and_then(serde_json::Value::as_str);
    let cert_path = config.pointer("/handle/0/transport/tls/client_certificate_file").and_then(serde_json::Value::as_str);
    let key_path = config.pointer("/handle/0/transport/tls/client_certificate_key_file").and_then(serde_json::Value::as_str);
    for (label, path, filename) in [
        ("CA", ca_path, "ca.pem"),
        ("client certificate", cert_path, "client.crt"),
        ("client key", key_path, "client.key"),
    ] {
        let Some(path) = path else {
            return Err(AppError::validation(format!("Caddy remote candidate is missing its {label} file")));
        };
        validate_identity_material_path(path, &candidate.upstream, filename, label)?;
    }
    Ok(())
}

fn nginx_identity_path<'a>(line: &'a str, directive: &str) -> Result<&'a str, AppError> {
    line.strip_prefix(directive)
        .and_then(|value| value.strip_suffix(';'))
        .ok_or_else(|| AppError::validation("Nginx remote candidate identity path is malformed"))
}

fn validate_nginx_candidate(candidate: &RemoteRouteCandidate) -> Result<(), AppError> {
    let config = &candidate.config;
    if config.get("format").and_then(serde_json::Value::as_str) != Some("nginx_http_snippet_v1") {
        return Err(AppError::validation("Nginx remote candidate format marker is invalid"));
    }
    let text = config.get("text").and_then(serde_json::Value::as_str)
        .ok_or_else(|| AppError::validation("Nginx remote candidate is missing its rendered text"))?;
    if text.is_empty() || text.len() > 32 * 1024 || !text.is_ascii() || text.contains('\0') {
        return Err(AppError::validation("Nginx remote candidate text is empty, oversized or non-ASCII"));
    }
    let lines = text.lines().collect::<Vec<_>>();
    if lines.len() != 34 || lines[0] != "# Sovereign managed remote route; activated only through the fenced host controller." {
        return Err(AppError::validation("Nginx remote candidate does not match the bounded generated template"));
    }
    let upstream_name = lines[1]
        .strip_prefix("upstream ")
        .and_then(|value| value.strip_suffix(" {"))
        .ok_or_else(|| AppError::validation("Nginx remote candidate upstream block is malformed"))?;
    let valid_upstream_name = upstream_name.strip_prefix("sovereign_remote_")
        .is_some_and(|suffix| suffix.len() == 24 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    if !valid_upstream_name
        || lines[2] != format!("    server {};", candidate.upstream.socket_addr())
        || lines[3] != "    keepalive 32;"
        || lines[4] != "}"
        || lines[5] != ""
        || lines[6] != "server {"
        || lines[7] != "    listen 80;"
        || lines[8] != format!("    server_name {};", candidate.host)
        || lines[9] != ""
        || lines[10] != "    location / {"
        || lines[11] != format!("        proxy_pass https://{upstream_name};")
        || lines[12] != "        proxy_http_version 1.1;"
        || lines[13] != "        proxy_set_header Connection \"\";"
        || lines[14] != "        proxy_set_header Host $host;"
        || lines[15] != "        proxy_set_header X-Real-IP $remote_addr;"
        || lines[16] != "        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;"
        || lines[17] != "        proxy_set_header X-Forwarded-Proto $scheme;"
        || lines[18] != ""
        || lines[19] != "        proxy_ssl_server_name on;"
        || lines[20] != format!("        proxy_ssl_name {};", candidate.upstream.tls_server_name)
        || lines[21] != "        proxy_ssl_verify on;"
        || lines[22] != "        proxy_ssl_verify_depth 3;"
        || !lines[23].starts_with("        proxy_ssl_trusted_certificate ")
        || !lines[24].starts_with("        proxy_ssl_certificate ")
        || !lines[25].starts_with("        proxy_ssl_certificate_key ")
        || lines[26] != "        proxy_ssl_protocols TLSv1.2 TLSv1.3;"
        || lines[27] != "        proxy_ssl_session_reuse on;"
        || lines[28] != ""
        || lines[29] != "        proxy_connect_timeout 5s;"
        || !lines[30].starts_with("        proxy_read_timeout ")
        || !lines[31].starts_with("        proxy_send_timeout ")
        || lines[32] != "    }"
        || lines[33] != "}"
    {
        return Err(AppError::validation("Nginx remote candidate is not the exact generated mTLS template"));
    }
    let ca_path = nginx_identity_path(
        &lines[23],
        "        proxy_ssl_trusted_certificate ",
    )?;
    let cert_path = nginx_identity_path(
        &lines[24],
        "        proxy_ssl_certificate ",
    )?;
    let key_path = nginx_identity_path(
        &lines[25],
        "        proxy_ssl_certificate_key ",
    )?;
    for (path, filename) in [
        (ca_path, "ca.pem"),
        (cert_path, "client.crt"),
        (key_path, "client.key"),
    ] {
        if !path.starts_with('/')
            || !path.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
            || path.split('/').any(|part| part == "..")
        {
            return Err(AppError::validation("Nginx remote candidate identity path is unsafe"));
        }
        validate_identity_material_path(path, &candidate.upstream, filename, "Nginx TLS identity")?;
    }
    let upstream_identity = format!(
        "{}\0{}\0{}\0{}\0{}\0{}",
        candidate.host,
        candidate.upstream.socket_addr(),
        candidate.upstream.tls_server_name,
        ca_path,
        cert_path,
        key_path,
    );
    let expected_upstream_name = format!(
        "sovereign_remote_{}",
        &hex::encode(Sha256::digest(upstream_identity.as_bytes()))[..24],
    );
    if upstream_name != expected_upstream_name {
        return Err(AppError::validation(
            "Nginx upstream identifier is not derived from the exact host, upstream and mTLS identity paths",
        ));
    }
    let timeout_valid = |line: &str, directive: &str| -> bool {
        line.strip_prefix(directive)
            .and_then(|value| value.strip_suffix("s;"))
            .and_then(|value| value.parse::<u32>().ok())
            .is_some_and(|value| (1..=120).contains(&value))
    };
    if !timeout_valid(lines[30], "        proxy_read_timeout ")
        || !timeout_valid(lines[31], "        proxy_send_timeout ")
    {
        return Err(AppError::validation("Nginx remote candidate timeout or trailing content is invalid"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::{AppId, DeploymentId, ServerId}, ports::{RemoteRouteCandidate, RemoteRouteConfigFormat, RemoteUpstream}};

    fn candidate(format: RemoteRouteConfigFormat) -> RemoteRouteCandidate {
        let upstream = RemoteUpstream {
            app_id: AppId::generate(),
            deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(),
            address: "10.20.30.40".parse().unwrap(),
            port: 9443,
            tls_server_name: "agent-01.fleet.internal".into(),
            identity_generation: 7,
            trust_bundle_sha256: "a".repeat(64),
            client_certificate_sha256: "b".repeat(64),
        };
        let host = "app.example.com".to_string();
        let route_id = route_id_for_host(&host);
        let client_key_sha256 = "c".repeat(64);
        let identity_dir = format!(
            "/etc/sovereign/proxy/identities/{}/{}/",
            upstream.server_id,
            upstream.identity_generation,
        );
        let ca_path = format!("{identity_dir}ca.pem");
        let cert_path = format!("{identity_dir}client.crt");
        let key_path = format!("{identity_dir}client.key");
        let config = match format {
            RemoteRouteConfigFormat::CaddyJsonV1 => serde_json::json!({
                "@id": route_id.clone(),
                "match": [{"host": [host.clone()]}],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{"dial": "10.20.30.40:9443"}],
                    "transport": {
                        "protocol": "http",
                        "network_proxy": {"from": "none"},
                        "dial_timeout": "5s",
                        "read_timeout": "30s",
                        "tls": {
                            "ca": {"provider": "file", "pem_files": [ca_path]},
                            "client_certificate_file": cert_path,
                            "client_certificate_key_file": key_path,
                            "server_name": "agent-01.fleet.internal",
                            "handshake_timeout": "5s"
                        }
                    }
                }],
                "terminal": true
            }),
            RemoteRouteConfigFormat::NginxHttpSnippetV1 => {
                let ca_path = format!(
                    "/etc/sovereign/proxy/identities/{}/{}/ca.pem",
                    upstream.server_id,
                    upstream.identity_generation,
                );
                let cert_path = format!(
                    "/etc/sovereign/proxy/identities/{}/{}/client.crt",
                    upstream.server_id,
                    upstream.identity_generation,
                );
                let key_path = format!(
                    "/etc/sovereign/proxy/identities/{}/{}/client.key",
                    upstream.server_id,
                    upstream.identity_generation,
                );
                let identity = format!(
                    "{}\0{}\0{}\0{}\0{}\0{}",
                    host,
                    upstream.socket_addr(),
                    upstream.tls_server_name,
                    ca_path,
                    cert_path,
                    key_path,
                );
                let upstream_name = format!(
                    "sovereign_remote_{}",
                    &hex::encode(Sha256::digest(identity.as_bytes()))[..24],
                );
                let template = format!(r#"# Sovereign managed remote route; activated only through the fenced host controller.
upstream sovereign_remote_0123456789abcdef01234567 {{
    server 10.20.30.40:9443;
    keepalive 32;
}}

server {{
    listen 80;
    server_name app.example.com;

    location / {{
        proxy_pass https://sovereign_remote_0123456789abcdef01234567;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        proxy_ssl_server_name on;
        proxy_ssl_name agent-01.fleet.internal;
        proxy_ssl_verify on;
        proxy_ssl_verify_depth 3;
        proxy_ssl_trusted_certificate {ca_path};
        proxy_ssl_certificate {cert_path};
        proxy_ssl_certificate_key {key_path};
        proxy_ssl_protocols TLSv1.2 TLSv1.3;
        proxy_ssl_session_reuse on;

        proxy_connect_timeout 5s;
        proxy_read_timeout 30s;
        proxy_send_timeout 30s;
    }}
}}
"#);
                let rendered = template.replace(
                    "sovereign_remote_0123456789abcdef01234567",
                    &upstream_name,
                );
                serde_json::json!({
                    "format": "nginx_http_snippet_v1",
                    "text": rendered,
                })
            },
        };
        let mut result = RemoteRouteCandidate {
            format,
            host,
            upstream,
            route_id,
            client_key_sha256,
            config_sha256: String::new(),
            config,
        };
        result.config_sha256 = candidate_digest(&result).unwrap();
        result
    }

    fn transaction(engine: ProxyEngine, format: RemoteRouteConfigFormat) -> RemoteProxyTransaction {
        RemoteProxyTransaction {
            schema_version: 1,
            operation_id: uuid::Uuid::new_v4(),
            engine,
            generation: 9,
            expected_previous_generation: 8,
            deployment_fence: 12,
            candidate: candidate(format),
        }
    }

    #[test]
    fn candidate_preflight_evidence_is_bound_to_the_exact_transaction_and_engine() {
        let transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let result = RemoteProxyCandidatePreflight {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256().unwrap(),
            engine: ProxyEngine::Caddy,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            active_config_sha256: "a".repeat(64),
            method: RemoteProxyPreflightMethod::CaddyValidateJsonV1,
            validated_at: Timestamp::now(),
        };
        result.validate_for(&transaction).unwrap();

        let mut substituted = result.clone();
        substituted.host = "other.example.com".into();
        assert!(substituted.validate_for(&transaction).is_err());

        let mut wrong_engine = result;
        wrong_engine.method = RemoteProxyPreflightMethod::NginxTestHttpV1;
        assert!(wrong_engine.validate_for(&transaction).is_err());
    }

    #[test]
    fn valid_engine_specific_transactions_validate_and_hash_deterministically() {
        for (engine, format) in [
            (ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1),
            (ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1),
        ] {
            let transaction = transaction(engine, format);
            transaction.validate().unwrap();
            assert_eq!(transaction.request_sha256().unwrap(), transaction.request_sha256().unwrap());
        }
    }

    #[test]
    fn persisted_transaction_roundtrips_through_validating_private_wire_dto() {
        let original = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let encoded = serde_json::to_string(&original).unwrap();
        let decoded: RemoteProxyTransaction = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, original);

        let mut tampered = serde_json::to_value(&original).unwrap();
        tampered["candidate"]["upstream"]["port"] = serde_json::json!(2019);
        let error = serde_json::from_value::<RemoteProxyTransaction>(tampered).unwrap_err();
        assert!(error.to_string().contains("reserved"));
    }

    #[test]
    fn transaction_rejects_engine_downgrade_and_stale_generation() {
        let mut transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        transaction.engine = ProxyEngine::Nginx;
        assert!(transaction.validate().is_err());
        transaction.engine = ProxyEngine::Caddy;
        transaction.generation = transaction.expected_previous_generation;
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn transaction_rejects_tampered_candidate_digest_and_route_identity() {
        let mut transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        transaction.candidate.config_sha256 = "d".repeat(64);
        assert!(transaction.validate().is_err());
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        transaction.candidate.host = "other.example.com".into();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn caddy_candidate_rejects_plaintext_ambient_proxy_or_insecure_tls() {
        let mut transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        transaction.candidate.config["handle"][0]["transport"]["network_proxy"]["from"] = serde_json::json!("http://proxy.invalid");
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
        transaction.candidate.config["handle"][0]["transport"]["network_proxy"]["from"] = serde_json::json!("none");
        transaction.candidate.config["handle"][0]["transport"]["tls"]["insecure_skip_verify"] = serde_json::json!(true);
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn caddy_candidate_rejects_unbounded_or_noncanonical_timeouts() {
        let mut transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        transaction.candidate.config["handle"][0]["transport"]["read_timeout"] = serde_json::json!("121s");
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());

        transaction.candidate.config["handle"][0]["transport"]["read_timeout"] = serde_json::json!("30s; include /tmp/evil.conf");
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn nginx_candidate_rejects_identity_path_from_another_host_or_generation() {
        let mut transaction = transaction(ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1);
        let text = transaction.candidate.config["text"].as_str().unwrap().to_owned();
        let old_path = format!(
            "/etc/sovereign/proxy/identities/{}/{}/client.key",
            transaction.candidate.upstream.server_id,
            transaction.candidate.upstream.identity_generation,
        );
        let new_path = format!(
            "/etc/sovereign/proxy/identities/{}/1/client.key",
            uuid::Uuid::new_v4(),
        );
        let changed = text.replace(&old_path, &new_path);
        transaction.candidate.config["text"] = serde_json::json!(changed);
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn nginx_candidate_rejects_self_consistent_but_unbound_upstream_alias() {
        let mut transaction = transaction(ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1);
        let text = transaction.candidate.config["text"].as_str().unwrap().to_owned();
        let original_name = text
            .lines()
            .nth(1)
            .unwrap()
            .strip_prefix("upstream ")
            .unwrap()
            .strip_suffix(" {")
            .unwrap();
        let changed = text
            .replace(original_name, "sovereign_remote_ffffffffffffffffffffffff");
        transaction.candidate.config["text"] = serde_json::json!(changed);
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn caddy_candidate_rejects_identity_path_from_another_host_or_generation() {
        let mut transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        transaction.candidate.config["handle"][0]["transport"]["tls"]["client_certificate_key_file"] =
            serde_json::json!("/etc/sovereign/proxy/identities/other-host/1/client.key");
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn nginx_candidate_rejects_missing_verification_and_include_injection() {
        let mut transaction = transaction(ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1);
        transaction.candidate.config["text"] = serde_json::json!("# Sovereign remote route candidate; not active.\nserver_name app.example.com;\ninclude /tmp/attacker.conf;\nproxy_pass https://x;\nproxy_ssl_verify off;\n");
        transaction.candidate.config_sha256 = candidate_digest(&transaction.candidate).unwrap();
        assert!(transaction.validate().is_err());
    }

    #[test]
    fn restored_receipt_must_prove_the_exact_previous_route_and_preserve_snapshot() {
        let transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let base = RemoteProxyReceipt {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256().unwrap(),
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().into(),
            generation: transaction.generation,
            expected_previous_generation: transaction.expected_previous_generation,
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            phase: RemoteProxyReceiptPhase::Prepared,
            observed_generation: transaction.expected_previous_generation,
            observed_candidate_sha256: Some("f".repeat(64)),
            previous_route_present: true,
            previous_candidate_sha256: Some("f".repeat(64)),
            previous_config_sha256: "e".repeat(64),
            restore_generation: None,
            observed_at: Timestamp::now(),
        };
        base.validate_for(&transaction).unwrap();

        let mut restored = base.clone();
        restored.phase = RemoteProxyReceiptPhase::Restored;
        restored.restore_generation = Some(transaction.generation + 1);
        restored.observed_generation = transaction.generation + 1;
        restored.observed_candidate_sha256 = Some("f".repeat(64));
        restored.validate_transition_from_prepared(&transaction, &base).unwrap();

        let mut wrong_prior_route = restored.clone();
        wrong_prior_route.observed_candidate_sha256 = Some("a".repeat(64));
        assert!(wrong_prior_route.validate_transition_from_prepared(&transaction, &base).is_err());

        let mut substituted_snapshot = restored;
        substituted_snapshot.previous_config_sha256 = "b".repeat(64);
        assert!(substituted_snapshot.validate_transition_from_prepared(&transaction, &base).is_err());
    }

    #[test]
    fn restored_receipt_proves_absence_when_no_prior_managed_route_existed() {
        let transaction = transaction(ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1);
        let prepared = RemoteProxyReceipt {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256().unwrap(),
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().into(),
            generation: transaction.generation,
            expected_previous_generation: transaction.expected_previous_generation,
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            phase: RemoteProxyReceiptPhase::Prepared,
            observed_generation: transaction.expected_previous_generation,
            observed_candidate_sha256: None,
            previous_route_present: false,
            previous_candidate_sha256: None,
            previous_config_sha256: "d".repeat(64),
            restore_generation: None,
            observed_at: Timestamp::now(),
        };
        prepared.validate_for(&transaction).unwrap();
        let mut restored = prepared.clone();
        restored.phase = RemoteProxyReceiptPhase::Restored;
        restored.generation = transaction.generation;
        restored.restore_generation = Some(transaction.generation + 1);
        restored.observed_generation = transaction.generation + 1;
        restored.observed_candidate_sha256 = None;
        restored.validate_transition_from_prepared(&transaction, &prepared).unwrap();
    }

    #[test]
    fn readback_is_bound_to_the_exact_deployment_and_fence() {
        let transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let readback = RemoteProxyReadback {
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().into(),
            observed_generation: transaction.generation,
            route_present: true,
            candidate_sha256: Some(transaction.candidate.config_sha256.clone()),
            observed_at: Timestamp::now(),
        };
        readback.validate_committed(&transaction).unwrap();
        let mut stale = readback;
        stale.deployment_fence -= 1;
        assert!(stale.validate_committed(&transaction).is_err());
    }

    #[test]
    fn committed_receipt_must_prove_exact_generation_and_candidate() {
        let transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let receipt = RemoteProxyReceipt {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256().unwrap(),
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().into(),
            generation: transaction.generation,
            expected_previous_generation: transaction.expected_previous_generation,
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            phase: RemoteProxyReceiptPhase::Committed,
            observed_generation: transaction.generation,
            observed_candidate_sha256: Some(transaction.candidate.config_sha256.clone()),
            previous_route_present: true,
            previous_candidate_sha256: Some("f".repeat(64)),
            previous_config_sha256: "e".repeat(64),
            restore_generation: None,
            observed_at: Timestamp::now(),
        };
        assert!(receipt.validate_for(&transaction).is_err());
        let mut prepared = receipt.clone();
        prepared.phase = RemoteProxyReceiptPhase::Prepared;
        prepared.observed_generation = transaction.expected_previous_generation;
        prepared.observed_candidate_sha256 = Some("f".repeat(64));
        prepared.validate_for(&transaction).unwrap();
        receipt.validate_transition_from_prepared(&transaction, &prepared).unwrap();

        let mut stale = receipt.clone();
        stale.observed_generation -= 1;
        assert!(stale.validate_transition_from_prepared(&transaction, &prepared).is_err());
        let mut wrong_route = receipt;
        wrong_route.observed_candidate_sha256 = Some("f".repeat(64));
        assert!(wrong_route.validate_transition_from_prepared(&transaction, &prepared).is_err());
    }

    #[derive(Default)]
    struct ProtocolReplay(std::sync::Mutex<std::collections::HashSet<(String, uuid::Uuid)>>);

    #[async_trait::async_trait]
    impl crate::ports::RemoteProxyActivationReplayPort for ProtocolReplay {
        async fn consume_nonce(
            &self,
            certificate_sha256: &str,
            nonce: uuid::Uuid,
            _expires_at_unix: i64,
            _now_unix: i64,
        ) -> Result<bool, AppError> {
            let mut entries = self.0.lock()
                .map_err(|_| AppError::internal("protocol test replay mutex poisoned"))?;
            Ok(entries.insert((certificate_sha256.to_string(), nonce)))
        }
    }

    #[tokio::test]
    async fn activation_envelope_is_peer_bound_and_nonce_is_single_use() {
        use crate::ports::{
            RemoteProxyActivationAction, RemoteProxyActivationAuthenticator,
            RemoteProxyActivationError, RemoteProxyActivationRequest,
            RemoteProxyVerifiedPeer,
        };
        let transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let peer = RemoteProxyVerifiedPeer::from_verified_mtls(
            format!("spiffe://sovereign/proxy/{}", transaction.server_id()),
            "d".repeat(64),
        ).unwrap();
        let request = RemoteProxyActivationRequest::new(
            RemoteProxyActivationAction::Commit, transaction, 1_800_000_000, 30, None,
        ).unwrap();
        let authenticator = RemoteProxyActivationAuthenticator::new([0x5a; 32], 60, 0).unwrap();
        let envelope = authenticator.sign(request, &peer).unwrap();
        let replay = ProtocolReplay::default();
        let authenticated = authenticator.authenticate_and_claim(
            envelope.clone(), peer.clone(), &replay, 1_800_000_010,
        ).await.unwrap();
        assert_eq!(authenticated.peer(), &peer);
        assert_eq!(authenticated.request().action, RemoteProxyActivationAction::Commit);
        let second = authenticator.authenticate_and_claim(
            envelope, peer, &replay, 1_800_000_011,
        ).await.unwrap_err();
        assert_eq!(second, RemoteProxyActivationError::Replay);
    }

    #[tokio::test]
    async fn activation_envelope_rejects_mac_tampering_and_wrong_peer() {
        use crate::ports::{
            RemoteProxyActivationAction, RemoteProxyActivationAuthenticator,
            RemoteProxyActivationError, RemoteProxyActivationRequest,
            RemoteProxyVerifiedPeer,
        };
        let transaction = transaction(ProxyEngine::Nginx, RemoteRouteConfigFormat::NginxHttpSnippetV1);
        let peer = RemoteProxyVerifiedPeer::from_verified_mtls(
            format!("spiffe://sovereign/proxy/{}", transaction.server_id()),
            "e".repeat(64),
        ).unwrap();
        let request = RemoteProxyActivationRequest::new(
            RemoteProxyActivationAction::Prepare, transaction, 1_800_000_000, 30, None,
        ).unwrap();
        let authenticator = RemoteProxyActivationAuthenticator::new([0x6b; 32], 60, 0).unwrap();
        let envelope = authenticator.sign(request, &peer).unwrap();
        let replay = ProtocolReplay::default();

        let mut tampered = envelope.clone();
        tampered.request.action = RemoteProxyActivationAction::Restore;
        let error = authenticator.authenticate_and_claim(
            tampered, peer.clone(), &replay, 1_800_000_010,
        ).await.unwrap_err();
        assert_eq!(error, RemoteProxyActivationError::Authentication);

        let wrong_peer = RemoteProxyVerifiedPeer::from_verified_mtls(
            "spiffe://sovereign/proxy/00000000-0000-0000-0000-000000000001", "e".repeat(64),
        ).unwrap();
        let error = authenticator.authenticate_and_claim(
            envelope, wrong_peer, &replay, 1_800_000_010,
        ).await.unwrap_err();
        assert_eq!(error, RemoteProxyActivationError::Invalid("peer audience"));
    }

    #[tokio::test]
    async fn activation_envelope_rejects_expired_requests_before_nonce_claim() {
        use crate::ports::{
            RemoteProxyActivationAction, RemoteProxyActivationAuthenticator,
            RemoteProxyActivationError, RemoteProxyActivationRequest,
            RemoteProxyVerifiedPeer,
        };
        let transaction = transaction(ProxyEngine::Caddy, RemoteRouteConfigFormat::CaddyJsonV1);
        let peer = RemoteProxyVerifiedPeer::from_verified_mtls(
            format!("spiffe://sovereign/proxy/{}", transaction.server_id()),
            "f".repeat(64),
        ).unwrap();
        let request = RemoteProxyActivationRequest::new(
            RemoteProxyActivationAction::Readback, transaction, 1_800_000_000, 5, None,
        ).unwrap();
        let authenticator = RemoteProxyActivationAuthenticator::new([0x7c; 32], 60, 30).unwrap();
        let envelope = authenticator.sign(request, &peer).unwrap();
        let replay = ProtocolReplay::default();
        let error = authenticator.authenticate_and_claim(
            envelope, peer, &replay, 1_800_000_010,
        ).await.unwrap_err();
        assert_eq!(error, RemoteProxyActivationError::Invalid("request expired or outside the allowed clock window"));
        assert!(replay.0.lock().unwrap().is_empty());
    }



}


/// Durable local journal phase. `Intent` is committed before any remote or
/// proxy-side effect is dispatched; `Prepared` is committed only after the
/// exact rollback snapshot and staged candidate are durable on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum RemoteProxyJournalPhase {
    Intent,
    Prepared,
    Committed,
    Restored,
    NeedsOperator,
}

/// A fencing lease for one journal operation. The monotonically increasing
/// fence is persisted and must accompany every mutating journal transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteProxyJournalLease {
    pub operation_id: uuid::Uuid,
    pub owner_id: uuid::Uuid,
    pub fencing_token: i64,
    pub expires_at: Timestamp,
}

/// Durable journal projection returned by storage. JSON is decoded back into
/// typed transaction/receipt values so callers never trust stored JSON shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProxyJournalRecord {
    pub transaction: RemoteProxyTransaction,
    pub request_sha256: String,
    pub phase: RemoteProxyJournalPhase,
    pub prepared_receipt: Option<RemoteProxyReceipt>,
    pub latest_receipt: Option<RemoteProxyReceipt>,
    pub snapshot_id: Option<uuid::Uuid>,
    pub snapshot_sha256: Option<String>,
    pub lease: Option<RemoteProxyJournalLease>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Crash-recoverable journal port. Implementations must persist an `Intent`
/// before dispatching effects, preserve the immutable request digest and
/// prepared snapshot, fence concurrent host processes, and list every
/// non-terminal operation during restart recovery.
#[async_trait]
pub trait RemoteProxyJournalPort: Send + Sync {
    async fn begin_remote_proxy_operation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyJournalRecord, AppError>;

    async fn claim_remote_proxy_operation(
        &self,
        operation_id: uuid::Uuid,
        owner_id: uuid::Uuid,
        lease_seconds: u32,
    ) -> Result<RemoteProxyJournalRecord, AppError>;

    async fn persist_remote_proxy_prepared(
        &self,
        transaction: &RemoteProxyTransaction,
        receipt: &RemoteProxyReceipt,
        snapshot_id: uuid::Uuid,
        snapshot_sha256: &str,
        lease: &RemoteProxyJournalLease,
    ) -> Result<RemoteProxyJournalRecord, AppError>;

    async fn finish_remote_proxy_operation(
        &self,
        transaction: &RemoteProxyTransaction,
        receipt: &RemoteProxyReceipt,
        lease: &RemoteProxyJournalLease,
    ) -> Result<RemoteProxyJournalRecord, AppError>;

    async fn get_remote_proxy_operation(
        &self,
        operation_id: uuid::Uuid,
    ) -> Result<Option<RemoteProxyJournalRecord>, AppError>;

    async fn list_recoverable_remote_proxy_operations(
        &self,
        limit: u32,
    ) -> Result<Vec<RemoteProxyJournalRecord>, AppError>;
}
