//! Durable, fenced state machine for a remote deployment saga.
//!
//! This is the control-plane record of intent and observed effects. A worker
//! command acknowledgement is evidence for one step, not permission to skip
//! the next state transition. Ambiguous effects are parked for inspection;
//! they are never blindly re-issued.

use serde::{Deserialize, Serialize};

use super::{
    AppId, AppRuntimeConfig, ByteSize, CpuQuota, DeploymentId, JobId, NetworkPolicy,
    PortPolicy, ServerId, Timestamp, UsernsMode, MIN_MEMORY_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum RemoteDeployPhase {
    IntentRecorded,
    ImageResolved,
    ImagePulled,
    ContainerCreated,
    ContainerStarted,
    HealthVerified,
    PromotionPrepared,
    Promoted,
    Committed,
    Compensating,
    Compensated,
    NeedsOperator,
}

impl std::fmt::Display for RemoteDeployPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl RemoteDeployPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IntentRecorded => "intent_recorded",
            Self::ImageResolved => "image_resolved",
            Self::ImagePulled => "image_pulled",
            Self::ContainerCreated => "container_created",
            Self::ContainerStarted => "container_started",
            Self::HealthVerified => "health_verified",
            Self::PromotionPrepared => "promotion_prepared",
            Self::Promoted => "promoted",
            Self::Committed => "committed",
            Self::Compensating => "compensating",
            Self::Compensated => "compensated",
            Self::NeedsOperator => "needs_operator",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::Compensated | Self::NeedsOperator)
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use RemoteDeployPhase::*;
        if self == next || self.is_terminal() {
            return false;
        }
        match self {
            IntentRecorded => matches!(next, ImageResolved | Compensating | NeedsOperator),
            ImageResolved => matches!(next, ImagePulled | Compensating | NeedsOperator),
            ImagePulled => matches!(next, ContainerCreated | Compensating | NeedsOperator),
            ContainerCreated => matches!(next, ContainerStarted | Compensating | NeedsOperator),
            ContainerStarted => matches!(next, HealthVerified | Compensating | NeedsOperator),
            // Remote traffic promotion is deliberately disabled until ProxyPort
            // supports a policy-validated remote upstream and returns a receipt
            // bound to that exact upstream. A numeric generation alone is not proof.
            HealthVerified => matches!(next, Compensating | NeedsOperator),
            PromotionPrepared => matches!(next, Compensating | NeedsOperator),
            // A legacy or partially migrated row claiming promotion is not
            // trusted; the only legal successor is an operator hold.
            Promoted => matches!(next, NeedsOperator),
            Compensating => matches!(next, Compensated | NeedsOperator),
            Committed | Compensated | NeedsOperator => false,
        }
    }
}


/// Secret-free, serializable snapshot of the app's runtime isolation policy.
/// Mounts and secret environment values are intentionally excluded: those
/// require separate recipient authorization/transfer protocols before remote
/// execution can accept them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RemoteDeployRuntimePolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_quota_nanos: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_max: Option<u32>,
    #[serde(default)]
    pub network: NetworkPolicy,
    #[serde(default)]
    pub ports: PortPolicy,
    #[serde(default)]
    pub userns: UsernsMode,
    #[serde(default)]
    pub read_only_root: bool,
}

impl RemoteDeployRuntimePolicy {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Convert the locally stored app policy to a remote-safe snapshot.
    /// Mounts are rejected rather than serialized as host paths.
    pub fn from_app_runtime_config(config: &AppRuntimeConfig) -> Result<Self, String> {
        if !config.mounts.is_empty() {
            return Err("remote deployment does not support host mounts without recipient authorization".into());
        }
        // Docker's current adapter can create an internal bridge for the
        // isolated policy, but it does not install/enforce the nftables rules
        // required by NetworkPolicy::Egress. Refuse to freeze an unenforced
        // policy into a remote deployment rather than silently granting broad
        // egress. A future schema/adapter capability can lift this gate only
        // after host firewall ownership and readback are implemented.
        if matches!(&config.network, NetworkPolicy::Egress { .. }) {
            return Err("remote deployment cannot apply egress allowlists until host firewall enforcement and readback are available".into());
        }
        let policy = Self {
            cpu_quota_nanos: config.cpu_quota.map(|quota| quota.as_nanos()),
            memory_max_bytes: config.memory_max.map(|memory| memory.as_bytes()),
            pids_max: config.pids_max,
            network: config.network.clone(),
            ports: config.ports.clone(),
            userns: config.userns,
            read_only_root: config.read_only_root,
        };
        let runtime_config = policy.to_app_runtime_config()?;
        runtime_config.validate("remote-deployment")?;
        Ok(policy)
    }

