//! Typed, bounded execution of the deliberately small P11 worker command set.
//!
//! The control plane is the authority for which command may be dispatched.
//! This module still validates every field and derives container names from
//! UUIDs; it never accepts arbitrary container IDs, paths, argv or shell text.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, future::Future, net::IpAddr, time::Duration};
use sovereign_core::{
    domain::{agent_command_kind, AppId, RemoteDeploySpec},
    ports::{
        ContainerLifecycleState, ContainerObservation, ContainerSpec, RuntimePort,
    },
};

const MAX_PARAMS_BYTES: usize = 16 * 1024;
const DEPLOY_INSPECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEPLOY_CREATE_TIMEOUT: Duration = Duration::from_secs(120);
const DEPLOY_START_TIMEOUT: Duration = Duration::from_secs(60);
const DEPLOY_IMAGE_PULL_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkloadRef {
    app_id: uuid::Uuid,
    deployment_id: uuid::Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopParams {
    app_id: uuid::Uuid,
    deployment_id: uuid::Uuid,
    #[serde(default = "default_stop_timeout")]
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteDeployContext {
    spec: RemoteDeploySpec,
    spec_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployImagePullParams {
    context: RemoteDeployContext,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployContainerParams {
    context: RemoteDeployContext,
    pinned_image_ref: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployHealthParams {
    context: RemoteDeployContext,
    pinned_image_ref: String,
}

const LABEL_MANAGED: &str = "io.sovereign.managed";
const LABEL_APP_ID: &str = "io.sovereign.app-id";
const LABEL_DEPLOYMENT_ID: &str = "io.sovereign.deployment-id";
const LABEL_SERVER_ID: &str = "io.sovereign.server-id";
const LABEL_LEGACY_FENCE: &str = "io.sovereign.fencing-token";
const LABEL_DEPLOYMENT_FENCE: &str = "io.sovereign.deployment-fence";
const LABEL_SPEC_SHA256: &str = "io.sovereign.spec-sha256";
const LABEL_IMAGE_REF: &str = "io.sovereign.image-ref";

fn default_stop_timeout() -> u64 { 30 }

/// Bound every runtime operation in the deploy worker. A timeout after a
/// mutating call is an ambiguous outcome; callers must inspect the exact
/// canonical workload identity before retrying rather than assuming failure.
async fn bounded_runtime<T, E, F>(
    operation: F,
    timeout: Duration,
    label: &'static str,
) -> Result<T>
where
    F: Future<Output = std::result::Result<T, E>>,
    E: std::fmt::Display,
{
    let result = tokio::time::timeout(timeout, operation)
        .await
        .map_err(|_| anyhow::anyhow!("{label} exceeded its bounded deadline"))?;
    result.map_err(|error| anyhow::anyhow!("{label}: {error}"))
}

fn params_value(command: &Value) -> Result<Value> {
    let raw = command
        .get("params_json")
        .and_then(Value::as_str)
        .context("agent command is missing params_json")?;
    if raw.len() > MAX_PARAMS_BYTES {
        bail!("agent command parameters exceed the 16 KiB limit");
    }
    serde_json::from_str(raw).context("agent command parameters are not valid JSON")
}

fn container_name(app_id: uuid::Uuid, deployment_id: uuid::Uuid) -> String {
    sovereign_core::ports::container_name(app_id, deployment_id)
}

fn validate_deploy_identity(command: &Value, context: &RemoteDeployContext) -> Result<()> {
    context.spec.validate()
        .map_err(|reason| anyhow::anyhow!("remote deployment spec is invalid: {reason}"))?;
    if context.spec.schema_version >= 3
        && !context.spec.runtime_policy.ports.is_port_allowed(context.spec.container_port)
    {
        bail!("deployment container port {} is not permitted by the app runtime port allowlist", context.spec.container_port);
    }
    let expected_digest = context.spec.sha256()
        .map_err(|reason| anyhow::anyhow!("remote deployment spec cannot be hashed: {reason}"))?;
    if context.spec_sha256 != expected_digest {
        bail!("remote deployment spec digest does not match its canonical specification");
    }
    let envelope_server = command.get("server_id").and_then(Value::as_str)
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .context("agent command is missing a valid server_id")?;
    let envelope_fence = command.get("fencing_token").and_then(Value::as_i64)
        .filter(|value| *value >= 1)
        .context("agent command is missing a valid positive job fencing token")?;
    let legacy_fence_matches = context.spec.schema_version == 1
        && envelope_fence == context.spec.fencing_token;
    let v2_identity_valid = matches!(context.spec.schema_version, 2 | 3)
        && context.spec.deployment_fence >= 1 && context.spec.fencing_token == 0;
    if envelope_server != context.spec.server_id.as_uuid()
        || !(legacy_fence_matches || v2_identity_valid)
    {
        bail!("remote deployment spec does not match its authenticated server and fence envelope");
    }
    Ok(())
}

fn validate_image_ref_input(image_ref: &str) -> Result<()> {
    if image_ref.is_empty() || image_ref.len() > 512
        || image_ref.chars().any(char::is_control)
        || image_ref.chars().any(char::is_whitespace)
    {
        bail!("deployment image reference is empty, oversized, or contains whitespace/control characters");
    }
    Ok(())
}

fn image_repository(image_ref: &str) -> Result<String> {
    validate_image_ref_input(image_ref)?;
    let without_digest = image_ref.split_once('@').map(|(repo, _)| repo).unwrap_or(image_ref);
    if without_digest.is_empty() || without_digest.contains('@') {
        bail!("deployment image repository is invalid");
    }
    let last_slash = without_digest.rfind('/');
    let last_colon = without_digest.rfind(':');
    let repository = match (last_slash, last_colon) {
        (Some(slash), Some(colon)) if colon > slash => &without_digest[..colon],
        (None, Some(colon)) => &without_digest[..colon],
        _ => without_digest,
    };
    if repository.is_empty() {
        bail!("deployment image repository is invalid");
    }
    Ok(repository.to_string())
}

fn require_pinned_image_ref(image_ref: &str) -> Result<String> {
    let (repository, digest) = image_ref
        .rsplit_once('@')
        .context("deployment image must be pinned to a repository-qualified sha256 digest")?;
    if repository.is_empty() || repository.contains('@') {
        bail!("deployment pinned image repository is invalid");
    }
    let _ = image_repository(image_ref)?;
    let parsed = sovereign_core::ports::ImageDigest::parse(digest)
        .map_err(|_| anyhow::anyhow!("deployment image digest is not a canonical sha256 digest"))?;
    if !image_ref.ends_with(parsed.as_str()) {
        bail!("deployment image digest is not canonical");
    }
    Ok(image_ref.to_string())
}

fn deployment_labels(context: &RemoteDeployContext, image_ref: &str) -> BTreeMap<String, String> {
    let spec = &context.spec;
    BTreeMap::from([
        (LABEL_MANAGED.to_string(), "true".to_string()),
        (LABEL_APP_ID.to_string(), spec.app_id.to_string()),
        (LABEL_DEPLOYMENT_ID.to_string(), spec.deployment_id.to_string()),
        (LABEL_SERVER_ID.to_string(), spec.server_id.to_string()),
        (if spec.schema_version == 1 { LABEL_LEGACY_FENCE } else { LABEL_DEPLOYMENT_FENCE }.to_string(),
            spec.deployment_fence_value().to_string()),
        (LABEL_SPEC_SHA256.to_string(), context.spec_sha256.clone()),
        (LABEL_IMAGE_REF.to_string(), image_ref.to_string()),
    ])
}

fn verify_deployment_container(
    observation: &ContainerObservation,
    context: &RemoteDeployContext,
    image_ref: &str,
) -> Result<u16> {
    let spec = &context.spec;
    let expected_name = container_name(spec.app_id.as_uuid(), spec.deployment_id.as_uuid());
    if observation.id.is_empty() || observation.id.len() > 256
        || observation.id.chars().any(char::is_control)
        || observation.name != expected_name
        || observation.image != image_ref
    {
        bail!("runtime container identity does not match the requested deployment");
    }
    let labels = deployment_labels(context, image_ref);
    if labels.iter().any(|(key, value)| observation.labels.get(key) != Some(value)) {
        bail!("runtime container ownership labels do not match the deployment fence");
    }
    if observation.host_port_bindings.len() != 1 {
        bail!("runtime container has unexpected or missing published ports");
    }
    let bindings = observation.host_port_bindings.get(&spec.container_port)
        .context("runtime container does not publish the requested TCP port")?;
    if bindings.len() != 1 {
        bail!("runtime container has multiple host bindings for the application port");
    }
    let binding = &bindings[0];
    let host_ip: IpAddr = binding.host_ip.parse()
        .context("runtime container host binding has an unknown address")?;
    if !host_ip.is_loopback() || binding.host_port == 0 {
        bail!("runtime container host binding is not a nonzero loopback endpoint");
    }
    Ok(binding.host_port)
}

async fn execute_deploy_image_pull(
    command: &Value,
    params: DeployImagePullParams,
    runtime: &dyn RuntimePort,
) -> Result<Value> {
    validate_deploy_identity(command, &params.context)?;
    let requested_ref = params.context.spec.image_ref.clone();
    validate_image_ref_input(&requested_ref)?;
    let requested_repository = image_repository(&requested_ref)?;
    let pinned = bounded_runtime(
        runtime.pull_image(&requested_ref),
        DEPLOY_IMAGE_PULL_TIMEOUT,
        "deployment image pull",
    ).await?;
    let pinned = require_pinned_image_ref(&pinned)?;
    if image_repository(&pinned)? != requested_repository {
        bail!("runtime resolved the deployment image to a different repository");
    }
    if requested_ref.contains('@') && requested_ref != pinned {
        bail!("runtime returned a different digest than the requested immutable image");
    }
    Ok(json!({
        "receipt_schema_version": 1,
        "step": agent_command_kind::DEPLOY_IMAGE_PULL,
        "app_id": params.context.spec.app_id,
        "deployment_id": params.context.spec.deployment_id,
        "server_id": params.context.spec.server_id,
        "deployment_fence": params.context.spec.deployment_fence_value(),
        "spec_sha256": params.context.spec_sha256,
        "requested_image_ref": requested_ref,
        "pinned_image_ref": pinned,
    }))
}

async fn execute_deploy_container_create(
    command: &Value,
    params: DeployContainerParams,
    runtime: &dyn RuntimePort,
) -> Result<Value> {
    validate_deploy_identity(command, &params.context)?;
    let image_ref = require_pinned_image_ref(&params.pinned_image_ref)?;
    let spec = params.context.spec.clone();
    let name = container_name(spec.app_id.as_uuid(), spec.deployment_id.as_uuid());
    if let Some(existing) = bounded_runtime(
        runtime.inspect_container(&name),
        DEPLOY_INSPECT_TIMEOUT,
        "inspect canonical deployment container before create",
    ).await? {
        let host_port = verify_deployment_container(&existing, &params.context, &image_ref)?;
        if !matches!(existing.state, ContainerLifecycleState::Created | ContainerLifecycleState::Running) {
            bail!("existing deployment container is not in a safely adoptable state");
        }
        return Ok(json!({
            "receipt_schema_version": 1,
            "step": agent_command_kind::DEPLOY_CONTAINER_CREATE,
            "app_id": spec.app_id,
            "deployment_id": spec.deployment_id,
            "server_id": spec.server_id,
            "deployment_fence": spec.deployment_fence_value(),
            "spec_sha256": params.context.spec_sha256,
            "container_id": existing.id,
            "container_name": name,
            "host_port": host_port,
            "state": if existing.state == ContainerLifecycleState::Running { "running" } else { "created" },
            "created": false,
            "adopted_existing": true,
            "image_ref": image_ref,
        }));
    }

    let container_spec = ContainerSpec {
        image: image_ref.clone(),
        name: name.clone(),
        port: spec.container_port,
        host_port: None,
        env: Vec::new(),
        mounts: Vec::new(),
        isolation: Some(spec.runtime_policy.to_app_runtime_config()
            .context("remote deployment runtime policy is invalid")?),
        app_id: Some(AppId::from(spec.app_id.as_uuid())),
        labels: deployment_labels(&params.context, &image_ref),
    };
    let created_id = bounded_runtime(
        runtime.create_container(container_spec),
        DEPLOY_CREATE_TIMEOUT,
        "runtime container create (outcome may be ambiguous; inspect before retry)",
    ).await?;
    if created_id.is_empty() || created_id.len() > 256 || created_id.chars().any(char::is_control) {
        bail!("runtime returned an invalid container identity after create");
    }
    let observed = bounded_runtime(
        runtime.inspect_container(&name),
        DEPLOY_INSPECT_TIMEOUT,
        "read back deployment container after create",
    ).await?.context("runtime did not return the just-created deployment container")?;
    if observed.id != created_id || observed.state != ContainerLifecycleState::Created {
        bail!("runtime create readback does not match the returned created container");
    }
    let host_port = verify_deployment_container(&observed, &params.context, &image_ref)?;
    Ok(json!({
        "receipt_schema_version": 1,
        "step": agent_command_kind::DEPLOY_CONTAINER_CREATE,
        "app_id": spec.app_id,
        "deployment_id": spec.deployment_id,
        "server_id": spec.server_id,
        "deployment_fence": spec.deployment_fence_value(),
        "spec_sha256": params.context.spec_sha256,
        "container_id": observed.id,
        "container_name": name,
        "host_port": host_port,
        "state": "created",
        "created": true,
        "adopted_existing": false,
        "image_ref": image_ref,
    }))
}

async fn execute_deploy_container_start(
    command: &Value,
    params: DeployContainerParams,
    runtime: &dyn RuntimePort,
) -> Result<Value> {
    validate_deploy_identity(command, &params.context)?;
    let image_ref = require_pinned_image_ref(&params.pinned_image_ref)?;
    let spec = params.context.spec.clone();
    let name = container_name(spec.app_id.as_uuid(), spec.deployment_id.as_uuid());
    let before = bounded_runtime(
        runtime.inspect_container(&name),
        DEPLOY_INSPECT_TIMEOUT,
        "inspect deployment container before start",
    ).await?.context("deployment container does not exist before start")?;
    let host_port = verify_deployment_container(&before, &params.context, &image_ref)?;
    if before.state == ContainerLifecycleState::Running {
        return Ok(json!({
            "receipt_schema_version": 1,
            "step": agent_command_kind::DEPLOY_CONTAINER_START,
            "app_id": spec.app_id,
            "deployment_id": spec.deployment_id,
            "server_id": spec.server_id,
            "deployment_fence": spec.deployment_fence_value(),
            "spec_sha256": params.context.spec_sha256,
            "container_id": before.id,
            "container_name": name,
            "host_port": host_port,
            "started": true,
            "already_running": true,
            "restart_count": before.restart_count,
        }));
    }
    if before.state != ContainerLifecycleState::Created {
        bail!("deployment container is not in the created state required for start");
    }
    bounded_runtime(
        runtime.start_container(&before.id),
        DEPLOY_START_TIMEOUT,
        "runtime container start (outcome may be ambiguous; inspect before retry)",
    ).await?;
    let after = bounded_runtime(
        runtime.inspect_container(&name),
        DEPLOY_INSPECT_TIMEOUT,
        "verify deployment container after start",
    ).await?.context("deployment container disappeared after start")?;
    let after_host_port = verify_deployment_container(&after, &params.context, &image_ref)?;
    if after.id != before.id || after.state != ContainerLifecycleState::Running
        || after_host_port != host_port || after.restart_count != before.restart_count
    {
        bail!("deployment container start readback does not match the exact pre-start identity");
    }
    Ok(json!({
        "receipt_schema_version": 1,
        "step": agent_command_kind::DEPLOY_CONTAINER_START,
        "app_id": spec.app_id,
        "deployment_id": spec.deployment_id,
        "server_id": spec.server_id,
        "deployment_fence": spec.deployment_fence_value(),
        "spec_sha256": params.context.spec_sha256,
        "container_id": after.id,
        "container_name": name,
        "host_port": after_host_port,
        "started": true,
        "already_running": false,
        "restart_count": after.restart_count,
    }))
}

async fn execute_deploy_health_verify(
    command: &Value,
    params: DeployHealthParams,
    runtime: &dyn RuntimePort,
) -> Result<Value> {
    validate_deploy_identity(command, &params.context)?;
    let image_ref = require_pinned_image_ref(&params.pinned_image_ref)?;
    let spec = params.context.spec.clone();
    let name = container_name(spec.app_id.as_uuid(), spec.deployment_id.as_uuid());
    let before = bounded_runtime(
        runtime.inspect_container(&name),
        DEPLOY_INSPECT_TIMEOUT,
        "inspect deployment container before health verification",
    ).await?.context("deployment container does not exist before health verification")?;
    let host_port = verify_deployment_container(&before, &params.context, &image_ref)?;
    if before.state != ContainerLifecycleState::Running {
        bail!("deployment container is not running before health verification");
    }
    let timeout = Duration::from_secs(spec.health_timeout_seconds as u64);
    let health = bounded_runtime(
        runtime.healthcheck(&before.id, spec.container_port, &spec.health_path, timeout),
        timeout,
        "deployment health probe",
    ).await?;
    if !health.ok || health.latency_ms > timeout.as_millis() as u64 {
        bail!("deployment health probe did not succeed within its bounded deadline");
    }
    let after = bounded_runtime(
        runtime.inspect_container(&name),
        DEPLOY_INSPECT_TIMEOUT,
        "verify deployment container after health probe",
    ).await?.context("deployment container disappeared after health probe")?;
    let after_host_port = verify_deployment_container(&after, &params.context, &image_ref)?;
    if after.id != before.id || after.state != ContainerLifecycleState::Running
        || after.restart_count != before.restart_count || after_host_port != host_port
    {
        bail!("deployment container changed identity or lifecycle during health verification");
    }
    Ok(json!({
        "receipt_schema_version": 1,
        "step": agent_command_kind::DEPLOY_HEALTH_VERIFY,
        "app_id": spec.app_id,
        "deployment_id": spec.deployment_id,
        "server_id": spec.server_id,
        "deployment_fence": spec.deployment_fence_value(),
        "container_id": after.id,
        "container_name": name,
        "host_port": host_port,
        "healthy": true,
        "health_path": spec.health_path,
        "latency_ms": health.latency_ms,
        "restart_count": after.restart_count,
        "image_ref": image_ref,
        "spec_sha256": params.context.spec_sha256,
    }))
}

/// Connect to the local Docker/Podman RuntimePort and execute one supported
/// command. Connection is made per command so a restarted runtime daemon can
/// recover without requiring an agent process restart.
#[tracing::instrument(skip(command))]
pub async fn execute_agent_command(command: &Value) -> Result<Option<Value>> {
    let runtime = crate::connect::connect_runtime()
        .await
        .context("cannot connect to the worker's configured Docker/Podman runtime")?;
    execute_with_runtime(command, runtime.as_ref()).await.map(Some)
}

/// Execute against an already-connected runtime. Kept separate for deterministic
/// unit tests and for future runtime adapters.
#[tracing::instrument(skip(command, runtime))]
async fn execute_with_runtime(command: &Value, runtime: &dyn RuntimePort) -> Result<Value> {
    let kind = command
        .get("kind")
        .and_then(Value::as_str)
        .context("agent command is missing kind")?;
    let params = params_value(command)?;

    match kind {
        sovereign_core::domain::job_kind::APP_DESCRIBE => {
            let reference: WorkloadRef = serde_json::from_value(params)
                .context("app.describe parameters do not match the supported schema")?;
            let name = container_name(reference.app_id, reference.deployment_id);
            let state = runtime
                .describe_service(&name)
                .await
                .with_context(|| format!("cannot inspect workload {name}"))?;
            Ok(json!({
                "container": name,
                "running": state.running,
                "started_at": state.started_at,
                "restart_count": state.restart_count,
                "health_path": state.health_path,
            }))
        }
        sovereign_core::domain::job_kind::LOG_FETCH => {
            // SECURITY: the legacy job ledger persists worker results before a
            // worker-side secret redaction boundary exists. Returning raw
            // runtime logs here would make secrets durable in central storage.
            // Keep this command fail-closed until logs.tail uses an explicit
            // redaction contract at the worker before acknowledgement.
            bail!("legacy log.fetch is disabled: worker-side secret redaction must run before the result enters the command/job ledger")
        }
        sovereign_core::domain::job_kind::APP_STOP => {
            let request: StopParams = serde_json::from_value(params)
                .context("app.stop parameters do not match the supported schema")?;
            if !(1..=300).contains(&request.timeout_seconds) {
                bail!("app.stop timeout_seconds must be between 1 and 300");
            }
            let name = container_name(request.app_id, request.deployment_id);
            let before = runtime
                .describe_service(&name)
                .await
                .with_context(|| format!("cannot inspect workload {name} before stop"))?;
            if before.running {
                runtime
                    .stop_container(&name, Duration::from_secs(request.timeout_seconds))
                    .await
                    .with_context(|| format!("cannot stop workload {name}"))?;
            }
            let after = runtime
                .describe_service(&name)
                .await
                .with_context(|| format!("cannot verify stopped workload {name}"))?;
            if after.running {
                bail!("runtime still reports workload {name} as running after stop");
            }
            Ok(json!({
                "container": name,
                "stopped": true,
                "already_stopped": !before.running,
                "verified_running": after.running,
            }))
        }
        agent_command_kind::DEPLOY_IMAGE_PULL => {
            let request: DeployImagePullParams = serde_json::from_value(params)
                .context("deploy.image_pull parameters do not match the supported schema")?;
            execute_deploy_image_pull(command, request, runtime).await
        }
        agent_command_kind::DEPLOY_CONTAINER_CREATE => {
            let request: DeployContainerParams = serde_json::from_value(params)
                .context("deploy.container_create parameters do not match the supported schema")?;
            execute_deploy_container_create(command, request, runtime).await
        }
        agent_command_kind::DEPLOY_CONTAINER_START => {
            let request: DeployContainerParams = serde_json::from_value(params)
                .context("deploy.container_start parameters do not match the supported schema")?;
            execute_deploy_container_start(command, request, runtime).await
        }
        agent_command_kind::DEPLOY_HEALTH_VERIFY => {
            let request: DeployHealthParams = serde_json::from_value(params)
                .context("deploy.health_verify parameters do not match the supported schema")?;
            execute_deploy_health_verify(command, request, runtime).await
        }
        _ => bail!("remote command kind is not enabled on this worker; no side effect was attempted"),
    }
}

#[cfg(test)]
fn truncate_utf8(value: &str, max_bytes: usize) -> (&str, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (&value[..end], true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures::stream;
    use serde_json::{json, Value};
    use sovereign_core::{
        domain::{AppId, DeploymentId, RemoteDeploySpec, ServerId},
        error::AppError,
        ports::{
            ContainerLifecycleState, ContainerObservation, ContainerSpec, ExecOptions, ExecResult,
            HealthResult, HostPortBinding, LogLine, LogOptions, LogStream, RuntimePort, ServiceState,
        },
    };
    use std::{collections::BTreeMap, sync::Mutex, time::Duration};

    #[derive(Default)]
    struct FakeRuntime {
        described: Mutex<Vec<String>>,
        stopped: Mutex<Vec<(String, u64)>>,
        logs: Mutex<Vec<(String, usize, bool)>>,
        service_state: Mutex<ServiceState>,
        pulls: Mutex<Vec<String>>,
        pull_result: Mutex<Option<String>>,
        creates: Mutex<Vec<String>>,
        created_specs: Mutex<Vec<ContainerSpec>>,
        starts: Mutex<Vec<String>>,
        health_checks: Mutex<Vec<(String, u16, String, u64)>>,
        health_result: Mutex<Option<HealthResult>>,
        observation: Mutex<Option<ContainerObservation>>,
    }

    #[async_trait]
    impl RuntimePort for FakeRuntime {
        async fn pull_image(&self, image: &str) -> std::result::Result<String, AppError> {
            self.pulls.lock().unwrap().push(image.to_string());
            Ok(self.pull_result.lock().unwrap().clone().unwrap_or_else(|| image.to_string()))
        }
        async fn create_container(&self, spec: ContainerSpec) -> std::result::Result<String, AppError> {
            self.creates.lock().unwrap().push(spec.name.clone());
            self.created_specs.lock().unwrap().push(spec.clone());
            let id = "runtime-container-0001".to_string();
            *self.observation.lock().unwrap() = Some(ContainerObservation {
                id: id.clone(),
                name: spec.name,
                image: spec.image,
                state: ContainerLifecycleState::Created,
                restart_count: 0,
                host_port_bindings: BTreeMap::from([(spec.port, vec![HostPortBinding {
                    host_ip: "127.0.0.1".to_string(), host_port: 49152,
                }])]),
                labels: spec.labels,
            });
            Ok(id)
        }
        async fn start_container(&self, id: &str) -> std::result::Result<(), AppError> {
            self.starts.lock().unwrap().push(id.to_string());
            let mut observation = self.observation.lock().unwrap();
            let current = observation.as_mut().ok_or_else(|| AppError::unsupported("no fake container"))?;
            if current.id != id {
                return Err(AppError::unsupported("fake container ID mismatch"));
            }
            current.state = ContainerLifecycleState::Running;
            Ok(())
        }
        async fn stop_container(&self, id: &str, timeout: Duration) -> std::result::Result<(), AppError> {
            self.stopped.lock().unwrap().push((id.to_string(), timeout.as_secs()));
            self.service_state.lock().unwrap().running = false;
            Ok(())
        }
        async fn remove_container(&self, _: &str) -> std::result::Result<(), AppError> { Err(AppError::unsupported("unused")) }
        async fn healthcheck(&self, id: &str, port: u16, path: &str, timeout: Duration) -> std::result::Result<HealthResult, AppError> {
            self.health_checks.lock().unwrap().push((id.to_string(), port, path.to_string(), timeout.as_secs()));
            Ok(self.health_result.lock().unwrap().clone().unwrap_or(HealthResult { ok: true, latency_ms: 12, error: None }))
        }
        async fn inspect_container(&self, name: &str) -> std::result::Result<Option<ContainerObservation>, AppError> {
            Ok(self.observation.lock().unwrap().as_ref().filter(|value| value.name == name).cloned())
        }
        async fn describe_service(&self, id: &str) -> std::result::Result<ServiceState, AppError> {
            self.described.lock().unwrap().push(id.to_string());
            Ok(self.service_state.lock().unwrap().clone())
        }
        async fn logs(&self, id: &str, opts: &LogOptions) -> std::result::Result<LogStream, AppError> {
            self.logs.lock().unwrap().push((id.to_string(), opts.tail, opts.follow));
            let values = vec![
                Ok(LogLine { ts: Some(1), stream: sovereign_core::ports::Stream::Stdout, line: "ready".into() }),
                Ok(LogLine { ts: Some(2), stream: sovereign_core::ports::Stream::Stderr, line: "error: failed".into() }),
                Ok(LogLine { ts: Some(3), stream: sovereign_core::ports::Stream::Stdout, line: "still ready".into() }),
            ];
            Ok(Box::pin(stream::iter(values)))
        }
        async fn exec(&self, _: &str, _: &[String], _: &ExecOptions) -> std::result::Result<ExecResult, AppError> { Err(AppError::unsupported("unused")) }
        async fn container_host_port(&self, _: &str, _: u16) -> std::result::Result<u16, AppError> { Err(AppError::unsupported("unused")) }
    }

    fn deployment_context() -> (Value, uuid::Uuid, i64) {
        let spec = RemoteDeploySpec {
            schema_version: 3,
            app_id: AppId::generate(),
            deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(),
            fencing_token: 0,
            deployment_fence: 1,
            image_ref: "registry.example/acme/service:stable".into(),
            container_port: 8080,
            health_path: "/healthz".into(),
            health_timeout_seconds: 30,
            strategy: "bluegreen".into(),
            runtime_policy: sovereign_core::domain::RemoteDeployRuntimePolicy {
                ports: sovereign_core::domain::PortPolicy::Allowlist(vec![8080]),
                ..Default::default()
            },
        };
        let digest = spec.sha256().unwrap();
        let server_id = spec.server_id.as_uuid();
        // Deliberately distinct from deployment_fence: command fence is attempt-scoped.
        let fence = 19;
        let context = json!({"spec": &spec, "spec_sha256": digest});
        (context, server_id, fence)
    }

    fn deploy_command(kind: &str, params: Value, server_id: uuid::Uuid, fence: i64) -> Value {
        json!({
            "kind": kind,
            "server_id": server_id,
            "fencing_token": fence,
            "params_json": params.to_string(),
        })
    }

    #[test]
    fn schema_v3_deployment_identity_survives_job_fence_reclamation() {
        let (context_json, server_id, first_job_fence) = deployment_context();
        let context: RemoteDeployContext = serde_json::from_value(context_json.clone()).unwrap();
        for job_fence in [first_job_fence, first_job_fence + 1, first_job_fence + 10] {
            let command = deploy_command(
                agent_command_kind::DEPLOY_IMAGE_PULL,
                json!({"context": context_json.clone()}),
                server_id,
                job_fence,
            );
            validate_deploy_identity(&command, &context)
                .expect("a new job-attempt fence must not change immutable deployment identity");
        }
    }

    #[test]
    fn schema_v1_deployment_identity_remains_bound_to_its_legacy_fence() {
        let (context_json, server_id, job_fence) = deployment_context();
        let mut context: RemoteDeployContext = serde_json::from_value(context_json).unwrap();
        context.spec.schema_version = 1;
        context.spec.fencing_token = job_fence;
        context.spec.deployment_fence = 0;
        context.spec.runtime_policy = Default::default();
        context.spec_sha256 = context.spec.sha256().unwrap();
        let params = json!({"context": {"spec": context.spec.clone(), "spec_sha256": context.spec_sha256}});
        let command = deploy_command(
            agent_command_kind::DEPLOY_IMAGE_PULL,
            params,
            server_id,
            job_fence,
        );
        validate_deploy_identity(&command, &context).unwrap();
    }

    fn owned_observation(context: &Value, image_ref: &str, state: ContainerLifecycleState, host_ip: &str) -> ContainerObservation {
        let context: RemoteDeployContext = serde_json::from_value(context.clone()).unwrap();
        let spec = &context.spec;
        ContainerObservation {
            id: "runtime-container-0001".into(),
            name: container_name(spec.app_id.as_uuid(), spec.deployment_id.as_uuid()),
            image: image_ref.into(),
            state,
            restart_count: 0,
            host_port_bindings: BTreeMap::from([(spec.container_port, vec![HostPortBinding {
                host_ip: host_ip.into(), host_port: 49152,
            }])]),
            labels: deployment_labels(&context, image_ref),
        }
    }

    fn command(kind: &str, params: Value) -> Value {
        json!({ "kind": kind, "params_json": params.to_string() })
    }

    #[tokio::test]
    async fn deploy_image_pull_requires_same_repository_and_digest_pin() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let digest = "a".repeat(64);
        let pinned = format!("registry.example/acme/service@sha256:{digest}");
        *runtime.pull_result.lock().unwrap() = Some(pinned.clone());
        let command = deploy_command(agent_command_kind::DEPLOY_IMAGE_PULL, json!({"context": context}), server_id, fence);
        let result = execute_with_runtime(&command, &runtime).await.unwrap();
        assert_eq!(result["pinned_image_ref"], pinned);
        let pulls = runtime.pulls.lock().unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0], "registry.example/acme/service:stable");
    }

    #[tokio::test]
    async fn deploy_image_pull_rejects_mutable_result_without_digest() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let command = deploy_command(agent_command_kind::DEPLOY_IMAGE_PULL, json!({"context": context}), server_id, fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
        assert_eq!(runtime.pulls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deploy_image_pull_rejects_spec_digest_tampering_before_runtime_access() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let mut tampered = context.clone();
        tampered["spec"]["image_ref"] = json!("registry.example/acme/service:attacker");
        let command = deploy_command(agent_command_kind::DEPLOY_IMAGE_PULL, json!({"context": tampered}), server_id, fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
        assert!(runtime.pulls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deploy_image_pull_rejects_different_repository_digest() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        *runtime.pull_result.lock().unwrap() = Some(format!("attacker.example/service@sha256:{}", "e".repeat(64)));
        let command = deploy_command(agent_command_kind::DEPLOY_IMAGE_PULL, json!({"context": context}), server_id, fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
    }

    #[tokio::test]
    async fn deploy_create_uses_reserved_labels_and_verifies_loopback_binding() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let image_ref = format!("registry.example/acme/service@sha256:{}", "b".repeat(64));
        let command = deploy_command(agent_command_kind::DEPLOY_CONTAINER_CREATE, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        let result = execute_with_runtime(&command, &runtime).await.unwrap();
        assert_eq!(result["created"], true);
        assert_eq!(result["host_port"], 49152);
        assert_eq!(runtime.creates.lock().unwrap().len(), 1);
        let observation = runtime.observation.lock().unwrap().clone().unwrap();
        assert_eq!(observation.labels[LABEL_MANAGED], "true");
        assert_eq!(observation.labels[LABEL_DEPLOYMENT_FENCE], "1");
    }

    #[tokio::test]
    async fn deploy_create_rejects_port_outside_runtime_allowlist_before_runtime_effects() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let mut spec: RemoteDeploySpec = serde_json::from_value(context["spec"].clone()).unwrap();
        spec.runtime_policy.ports = sovereign_core::domain::PortPolicy::None;
        let context = json!({"spec": &spec, "spec_sha256": spec.sha256().unwrap()});
        let image_ref = format!("registry.example/acme/service@sha256:{}", "b".repeat(64));
        let command = deploy_command(agent_command_kind::DEPLOY_CONTAINER_CREATE, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        let error = execute_with_runtime(&command, &runtime).await.unwrap_err();
        assert!(error.to_string().contains("not permitted by the app runtime port allowlist"));
        assert!(runtime.creates.lock().unwrap().is_empty());
        assert!(runtime.created_specs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deploy_create_applies_frozen_runtime_isolation_policy() {
        use sovereign_core::domain::{
            NetworkPolicy, PortPolicy, RemoteDeployRuntimePolicy, UsernsMode,
        };
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let mut spec: RemoteDeploySpec = serde_json::from_value(context["spec"].clone()).unwrap();
        spec.runtime_policy = RemoteDeployRuntimePolicy {
            cpu_quota_nanos: Some(1_500_000_000),
            memory_max_bytes: Some(512 * 1024 * 1024),
            pids_max: Some(256),
            network: NetworkPolicy::Isolated,
            ports: PortPolicy::Allowlist(vec![8080, 8443]),
            userns: UsernsMode::Remap,
            read_only_root: true,
        };
        let context = json!({"spec": &spec, "spec_sha256": spec.sha256().unwrap()});
        let image_ref = format!("registry.example/acme/service@sha256:{}", "b".repeat(64));
        let command = deploy_command(agent_command_kind::DEPLOY_CONTAINER_CREATE, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        execute_with_runtime(&command, &runtime).await.unwrap();

        let created = runtime.created_specs.lock().unwrap();
        assert_eq!(created.len(), 1);
        let isolation = created[0].isolation.as_ref().expect("remote policy must be passed to runtime");
        assert_eq!(isolation.cpu_quota.unwrap().as_nanos(), 1_500_000_000);
        assert_eq!(isolation.memory_max.unwrap().as_bytes(), 512 * 1024 * 1024);
        assert_eq!(isolation.pids_max, Some(256));
        assert_eq!(isolation.network, NetworkPolicy::Isolated);
        assert_eq!(isolation.ports, PortPolicy::Allowlist(vec![8080, 8443]));
        assert_eq!(isolation.userns, UsernsMode::Remap);
        assert!(isolation.read_only_root);
        assert!(isolation.mounts.is_empty());
        assert!(created[0].mounts.is_empty());
    }

    #[tokio::test]
    async fn deploy_create_rejects_public_or_unowned_existing_container() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let image_ref = format!("registry.example/acme/service@sha256:{}", "c".repeat(64));
        let mut existing = owned_observation(&context, &image_ref, ContainerLifecycleState::Created, "0.0.0.0");
        *runtime.observation.lock().unwrap() = Some(existing.clone());
        let command = deploy_command(agent_command_kind::DEPLOY_CONTAINER_CREATE, json!({
            "context": context.clone(), "pinned_image_ref": image_ref.clone()
        }), server_id, fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err(), "wildcard/public binding must fail closed");
        assert!(runtime.creates.lock().unwrap().is_empty());

        existing.host_port_bindings.get_mut(&8080).unwrap()[0].host_ip = "127.0.0.1".into();
        existing.labels.remove(LABEL_DEPLOYMENT_FENCE);
        *runtime.observation.lock().unwrap() = Some(existing);
        let command = deploy_command(agent_command_kind::DEPLOY_CONTAINER_CREATE, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err(), "foreign ownership must not be adopted");
        assert!(runtime.creates.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deploy_create_retry_adopts_the_exact_already_running_container() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let image_ref = format!("registry.example/acme/service@sha256:{}", "9".repeat(64));
        *runtime.observation.lock().unwrap() = Some(owned_observation(
            &context, &image_ref, ContainerLifecycleState::Running, "127.0.0.1"
        ));
        let command = deploy_command(agent_command_kind::DEPLOY_CONTAINER_CREATE, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        let receipt = execute_with_runtime(&command, &runtime).await.unwrap();
        assert_eq!(receipt["created"], false);
        assert_eq!(receipt["adopted_existing"], true);
        assert_eq!(receipt["state"], "running");
        assert_eq!(runtime.creates.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn deploy_operations_return_receipts_bound_to_spec_and_fence() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let image_ref = format!("registry.example/acme/service@sha256:{}", "8".repeat(64));
        *runtime.observation.lock().unwrap() = Some(owned_observation(
            &context, &image_ref, ContainerLifecycleState::Running, "127.0.0.1"
        ));
        let command = deploy_command(agent_command_kind::DEPLOY_HEALTH_VERIFY, json!({
            "context": context.clone(), "pinned_image_ref": image_ref
        }), server_id, fence);
        let receipt = execute_with_runtime(&command, &runtime).await.unwrap();
        assert_eq!(receipt["receipt_schema_version"], 1);
        assert_eq!(receipt["step"], agent_command_kind::DEPLOY_HEALTH_VERIFY);
        assert_eq!(receipt["server_id"], server_id.to_string());
        assert_eq!(receipt["deployment_fence"], 1);
        assert_eq!(receipt["spec_sha256"], context["spec_sha256"]);
        assert_eq!(receipt["container_id"], "runtime-container-0001");
    }

    #[tokio::test]
    async fn bounded_runtime_returns_timeout_for_a_stalled_operation() {
        let result = bounded_runtime(
            async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok::<(), std::convert::Infallible>(())
            },
            Duration::from_millis(1),
            "test runtime operation",
        ).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("bounded deadline"));
    }

    #[tokio::test]
    async fn deploy_start_and_health_are_bound_to_the_same_running_container() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let image_ref = format!("registry.example/acme/service@sha256:{}", "d".repeat(64));
        *runtime.observation.lock().unwrap() = Some(owned_observation(
            &context, &image_ref, ContainerLifecycleState::Created, "127.0.0.1"
        ));
        let start = deploy_command(agent_command_kind::DEPLOY_CONTAINER_START, json!({
            "context": context.clone(), "pinned_image_ref": image_ref.clone()
        }), server_id, fence);
        let started = execute_with_runtime(&start, &runtime).await.unwrap();
        assert_eq!(started["started"], true);
        assert_eq!(runtime.starts.lock().unwrap().as_slice(), &["runtime-container-0001"]);

        let health = deploy_command(agent_command_kind::DEPLOY_HEALTH_VERIFY, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        let verified = execute_with_runtime(&health, &runtime).await.unwrap();
        assert_eq!(verified["healthy"], true);
        assert_eq!(verified["host_port"], 49152);
        assert_eq!(runtime.health_checks.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deploy_health_rejects_failed_probe_without_health_receipt() {
        let runtime = FakeRuntime::default();
        let (context, server_id, fence) = deployment_context();
        let image_ref = format!("registry.example/acme/service@sha256:{}", "f".repeat(64));
        *runtime.observation.lock().unwrap() = Some(owned_observation(
            &context, &image_ref, ContainerLifecycleState::Running, "127.0.0.1"
        ));
        *runtime.health_result.lock().unwrap() = Some(HealthResult { ok: false, latency_ms: 50, error: Some("503".into()) });
        let command = deploy_command(agent_command_kind::DEPLOY_HEALTH_VERIFY, json!({
            "context": context, "pinned_image_ref": image_ref
        }), server_id, fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
        assert_eq!(runtime.health_checks.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deploy_context_must_match_command_server_and_fence() {
        let runtime = FakeRuntime::default();
        let (context, _, fence) = deployment_context();
        let command = deploy_command(agent_command_kind::DEPLOY_IMAGE_PULL, json!({"context": context}), uuid::Uuid::new_v4(), fence);
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
        assert!(runtime.pulls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn describe_derives_canonical_container_name_from_uuid_pair() {
        let runtime = FakeRuntime::default();
        let app = uuid::Uuid::new_v4();
        let deployment = uuid::Uuid::new_v4();
        let result = execute_with_runtime(
            &command(sovereign_core::domain::job_kind::APP_DESCRIBE, json!({"app_id": app, "deployment_id": deployment})),
            &runtime,
        ).await.unwrap();
        let expected = sovereign_core::ports::container_name(app, deployment);
        assert_eq!(result["container"].as_str(), Some(expected.as_str()));
        assert_eq!(runtime.described.lock().unwrap().as_slice(), &[expected]);
    }

    #[tokio::test]
    async fn legacy_remote_logs_fail_closed_before_runtime_access() {
        let runtime = FakeRuntime::default();
        let result = execute_with_runtime(
            &command(sovereign_core::domain::job_kind::LOG_FETCH, json!({
                "app_id": uuid::Uuid::new_v4(), "deployment_id": uuid::Uuid::new_v4(),
                "tail": 10, "contains": "ready"
            })),
            &runtime,
        ).await;
        assert!(result.is_err());
        assert!(runtime.logs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_requires_verified_stopped_state_and_bounded_timeout() {
        let runtime = FakeRuntime { service_state: Mutex::new(ServiceState { running: true, ..ServiceState::default() }), ..FakeRuntime::default() };
        let result = execute_with_runtime(
            &command(sovereign_core::domain::job_kind::APP_STOP, json!({
                "app_id": uuid::Uuid::new_v4(), "deployment_id": uuid::Uuid::new_v4(), "timeout_seconds": 12
            })),
            &runtime,
        ).await.unwrap();
        assert_eq!(result["stopped"], true);
        assert_eq!(result["verified_running"], false);
        assert_eq!(runtime.stopped.lock().unwrap()[0].1, 12);
    }

    #[tokio::test]
    async fn legacy_remote_logs_are_disabled_regardless_of_parameters() {
        let runtime = FakeRuntime::default();
        let command = command(sovereign_core::domain::job_kind::LOG_FETCH, json!({
            "app_id": uuid::Uuid::new_v4(), "deployment_id": uuid::Uuid::new_v4(),
            "tail": usize::MAX
        }));
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
        assert!(runtime.logs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_rejects_unbounded_timeout_before_runtime_access() {
        let runtime = FakeRuntime::default();
        let command = command(sovereign_core::domain::job_kind::APP_STOP, json!({
            "app_id": uuid::Uuid::new_v4(), "deployment_id": uuid::Uuid::new_v4(),
            "timeout_seconds": 301
        }));
        assert!(execute_with_runtime(&command, &runtime).await.is_err());
        assert!(runtime.described.lock().unwrap().is_empty());
        assert!(runtime.stopped.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn legacy_remote_and_unknown_commands_remain_rejected() {
        let runtime = FakeRuntime::default();
        for kind in ["deploy", sovereign_core::domain::job_kind::DEPLOY_REMOTE, "unknown"] {
            assert!(execute_with_runtime(&command(kind, json!({})), &runtime).await.is_err());
        }
        assert!(runtime.stopped.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_of_an_already_stopped_workload_is_idempotent() {
        let runtime = FakeRuntime::default();
        let result = execute_with_runtime(
            &command(sovereign_core::domain::job_kind::APP_STOP, json!({
                "app_id": uuid::Uuid::new_v4(), "deployment_id": uuid::Uuid::new_v4()
            })),
            &runtime,
        ).await.unwrap();
        assert_eq!(result["already_stopped"], true);
        assert!(runtime.stopped.lock().unwrap().is_empty());
    }

    #[test]
    fn utf8_log_truncation_never_splits_a_codepoint() {
        let value = "a界z";
        let (truncated, did_truncate) = truncate_utf8(value, 2);
        assert_eq!(truncated, "a");
        assert!(did_truncate);
    }

    #[tokio::test]
    async fn malformed_or_extra_parameters_are_rejected_before_runtime_access() {
        let runtime = FakeRuntime::default();
        let bad = command(sovereign_core::domain::job_kind::APP_DESCRIBE, json!({
            "app_id": uuid::Uuid::new_v4(), "deployment_id": uuid::Uuid::new_v4(), "container_id": "arbitrary"
        }));
        assert!(execute_with_runtime(&bad, &runtime).await.is_err());
        assert!(runtime.described.lock().unwrap().is_empty());
    }
}