    /// Reconstruct the policy accepted by the runtime port. Bounds are
    /// repeated here because the JSON is agent input, not trusted DB state.
    pub fn to_app_runtime_config(&self) -> Result<AppRuntimeConfig, String> {
        if self.cpu_quota_nanos.is_some_and(|value| value <= 0 || value > 1_000_000_000_000) {
            return Err("remote deployment CPU quota must be between 1 nanocore and 1000 cores".into());
        }
        if self.memory_max_bytes.is_some_and(|value| value < MIN_MEMORY_BYTES || value > i64::MAX as u64) {
            return Err("remote deployment memory limit is outside the supported range".into());
        }
        if self.pids_max.is_some_and(|value| value == 0 || value > 1_048_576) {
            return Err("remote deployment PID limit is outside the supported range".into());
        }
        if let NetworkPolicy::Egress { allow } = &self.network {
            if allow.len() > 256 || allow.iter().any(|rule| {
                rule.cidr.is_empty() || rule.cidr.len() > 128
                    || rule.cidr.chars().any(char::is_control)
                    || rule.port == Some(0)
            }) {
                return Err("remote deployment egress policy is malformed or oversized".into());
            }
            return Err("remote deployment egress allowlists are unsupported until host firewall enforcement and readback are available".into());
        }
        if let PortPolicy::Allowlist(ports) = &self.ports {
            let mut unique = std::collections::BTreeSet::new();
            if ports.len() > 256 || ports.iter().any(|port| *port == 0 || !unique.insert(*port)) {
                return Err("remote deployment port allowlist is malformed or oversized".into());
            }
        }
        let config = AppRuntimeConfig {
            cpu_quota: self.cpu_quota_nanos.map(|value| CpuQuota(value as f64 / 1_000_000_000.0)),
            memory_max: self.memory_max_bytes.map(ByteSize),
            pids_max: self.pids_max,
            network: self.network.clone(),
            ports: self.ports.clone(),
            userns: self.userns,
            read_only_root: self.read_only_root,
            mounts: Vec::new(),
        };
        config.validate("remote-deployment")?;
        Ok(config)
    }
}

/// Versioned, secret-free deployment intent delivered to a worker. Runtime
/// secrets and host filesystem mounts are intentionally absent from this
/// schema until recipient-encrypted transfer and host-path authorization exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDeploySpec {
    pub schema_version: u16,
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub server_id: ServerId,
    /// Legacy schema-v1 job fence. Absent in schema v2; retained only so
    /// persisted v1 specifications remain byte-for-byte canonical.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub fencing_token: i64,
    /// Immutable deployment-lifecycle identity fence. Unlike a job fence,
    /// this value never changes when a job lease is reclaimed.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub deployment_fence: i64,
    pub image_ref: String,
    pub container_port: u16,
    pub health_path: String,
    pub health_timeout_seconds: u32,
    pub strategy: String,
    /// App runtime isolation/resource policy frozen into the schema-v3 digest.
    /// Omitted for old schema-v1/v2 rows, where the safe default is retained.
    #[serde(default, skip_serializing_if = "RemoteDeployRuntimePolicy::is_default")]
    pub runtime_policy: RemoteDeployRuntimePolicy,
}

impl RemoteDeploySpec {
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.schema_version, 1 | 2 | 3) {
            return Err("unsupported remote deployment schema version".into());
        }
        if self.app_id.is_nil() || self.deployment_id.is_nil() || self.server_id.is_nil() {
            return Err("remote deployment IDs must be non-nil".into());
        }
        match self.schema_version {
            // Schema v1 bound immutable runtime identity to a job-attempt fence.
            // Keep it readable for migration/recovery, but never create new v1 specs.
            1 if self.fencing_token >= 1 && self.deployment_fence == 0 && self.runtime_policy.is_default() => {}
            2 if self.fencing_token == 0 && self.deployment_fence >= 1 && self.runtime_policy.is_default() => {}
            3 if self.fencing_token == 0 && self.deployment_fence >= 1 => {}
            _ => return Err("remote deployment identity/policy fields do not match the specification schema".into()),
        }
        if self.image_ref.trim().is_empty() || self.image_ref.len() > 512
            || self.image_ref.chars().any(char::is_control)
        {
            return Err("image reference is invalid".into());
        }
        if self.container_port == 0 {
            return Err("container port must be between 1 and 65535".into());
        }
        if !self.health_path.starts_with('/') || self.health_path.len() > 1024
            || self.health_path.chars().any(char::is_control)
        {
            return Err("health path must be an absolute bounded path without control characters".into());
        }
        if !(1..=120).contains(&self.health_timeout_seconds) {
            return Err("health timeout must be between 1 and 120 seconds".into());
        }
        if self.strategy != "bluegreen" {
            return Err("remote deployment currently supports only bluegreen strategy".into());
        }
        self.runtime_policy.to_app_runtime_config()?;
        Ok(())
    }

    /// Stable runtime ownership identity used in labels and agent receipts.
    /// Schema v1 returns its legacy job fence; schema v2/v3 return the
    /// immutable deployment fence.
    pub fn deployment_fence_value(&self) -> i64 {
        if self.schema_version == 1 { self.fencing_token } else { self.deployment_fence }
    }

    pub fn canonical_json(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string(self).map_err(|e| format!("serialize remote deployment spec: {e}"))
    }

    pub fn sha256(&self) -> Result<String, String> {
        use sha2::Digest;
        Ok(hex::encode(sha2::Sha256::digest(self.canonical_json()?.as_bytes())))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct RemoteDeploymentSaga {
    pub deployment_id: DeploymentId,
    pub app_id: AppId,
    pub server_id: ServerId,
    pub generation: i64,
    /// Current job-owner fence; monotonically advances across attempts.
    pub fencing_token: i64,
    /// Immutable deployment identity fence, independent of job reclamation.
    pub deployment_fence: i64,
    pub phase: RemoteDeployPhase,
    /// SHA-256 of the canonical, secret-free deployment specification.
    pub spec_sha256: String,
    pub spec_json: String,
    pub requested_image_ref: String,
    pub pinned_image_ref: Option<String>,
    pub container_name: String,
    pub container_id: Option<String>,
    pub host_port: Option<i64>,
    pub health_evidence_json: Option<String>,
    pub proxy_generation: Option<i64>,
    /// A low-cardinality, non-sensitive reason code; never raw runtime output.
    pub failure_reason: Option<String>,
    /// Proof that compensation was observed, not merely requested.
    pub compensation_evidence_json: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone)]
pub struct NewRemoteDeploymentSaga {
    pub deployment_id: DeploymentId,
    pub app_id: AppId,
    pub server_id: ServerId,
    /// Initial job-owner fence for the saga.
    pub fencing_token: i64,
    /// Immutable deployment identity fence embedded in schema-v2/v3 spec.
    pub deployment_fence: i64,
    pub spec_sha256: String,
    /// Must contain no plaintext environment values, secret ciphertexts,
    /// filesystem paths, or opaque runtime credentials.
    pub spec_json: String,
    pub requested_image_ref: String,
    pub container_name: String,
}

#[derive(Debug, Clone)]
pub struct AdvanceRemoteDeploymentSaga {
    pub deployment_id: DeploymentId,
    pub expected_generation: i64,
    /// Must be >= the current fence. A new owner may advance it; a stale
    /// owner may never decrease it.
    pub fencing_token: i64,
    pub next_phase: RemoteDeployPhase,
    pub pinned_image_ref: Option<String>,
    pub container_id: Option<String>,
    pub host_port: Option<u16>,
    pub health_evidence: Option<serde_json::Value>,
    pub proxy_generation: Option<i64>,
    pub failure_reason: Option<String>,
    pub compensation_evidence: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct RemoteDeploymentSagaEvent {
    pub event_id: i64,
    pub deployment_id: DeploymentId,
    pub generation: i64,
    pub fencing_token: i64,
    pub from_phase: Option<RemoteDeployPhase>,
    pub to_phase: RemoteDeployPhase,
    pub evidence_sha256: Option<String>,
    pub occurred_at: Timestamp,
}

/// Immutable receipt proving one logical deployment step was acknowledged.
/// The first accepted command ID is retained; semantic identity is independent
/// of later job fencing epochs so a reclaimed job can reuse the exact receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct RemoteDeploymentStepReceipt {
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub step_key: String,
    pub server_id: ServerId,
    pub deployment_fence: i64,
    pub spec_sha256: String,
    pub kind: String,
    pub params_sha256: String,
    pub command_id: uuid::Uuid,
    pub job_id: JobId,
    pub job_fencing_token: i64,
    pub result_json: String,
    pub result_sha256: String,
    pub recorded_at: Timestamp,
}

#[derive(Debug, Clone)]
pub struct NewRemoteDeploymentStepReceipt {
    pub app_id: AppId,
    pub deployment_id: DeploymentId,
    pub step_key: String,
    pub server_id: ServerId,
    pub deployment_fence: i64,
    pub spec_sha256: String,
    pub kind: String,
    pub params_sha256: String,
    pub command_id: uuid::Uuid,
    pub job_id: JobId,
    pub job_fencing_token: i64,
    pub result: serde_json::Value,
}

/// Validate fields before a saga can be persisted. This deliberately rejects
/// secret-bearing or path-bearing payload fields at the boundary.
pub fn validate_new_saga(input: &NewRemoteDeploymentSaga) -> Result<(), String> {
    if input.deployment_id.is_nil() || input.app_id.is_nil() || input.server_id.is_nil() {
        return Err("remote deployment identifiers must be non-nil".into());
    }
    if input.fencing_token < 1 || input.deployment_fence < 1 {
        return Err("remote deployment job and identity fences must be positive".into());
    }
    if input.spec_json.len() > 32 * 1024 {
        return Err("remote deployment specification exceeds 32 KiB".into());
    }
    let spec: RemoteDeploySpec = serde_json::from_str(&input.spec_json)
        .map_err(|e| format!("remote deployment specification is invalid or has unknown fields: {e}"))?;
    spec.validate()?;
    if spec.schema_version != 3
        || spec.app_id != input.app_id || spec.deployment_id != input.deployment_id
        || spec.server_id != input.server_id || spec.deployment_fence != input.deployment_fence
        || spec.fencing_token != 0 || spec.image_ref != input.requested_image_ref
    {
        return Err("remote deployment specification identity does not match the immutable saga identity envelope".into());
    }
    if spec.canonical_json()? != input.spec_json {
        return Err("remote deployment specification is not canonically serialized".into());
    }
    let value = serde_json::to_value(&spec)
        .map_err(|e| format!("remote deployment specification cannot be represented as JSON: {e}"))?;
    let digest = input.spec_sha256.as_str();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Err("spec_sha256 must be 64 lowercase hexadecimal characters".into());
    }
    use sha2::Digest;
    let actual_digest = hex::encode(sha2::Sha256::digest(input.spec_json.as_bytes()));
    if actual_digest != input.spec_sha256 {
        return Err("spec_sha256 does not match the canonical specification bytes".into());
    }
    if input.requested_image_ref.trim().is_empty()
        || input.requested_image_ref.len() > 512
        || input.requested_image_ref.chars().any(char::is_control)
    {
        return Err("requested image reference is empty, oversized, or contains control characters".into());
    }
    let expected_name = sovereign_core_container_name(input.app_id, input.deployment_id);
    if input.container_name != expected_name {
        return Err("container name does not match the canonical app/deployment identity".into());
    }
    // The durable saga is intentionally secret-free. Secret delivery must use
    // a separate recipient-encrypted envelope and must never enter spec_json.
    if contains_secret_field(&value) {
        return Err("remote deployment specification contains a forbidden secret-bearing field".into());
    }
    Ok(())
}

fn is_zero_i64(value: &i64) -> bool { *value == 0 }

pub fn validate_new_step_receipt(input: &NewRemoteDeploymentStepReceipt) -> Result<String, String> {
    use super::agent_command::{agent_command_kind, validate_command_step_key};
    validate_command_step_key(&input.step_key).map_err(str::to_string)?;
    if input.app_id.is_nil() || input.deployment_id.is_nil() || input.server_id.is_nil() || input.job_id.is_nil()
        || input.command_id.is_nil() || input.deployment_fence < 1 || input.job_fencing_token < 1
    {
        return Err("remote deployment step receipt identities and fences must be valid".into());
    }
    let expected_kind = [
        agent_command_kind::DEPLOY_IMAGE_PULL,
        agent_command_kind::DEPLOY_CONTAINER_CREATE,
        agent_command_kind::DEPLOY_CONTAINER_START,
        agent_command_kind::DEPLOY_HEALTH_VERIFY,
    ];
    if !expected_kind.contains(&input.kind.as_str()) {
        return Err("remote deployment step receipt kind is unsupported".into());
    }
    if input.step_key != input.kind {
        return Err("remote deployment step key must equal its canonical operation kind".into());
    }
    for (name, digest) in [("spec_sha256", &input.spec_sha256), ("params_sha256", &input.params_sha256)] {
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err(format!("{name} must be 64 lowercase hexadecimal characters"));
        }
    }
    let object = input.result.as_object().ok_or("remote deployment step result must be a JSON object")?;
    let app_id = input.app_id.to_string();
    let deployment_id = input.deployment_id.to_string();
    let server_id = input.server_id.to_string();
    if object.get("receipt_schema_version").and_then(serde_json::Value::as_u64) != Some(1)
        || object.get("step").and_then(serde_json::Value::as_str) != Some(input.kind.as_str())
        || object.get("app_id").and_then(serde_json::Value::as_str) != Some(app_id.as_str())
        || object.get("deployment_id").and_then(serde_json::Value::as_str) != Some(deployment_id.as_str())
        || object.get("server_id").and_then(serde_json::Value::as_str) != Some(server_id.as_str())
        || object.get("deployment_fence").and_then(serde_json::Value::as_i64) != Some(input.deployment_fence)
        || object.get("spec_sha256").and_then(serde_json::Value::as_str) != Some(input.spec_sha256.as_str())
    {
        return Err("remote deployment step result does not match its immutable receipt identity".into());
    }
    let result_json = serde_json::to_string(&input.result)
        .map_err(|error| format!("serialize remote deployment step result: {error}"))?;
    if result_json.len() > 1024 * 1024 {
        return Err("remote deployment step result exceeds 1 MiB".into());
    }
    if contains_secret_field(&input.result) {
        return Err("remote deployment step result contains a forbidden secret-bearing field".into());
    }
    Ok(result_json)
}

fn contains_secret_field(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase();
            ["secret", "password", "token", "private_key", "env", "mount", "bind", "volume", "ciphertext"]
                .iter().any(|needle| key.contains(needle)) || contains_secret_field(value)
        }),
        serde_json::Value::Array(items) => items.iter().any(contains_secret_field),
        _ => false,
    }
}

fn sovereign_core_container_name(app_id: AppId, deployment_id: DeploymentId) -> String {
    crate::ports::container_name(app_id, deployment_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn new_saga() -> NewRemoteDeploymentSaga {
        let app_id = AppId::generate();
        let deployment_id = DeploymentId::generate();
        let server_id = ServerId::generate();
        let spec = RemoteDeploySpec {
            schema_version: 3, app_id, deployment_id, server_id, fencing_token: 0, deployment_fence: 1,
            image_ref: "registry.example/app:v1".into(), container_port: 8080,
            health_path: "/health".into(), health_timeout_seconds: 30, strategy: "bluegreen".into(),
            runtime_policy: RemoteDeployRuntimePolicy::default(),
        };
        let spec_json = spec.canonical_json().unwrap();
        let spec_sha256 = spec.sha256().unwrap();
        NewRemoteDeploymentSaga {
            deployment_id, app_id, server_id, fencing_token: 1, deployment_fence: 1, spec_sha256, spec_json,
            requested_image_ref: "registry.example/app:v1".into(),
            container_name: sovereign_core_container_name(app_id, deployment_id),
        }
    }

    #[test]
    fn saga_accepts_secret_free_canonical_spec() {
        assert!(validate_new_saga(&new_saga()).is_ok());
    }

    #[test]
    fn saga_rejects_secret_bearing_spec() {
        let mut input = new_saga();
        let mut value: serde_json::Value = serde_json::from_str(&input.spec_json).unwrap();
        value["env"] = serde_json::json!({"API_KEY":"do-not-store"});
        input.spec_json = serde_json::to_string(&value).unwrap();
        use sha2::Digest;
        input.spec_sha256 = hex::encode(sha2::Sha256::digest(input.spec_json.as_bytes()));
        assert!(validate_new_saga(&input).unwrap_err().contains("unknown fields"));
    }

    #[test]
    fn saga_rejects_noncanonical_container_name() {
        let mut input = new_saga();
        input.container_name = "arbitrary-container".into();
        assert!(validate_new_saga(&input).unwrap_err().contains("canonical"));
    }

    #[test]
    fn typed_spec_rejects_unsupported_strategy_and_invalid_probe_budget() {
        let app_id = AppId::generate();
        let spec = RemoteDeploySpec {
            schema_version: 3, app_id, deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(), fencing_token: 0, deployment_fence: 1,
            image_ref: "registry.example/app:v1".into(), container_port: 8080,
            health_path: "/health".into(), health_timeout_seconds: 30, strategy: "bluegreen".into(),
            runtime_policy: RemoteDeployRuntimePolicy::default(),
        };
        assert!(spec.validate().is_ok());
        let mut bad = spec.clone();
        bad.strategy = "recreate".into();
        assert!(bad.validate().unwrap_err().contains("bluegreen"));
        bad = spec;
        bad.health_timeout_seconds = 0;
        assert!(bad.validate().unwrap_err().contains("health timeout"));
    }

    #[test]
    fn runtime_policy_round_trips_resource_and_isolation_controls() {
        use super::{NetworkPolicy, PortPolicy, UsernsMode};
        let config = AppRuntimeConfig {
            cpu_quota: Some(CpuQuota(1.5)),
            memory_max: Some(ByteSize(512 * 1024 * 1024)),
            pids_max: Some(256),
            network: NetworkPolicy::Isolated,
            ports: PortPolicy::Allowlist(vec![8080, 8443]),
            userns: UsernsMode::Remap,
            read_only_root: true,
            mounts: Vec::new(),
        };
        let policy = RemoteDeployRuntimePolicy::from_app_runtime_config(&config).unwrap();
        let restored = policy.to_app_runtime_config().unwrap();
        assert_eq!(restored.cpu_quota.unwrap().as_nanos(), config.cpu_quota.unwrap().as_nanos());
        assert_eq!(restored.memory_max, config.memory_max);
        assert_eq!(restored.pids_max, config.pids_max);
        assert_eq!(restored.network, config.network);
        assert_eq!(restored.ports, config.ports);
        assert_eq!(restored.userns, config.userns);
        assert_eq!(restored.read_only_root, config.read_only_root);
        assert!(restored.mounts.is_empty());
    }

    #[test]
    fn runtime_policy_rejects_egress_until_firewall_enforcement_exists() {
        let mut config = AppRuntimeConfig::default();
        config.network = NetworkPolicy::Egress {
            allow: vec![super::super::EgressRule {
                cidr: "192.0.2.0/24".into(),
                port: Some(443),
            }],
        };
        let error = RemoteDeployRuntimePolicy::from_app_runtime_config(&config).unwrap_err();
        assert!(error.contains("firewall enforcement and readback"));

        let policy = RemoteDeployRuntimePolicy {
            network: config.network,
            ..Default::default()
        };
        let error = policy.to_app_runtime_config().unwrap_err();
        assert!(error.contains("firewall enforcement and readback"));
    }

    #[test]
    fn runtime_policy_rejects_unsafe_limits_and_host_mounts() {
        let mut policy = RemoteDeployRuntimePolicy::default();
        policy.memory_max_bytes = Some(u64::MAX);
        assert!(policy.to_app_runtime_config().unwrap_err().contains("memory limit"));
        policy = RemoteDeployRuntimePolicy::default();
        policy.pids_max = Some(0);
        assert!(policy.to_app_runtime_config().unwrap_err().contains("PID limit"));
        let with_mount = AppRuntimeConfig {
            mounts: vec![super::super::MountSpec::new("data", "/app/data", false)],
            ..AppRuntimeConfig::default()
        };
        assert!(RemoteDeployRuntimePolicy::from_app_runtime_config(&with_mount).unwrap_err().contains("mounts"));
    }

    #[test]
    fn schema_v2_remains_canonical_without_the_v3_runtime_policy_extension() {
        let app_id = AppId::generate();
        let spec = RemoteDeploySpec {
            schema_version: 2, app_id, deployment_id: DeploymentId::generate(), server_id: ServerId::generate(),
            fencing_token: 0, deployment_fence: 1, image_ref: "registry.example/app:v1".into(),
            container_port: 8080, health_path: "/health".into(), health_timeout_seconds: 30,
            strategy: "bluegreen".into(), runtime_policy: RemoteDeployRuntimePolicy::default(),
        };
        let json = spec.canonical_json().unwrap();
        assert!(!json.contains("runtime_policy"));
        let decoded: RemoteDeploySpec = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, spec);
    }

    #[test]
    fn phase_graph_allows_effect_progress_and_compensation_but_blocks_remote_promotion() {
        use RemoteDeployPhase::*;
        let safe_progress = [IntentRecorded, ImageResolved, ImagePulled, ContainerCreated,
            ContainerStarted, HealthVerified];
        for pair in safe_progress.windows(2) {
            assert!(pair[0].can_transition_to(pair[1]), "{:?} -> {:?}", pair[0], pair[1]);
        }
        // The current ProxyPort has no authenticated remote-upstream receipt.
        // Do not let a health result alone promote a remote workload.
        assert!(!HealthVerified.can_transition_to(PromotionPrepared));
        assert!(!PromotionPrepared.can_transition_to(Promoted));
        assert!(!Promoted.can_transition_to(Committed));
        assert!(ContainerStarted.can_transition_to(Compensating));
        assert!(Compensating.can_transition_to(Compensated));
        assert!(Compensating.can_transition_to(NeedsOperator));
        assert!(!Committed.can_transition_to(Compensating));
    }

    #[test]
    fn phase_graph_rejects_skips_and_terminal_reentry() {
        use RemoteDeployPhase::*;
        assert!(!IntentRecorded.can_transition_to(ContainerStarted));
        assert!(!HealthVerified.can_transition_to(Committed));
        assert!(!Compensated.can_transition_to(IntentRecorded));
        assert!(!NeedsOperator.can_transition_to(Compensating));
    }

    #[test]
    fn spec_hash_contract_is_lowercase_hex() {
        let mut input = new_saga();
        input.spec_sha256 = "A".repeat(64);
        assert!(validate_new_saga(&input).is_err());
        let _ = Uuid::nil();
    }
}
