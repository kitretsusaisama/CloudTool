// The deploy use case.
//
// Orchestrates the storage state machine and the runtime adapter to
// take a new app version from "git push" to "serving traffic". The
// state transitions (Pending -> Building -> Pushing -> Starting ->
// Healthy | Failed) are recorded as audit events in the same
// transaction as the storage update — F3's append-only contract.
//
// On healthcheck fail, the new container is stopped and removed; the
// previous version (if any) is left running for the blue-green default.

use std::time::Duration;

use crate::domain::{
    AppId, AuditEvent, DeployStep, Deployment, DeploymentEvent, DeploymentStatus, FailureCode,
    FailureReport, JobId, NewDeployment, Strategy, Timestamp,
};
use crate::domain::job::ErrorClass;
use crate::error::AppError;
use crate::ports::{default_v0_host, HealthResult, JobProgressWriter};
use crate::rbac::{self, Action, Actor};
use crate::state::AppState;

/// Hard cap on the total health-probe budget. The use case returns
/// `AppError::Upstream` if the new container is not healthy in time.
pub const DEFAULT_HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-probe timeout (3 retries => up to 15s wall-clock for the default).
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Read and validate the operator's startup-probe budget before a deploy
/// acquires a lease or performs any runtime side effect. A malformed value
/// is a configuration error, never a silent fallback.
pub fn configured_health_timeout() -> Result<Duration, AppError> {
    let raw = std::env::var("SOVEREIGN_HEALTH_TIMEOUT_SECS")
        .unwrap_or_else(|_| DEFAULT_HEALTH_TIMEOUT.as_secs().to_string());
    let seconds = raw.parse::<u64>().map_err(|_| {
        AppError::Validation(format!(
            "SOVEREIGN_HEALTH_TIMEOUT_SECS must be an integer from 1 to 300, got `{raw}`"
        ))
    })?;
    if !(1..=300).contains(&seconds) {
        return Err(AppError::Validation(format!(
            "SOVEREIGN_HEALTH_TIMEOUT_SECS must be between 1 and 300, got {seconds}"
        )));
    }
    Ok(Duration::from_secs(seconds))
}

struct DeployStepTimer {
    step: &'static str,
    started: std::time::Instant,
}

impl DeployStepTimer {
    fn new(step: &'static str) -> Self {
        Self { step, started: std::time::Instant::now() }
    }
}

impl Drop for DeployStepTimer {
    fn drop(&mut self) {
        metrics::histogram!("sovereign_deploy_step_duration_seconds", "step" => self.step)
            .record(self.started.elapsed().as_secs_f64());
    }
}

/// Input to `start_deploy`.
#[derive(Debug, Clone)]
pub struct DeployRequest {
    /// The app being deployed.
    pub app_id: AppId,
    /// Image to run. If `None`, the use case resolves from
    /// `app.image_ref` (or `app.git_repo` once BuildKit is wired in
    /// V1.5). V0 requires one of the two; the CLI enforces that.
    pub image_ref: Option<String>,
    /// Bluegreen keeps the old version running; recreate stops it
    /// first. The state machine is the same; only the orchestration
    /// differs.
    pub strategy: Strategy,
    /// If `true`, block until healthy. If `false`, return as soon as
    /// the deployment is `Starting` and let the user poll.
    pub wait: bool,
    /// Who triggered this. Persisted in `deployment.triggered_by` and
    /// every audit event.
    pub actor: String,
    /// Orchestrator job that initiated this deploy (Phase 14.1).
    pub job_id: Option<JobId>,
    /// Optional fence-bound progress sink supplied by the durable job handler.
    pub progress: Option<JobProgressWriter>,
}

/// Output of `start_deploy`. The CLI prints the URL on success and
/// the `Deployment` row in JSON for agents.
#[derive(Debug, Clone)]
pub struct DeployResult {
    pub deployment: Deployment,
    /// A verified HTTPS URL only when the proxy's active config maps the
    /// hostname to this healthy deployment. Otherwise a `sovereign://`
    /// status explains that reconciliation or proxy verification is pending.
    pub url: String,
    /// The last health probe result, if `wait` was `true`. `None`
    /// when the deploy was fire-and-forget.
    pub health: Option<HealthResult>,
}

/// Run a deploy. See module docs for the high-level flow.
///
/// Error handling: any failure after the `Pending` row exists is
/// captured in the same transaction as a transition to `Failed` with
/// the error message. The use case still returns `Err` so the CLI
/// can print the failure; the audit log records what happened.
/// Per-app deploy serialization + outcome metrics run the wrapper; the
/// heavy lifting lives in [`start_deploy_locked`], which runs only for
/// the single holder of the app's deploy lease.
///
/// Duration/outcome series are recorded here (the point of truth), not
/// at the HTTP edges, so CLI deploys and webhook deploys land in the
/// same series.
pub async fn start_deploy(state: &AppState, req: DeployRequest) -> Result<DeployResult, AppError> {
    let t0 = std::time::Instant::now();

    // RBAC: verify the actor is allowed to deploy — before any
    // side effect, including the lease.
    let actor = Actor::from_str_loose(&req.actor);
    rbac::check(&actor, Action::AppDeploy).map_err(|e| AppError::Unauthorized(e.to_string()))?;
    // Tenant boundary: a Developer/Readonly actor cannot deploy into
    // another user's app. Shared `system`/`team:*` owners stay open.
    if let Some(app) = state.storage.get_app(req.app_id).await? {
        rbac::check_app_access(&actor, &app.owner)
            .map_err(|e| AppError::Unauthorized(e.to_string()))?;
    }

    // Resolve the image. The CLI guarantees `req.image_ref` is
    // Some, but be defensive in case this is called from a future
    // use case (e.g. auto-rollback in F5) that may fall back to
    // `app.image_ref` from storage. V0 just errors out when
    // `image_ref` is missing; V1.5 will add the storage lookup.
    let image = resolve_image(&req)?;
    let health_timeout = configured_health_timeout()?;

    // Serialize per app: exactly one deploy OR rollback per app at a
    // time (Apps & Deploy invariant). The lease is durable — a crash
    // mid-deploy cannot silently drop it, and startup reconciliation
    // releases stale ones. Concurrent claimers get a 409-class error.
    state
        .storage
        .acquire_deploy_lease(req.app_id, &format!("user:{}", &req.actor))
        .await?;
    sovereign_faults::at(sovereign_faults::DEPLOY_AFTER_LEASE);

    if let Some(wake_eng) = &state.wake.engine {
        wake_eng.notify_one();
    }

    let out = start_deploy_locked(state, &req, image, health_timeout).await;

    if let Some(wake_rec) = &state.wake.reconciler {
        wake_rec.notify_one();
    }

    // Always release — on failure paths too, or a failed deploy would
    // wedge the app until reconciliation runs. A failed release is a
    // warning, not an outcome override: the deployment result is the
    // thing the caller cares about.
    if let Err(e) = state
        .storage
        .release_deploy_lease(req.app_id, "deploy finished", &req.actor)
        .await
    {
        tracing::warn!(
            app = %req.app_id,
            error = %e,
            "deploy: releasing the per-app lease failed; startup reconciliation will reclaim it"
        );
    }

    // This point is deliberately after the durable deployment result and
    // lease release. A process death here must not wedge the app lock.
    sovereign_faults::at(sovereign_faults::DEPLOY_AFTER_SETTLE);

    // Outcome + duration metrics. App name is the label (bounded by
    // the number of registered apps; deployment IDs must never become
    // labels). A missing app row falls back to the id string.
    let app_label = app_metric_label(state, req.app_id).await;
    match &out {
        Ok(res) => {
            let result = if res.deployment.status.is_terminal() {
                "succeeded"
            } else {
                "started"
            };
            metrics::counter!(
                "sovereign_deployments_total",
                "app" => app_label.clone(),
                "result" => result
            )
            .increment(1);
            if result == "succeeded" {
                metrics::histogram!(
                    "sovereign_deployment_duration_seconds",
                    "app" => app_label
                )
                .record(t0.elapsed().as_secs_f64());
            }
        }
        Err(_) => {
            metrics::counter!(
                "sovereign_deployments_total",
                "app" => app_label.clone(),
                "result" => "failed"
            )
            .increment(1);
        }
    }

    out
}

/// Resolve the image ref, preferring the CLI override, then falling
/// back to `app.image_ref` (same fallback semantics as the pre-lease
/// resolver but without depending on request order).
fn resolve_image(req: &DeployRequest) -> Result<String, AppError> {
    match &req.image_ref {
        Some(i) if !i.trim().is_empty() => Ok(i.clone()),
        _ => Err(AppError::validation(
            "either --image or app.image_ref must be set",
        )),
    }
}

/// The deploy flow for the holder of the app's lease. `image` is the
/// caller-resolved ref; `pinned` is what the runtime actually resolved
/// after the pull, and the row records THAT — so rollback restarts the
/// exact bytes that ran, never a re-resolved tag.
///
/// Supported failure ordering: the image is pulled BEFORE the row is
/// begun (a pull failure has no deployment row to fail into — it is
/// audited directly); everything after `begin` records its failure on
/// the row via `record_failure`.
async fn start_deploy_locked(
    state: &AppState,
    req: &DeployRequest,
    image: String,
    health_timeout: Duration,
) -> Result<DeployResult, AppError> {
    let _pull_timer = DeployStepTimer::new("pull");
    let already_have_digest = if let Some((_, hash)) = image.split_once("@sha256:") {
        match state.runtime.image_digest(&image).await {
            Ok(Some(existing_hash)) => existing_hash == hash,
            _ => false,
        }
    } else {
        false
    };

    let pinned = if already_have_digest {
        image.clone()
    } else {
        match state.runtime.pull_image(&image).await {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("pull_image({image}): {e}");
                let _ = state
                    .storage
                    .append_audit(AuditEvent {
                        id: None,
                        ts: Timestamp::now(),
                        actor: format!("user:{}", req.actor),
                        kind: crate::domain::kind::DEPLOY_TRANSITION,
                        target: Some(format!("app:{}", req.app_id)),
                        payload: serde_json::json!({
                            "event": "pull_failed",
                            "image": image,
                            "error": e.to_string(),
                        }),
                        policy_decision: None,
                    })
                    .await;
                return Err(AppError::Upstream(msg));
            }
        }
    };
    drop(_pull_timer);

    // The image is now resolved and available locally; persist the actual
    // progress edge before creating any container resources.
    if let Some(progress) = &req.progress {
        progress.save_progress(&serde_json::json!({
            "step": "built",
            "image_ref": pinned,
        })).await?;
    }

    // Begin the deployment (Pending), with the pinned ref as the
    // first and only `image_ref` it ever carries.
    let _persist_timer = DeployStepTimer::new("persist");
    let dep = state
        .storage
        .begin_deployment(
            NewDeployment {
                app_id: req.app_id,
                image_ref: pinned.clone(),
                strategy: req.strategy,
                triggered_by: format!("user:{}", &req.actor),
                risk_score: None,
                job_id: req.job_id,
            },
            &req.actor,
        )
        .await?;
    let deployment_id = dep.id;
    drop(_persist_timer);

    // Resolve the app's container port and health path. These come
    // from the registered app (written by `sovereign init` from
    // `app.yaml`), not from a constant: the pre-0.2 path probed
    // `127.0.0.1:8080/` for every app, so a container listening on
    // 80 (nginx) or 8000 (FastAPI) could never pass its health
    // check and every deploy ended in `Failed`.
    let app = state
        .storage
        .get_app(req.app_id)
        .await?
        .ok_or(AppError::NotFound("app"))?;
    let container_port = if app.port == 0 {
        crate::domain::DEFAULT_APP_PORT
    } else {
        app.port
    };
    let health_path = app.health_path.as_deref().unwrap_or("/health");

    transition(
        state,
        deployment_id,
        DeploymentStatus::Building,
        None,
        &req.actor,
    )
    .await?;

    // 4. Create + start the container. The name is unique per
    //    deployment so concurrent deploys of the same app don't
    //    collide on the daemon.
    let container_name = crate::ports::container_name(dep.app_id, dep.id);

    // 4a. Resolve secrets: decrypt every active secret for the app
    //     and pass it as an env var. The plaintext is held in
    //     memory only for the duration of `create_container`; the
    //     runtime adapter hands it to the container as part of
    //     `docker create -e KEY=VALUE`, and the container's process
    //     is the only place the value ever lives.
    let env = super::secret::env_for_deploy(state, dep.app_id).await?;
    // Retain only in-memory copies of active app secret values for failure
    // diagnostics. Provider/runtime errors are not trusted to omit env data.
    let failure_redactions = env.iter()
        .map(|(_, value)| value.clone())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();

    let runtime_cfg = state
        .storage
        .get_app_runtime_config(dep.app_id)
        .await
        .unwrap_or_default();

    let spec = crate::ports::ContainerSpec {
        image: pinned.clone(),
        name: container_name.clone(),
        port: container_port,
        // No pinned host port: the daemon picks an ephemeral one so
        // the previous version can keep serving while this one starts
        // (that is what blue-green means). The binding is resolved
        // below and recorded on the deployment row.
        host_port: None,
        env,
        mounts: runtime_cfg.mounts.clone(),
        isolation: Some(runtime_cfg),
        app_id: Some(dep.app_id),
        labels: std::collections::BTreeMap::from([
            ("io.sovereign.managed".to_string(), "true".to_string()),
            ("io.sovereign.app_id".to_string(), dep.app_id.to_string()),
            ("io.sovereign.deployment_id".to_string(), deployment_id.to_string()),
        ]),
    };
    // Docker names are unique, but a process can die after create and before
    // checkpointing the returned ID. Inspect by the canonical name first;
    // adopt only a container whose control-plane ownership labels and image
    // exactly match this deployment. A same-name foreign container is a
    // hard conflict, never something Sovereign may take over.
    let _create_timer = DeployStepTimer::new("create");
    let (container_id, container_created, container_needs_start) = match state.runtime.inspect_container(&container_name).await {
        Ok(Some(observed)) => {
            let labels_match = observed.labels.get("io.sovereign.managed").is_some_and(|value| value == "true")
                && observed.labels.get("io.sovereign.app_id").is_some_and(|value| value == &dep.app_id.to_string())
                && observed.labels.get("io.sovereign.deployment_id").is_some_and(|value| value == &deployment_id.to_string());
            if !labels_match || observed.image != pinned {
                return Err(AppError::ConflictMessage {
                    resource: "container name",
                    reason: format!("{} exists but is not owned by deployment {}", container_name, deployment_id),
                });
            }
            let needs_start = container_needs_start(observed.state).map_err(|_| {
                AppError::ConflictMessage {
                    resource: "deployment container",
                    reason: format!(
                        "{} is owned by this deployment but is in unsafe lifecycle state {:?}; refusing automatic adoption",
                        container_name, observed.state
                    ),
                }
            })?;
            tracing::info!(container = %container_name, id = %observed.id, lifecycle = ?observed.state, needs_start, "adopted existing deployment container after interrupted create");
            (observed.id, false, needs_start)
        }
        Ok(None) => {
            match state.runtime.create_container(spec).await {
                Ok(id) => (id, true, true),
                Err(e) => {
                    let detail = redact_and_bound_failure(&e.to_string(), &failure_redactions);
                    let report = FailureReport::new(
                        DeployStep::Built,
                        FailureCode::ContainerStartFailed,
                        ErrorClass::Permanent,
                        detail.clone(),
                    )
                    .with_hint("inspect container runtime logs and app resource requirements")
                    .with_upstream(detail);
                    return record_failure(state, deployment_id, report, &req.actor).await;
                }
            }
        }
        Err(AppError::Unsupported(_)) => {
            return Err(AppError::Unsupported(
                "deploy recovery requires authoritative container inspection; this runtime adapter cannot safely create or adopt a deployment container".into(),
            ));
        }
        Err(error) => return Err(error),
    };
    drop(_create_timer);
    if container_created {
        sovereign_faults::at(sovereign_faults::DEPLOY_AFTER_CREATE);
    }
    // 4b. Resolve where the container was actually published, and
    //     record it. Everything downstream (the health probe, the
    //     Caddy route, `sovereign logs`, `sovereign domain add`)
    //     targets this port — not the container port.
    let host_port = match state
        .runtime
        .container_host_port(&container_id, container_port)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            // The container is up but we cannot find it. Clean up and
            // fail rather than leave an orphan we cannot route to.
            let _ = state
                .runtime
                .stop_container(&container_id, Duration::from_secs(5))
                .await;
            let _ = state.runtime.remove_container(&container_id).await;
            let detail = redact_and_bound_failure(&e.to_string(), &failure_redactions);
            let report = FailureReport::new(
                DeployStep::Started,
                FailureCode::PortUnavailable,
                ErrorClass::Retryable,
                detail.clone(),
            )
            .with_hint("ensure available ephemeral ports and verify runtime port mapping")
            .with_upstream(detail);
            return record_failure(state, deployment_id, report, &req.actor).await;
        }
    };
    let _persist_port_timer = DeployStepTimer::new("persist");
    if let Err(e) = state
        .storage
        .set_deployment_host_port(deployment_id, host_port, &req.actor)
        .await
    {
        tracing::warn!(
            error = %e,
            deployment = %deployment_id,
            host_port,
            "deploy: could not record the host port; the proxy route may point at the wrong port"
        );
    }
    drop(_persist_port_timer);
    transition(
        state,
        deployment_id,
        DeploymentStatus::Pushing,
        None,
        &req.actor,
    )
    .await?;

    let _start_timer = DeployStepTimer::new("start");
    if container_needs_start {
        if let Err(e) = state.runtime.start_container(&container_id).await {
        let _ = state
            .runtime
            .stop_container(&container_id, Duration::from_secs(5))
            .await;
        let _ = state.runtime.remove_container(&container_id).await;
        let detail = redact_and_bound_failure(&e.to_string(), &failure_redactions);
        let report = FailureReport::new(
            DeployStep::Started,
            FailureCode::ContainerStartFailed,
            ErrorClass::Permanent,
            detail.clone(),
        )
        .with_hint("inspect container entrypoint and runtime crash logs with `sovereign logs`")
        .with_upstream(detail);
        return record_failure(state, deployment_id, report, &req.actor).await;
        }
    } else {
        tracing::debug!(container = %container_name, "adopted already-running container; skipping start");
    }
    drop(_start_timer);
    transition(
        state,
        deployment_id,
        DeploymentStatus::Starting,
        None,
        &req.actor,
    )
    .await?;
    if let Some(progress) = &req.progress {
        progress.save_progress(&serde_json::json!({
            "step": "started",
            "deployment_id": deployment_id,
            "host_port": host_port,
        })).await?;
    }

    // 5. If the caller asked for fire-and-forget, return now. The
    //    "is it healthy" decision is theirs to poll.
    if !req.wait {
        let final_dep = state
            .storage
            .get_deployment(deployment_id)
            .await?
            .ok_or_else(|| AppError::internal("deployment vanished after start"))?;
        return Ok(DeployResult {
            deployment: final_dep,
            url: format!("sovereign://{}", container_id),
            health: None,
        });
    }

    // 6. Startup probe — *did it start?* Keep asking until the service
    //    answers or the total `DEFAULT_HEALTH_TIMEOUT` budget runs out.
    //    This is what that constant was declared for; until now the use
    //    case made a single bounded probe set and called it healthy, so
    //    a container still booting at the 15-second mark failed a deploy
    //    that would have succeeded a second later.
    let _probe_timer = DeployStepTimer::new("probe");
    let probe = super::health::startup_probe(
        "127.0.0.1",
        host_port,
        Some(health_path),
        DEFAULT_PROBE_TIMEOUT,
        health_timeout,
    )
    .await;
    drop(_probe_timer);
    // A *skipped* startup probe — the app declares no health path — is
    // not a failed one. The deployment goes `Healthy` and the payload
    // records why nothing was verified, rather than the app being marked
    // Failed for a missing line in `app.yaml`.
    if probe.outcome.is_failure() {
        // Auto-rollback: stop + remove the bad container. The
        // previous version is left running (bluegreen default).
        let _ = state
            .runtime
            .stop_container(&container_id, Duration::from_secs(5))
            .await;
        let _ = state.runtime.remove_container(&container_id).await;
        let err = redact_and_bound_failure(
            probe.outcome.reason().unwrap_or("healthcheck failed"),
            &failure_redactions,
        );

        let is_404 = err.contains("404");
        let is_http = err.contains("http ");
        let (code, class, msg) = if is_404 {
            (
                FailureCode::HealthStatus,
                ErrorClass::Permanent,
                "http 404".to_string(),
            )
        } else if is_http {
            (
                FailureCode::HealthStatus,
                ErrorClass::Retryable,
                err.clone(),
            )
        } else {
            (
                FailureCode::HealthTimeout,
                ErrorClass::Retryable,
                format!("health probe timed out after {health_timeout:?}"),
            )
        };
        let hint = if is_404 {
            format!("check app.yaml's health_path (currently '{health_path}')")
        } else {
            format!("check that app is listening on port {container_port} and serving '{health_path}'")
        };
        let probe_url = format!("127.0.0.1:{host_port}{health_path}");
        let report = FailureReport::new(
            DeployStep::Healthy,
            code,
            class,
            msg,
        )
        .with_hint(hint)
        .with_upstream(format!("{err} (probed {probe_url})"));
        return record_failure(state, deployment_id, report, &req.actor).await;
    }

    if let Some(progress) = &req.progress {
        progress.save_progress(&serde_json::json!({
            "step": "healthy",
            "deployment_id": deployment_id,
            "host_port": host_port,
        })).await?;
    }
    transition(
        state,
        deployment_id,
        DeploymentStatus::Healthy,
        None,
        &req.actor,
    )
    .await?;
    sovereign_faults::at(sovereign_faults::DEPLOY_AFTER_HEALTH);
    let final_dep = state
        .storage
        .get_deployment(deployment_id)
        .await?
        .ok_or_else(|| AppError::internal("deployment vanished after healthy"))?;
    let _route_timer = DeployStepTimer::new("route");
    let url = post_healthy_url(state, final_dep.app_id, host_port).await;
    drop(_route_timer);
    sovereign_faults::at(sovereign_faults::DEPLOY_AFTER_ROUTE_PUSH);
    if let Some(progress) = &req.progress {
        progress.save_progress(&serde_json::json!({
            "step": "promoted",
            "deployment_id": deployment_id,
            "url": url,
        })).await?;
    }
    Ok(DeployResult {
        deployment: final_dep,
        url,
        health: Some(probe.as_health_result()),
    })
}

/// Return an HTTPS URL only when the proxy's own live configuration
/// already proves that this hostname targets the freshly healthy local
/// upstream. Deploy/rollback do not patch the proxy directly: the durable
/// route reconciler owns all post-bootstrap mutations and is woken after
/// the deployment state changes.
fn proxy_snapshot_has_exact_upstream(
    snapshot: &crate::domain::ProxySnapshot,
    host: &str,
    upstream_port: u16,
) -> bool {
    let expected_upstream = format!("127.0.0.1:{upstream_port}");
    snapshot.routes.iter().any(|route| {
        route.host.as_str() == host && route.upstream.as_deref() == Some(expected_upstream.as_str())
    })
}

async fn post_healthy_url(
    state: &AppState,
    app_id: crate::domain::AppId,
    host_port: u16,
) -> String {
    let host = default_v0_host(&app_id.to_string());
    let Some(proxy) = state.proxy.as_ref() else {
        return format!("sovereign://{host} (no proxy configured)");
    };

    match proxy.inspect().await {
        Ok(snapshot) if proxy_snapshot_has_exact_upstream(&snapshot, &host, host_port) => {
            format!("https://{host}")
        }
        Ok(_) => {
            if let Some(reconciler) = state.wake.reconciler.as_ref() {
                reconciler.notify_one();
            }
            format!("sovereign://{host} (proxy reconciliation pending)")
        }
        Err(error) => {
            if let Some(reconciler) = state.wake.reconciler.as_ref() {
                reconciler.notify_one();
            }
            tracing::warn!(
                host = %host,
                host_port,
                error = %error,
                "deployment is healthy but proxy state could not be verified; route reconciliation was requested"
            );
            format!("sovereign://{host} (proxy state unverified)")
        }
    }
}

/// Redact exact active app-secret values before a runtime/provider diagnostic
/// enters the durable deployment row or CLI error surface. Bound by Unicode
/// characters so malformed or untrusted upstream output cannot grow the DB row.
fn redact_and_bound_failure(input: &str, secret_values: &[String]) -> String {
    let mut output = input.to_string();
    let mut ordered = secret_values.iter().filter(|value| !value.is_empty()).collect::<Vec<_>>();
    ordered.sort_by_key(|value| std::cmp::Reverse(value.len()));
    for value in ordered {
        output = output.replace(value, "[REDACTED]");
    }
    let mut chars = output.chars();
    let bounded = chars.by_ref().take(1024).collect::<String>();
    if chars.next().is_some() { format!("{bounded}…") } else { bounded }
}

/// The app *name* as the metric label (bounded by the registered-app
/// count; deployment IDs and error strings must never become labels).
/// Falls back to the id string when the row is gone.
pub(crate) async fn app_metric_label(state: &AppState, app_id: AppId) -> String {
    match state.storage.get_app(app_id).await {
        Ok(Some(app)) => app.name,
        _ => app_id.to_string(),
    }
}

/// Record a failure transition + append the audit and failure report.
async fn record_failure(
    state: &AppState,
    id: crate::domain::DeploymentId,
    report: FailureReport,
    actor: &str,
) -> Result<DeployResult, AppError> {
    let msg = report.message.clone();
    let transition_result = state
        .storage
        .transition_deployment(
            id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some(msg.clone()),
                failure: Some(report.clone()),
                actor: format!("user:{actor}"),
            },
            actor,
        )
        .await;

    if let Err(transition_error) = transition_result {
        // A report that only exists in memory is not an operational failure
        // report. Try the dedicated persistence path, but never suppress both
        // errors and return as though the diagnostic was durably recorded.
        tracing::error!(deployment = %id, error = %transition_error, "failed to persist deployment failure transition");
        if let Err(report_error) = state.storage.set_deployment_failure(id, &report).await {
            tracing::error!(deployment = %id, error = %report_error, "failed to persist deployment failure report fallback");
            return Err(AppError::Storage(format!(
                "deployment failed ({msg}); failure report could not be persisted"
            )));
        }
    }
    Err(AppError::Upstream(msg))
}

/// Decide whether an inspected, ownership-verified container needs a start
/// operation. Running containers are adopted as-is; only Created/Exited may
/// be started. All transitional/ambiguous states fail closed.
fn container_needs_start(state: crate::ports::ContainerLifecycleState) -> Result<bool, ()> {
    use crate::ports::ContainerLifecycleState as State;
    match state {
        State::Running | State::Restarting => Ok(false),
        State::Created | State::Exited => Ok(true),
        State::Paused | State::Removing | State::Dead | State::Unknown => Err(()),
    }
}

/// Helper: run a single transition through the state machine.
async fn transition(
    state: &AppState,
    id: crate::domain::DeploymentId,
    to: DeploymentStatus,
    error: Option<String>,
    actor: &str,
) -> Result<(), AppError> {
    state
        .storage
        .transition_deployment(
            id,
            DeploymentEvent {
                to,
                error,
                failure: None,
                actor: format!("user:{actor}"),
            },
            actor,
        )
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    //! Unit tests for the deploy use case.
    //!
    //! End-to-end testing of `start_deploy` requires a real
    //! `StoragePort` implementation; the F3 integration tests in
    //! `sovereign-storage-sqlite` cover the full state machine
    //! through a real SqliteState. Adding them here would require
    //! a dev-dep on sovereign-storage-sqlite, which is a workspace
    //! cycle (storage-sqlite already depends on core). Instead, the
    //! pure-logic parts of the use case are tested here.
    use super::*;

    #[test]
    fn deploy_request_carries_required_fields() {
        // Compile-time check that the public surface is stable.
        let req = DeployRequest {
            app_id: AppId::generate(),
            image_ref: Some("nginx:alpine".to_string()),
            strategy: Strategy::BlueGreen,
            wait: true,
            job_id: None,
            progress: None,
            actor: "alice".to_string(),
        };
        assert_eq!(req.actor, "alice");
        assert!(req.wait);
        assert_eq!(req.strategy, Strategy::BlueGreen);
    }

    #[test]
    fn public_https_url_requires_exact_active_upstream() {
        let host = "01234567.sovereign.local";
        let matching = crate::domain::ProxySnapshot {
            engine: crate::domain::ProxyEngine::Caddy,
            routes: vec![crate::domain::RouteObservation {
                host: host.to_string(),
                upstream: Some("127.0.0.1:8088".to_string()),
                timeout_secs: None,
                limit: None,
            }],
        };
        assert!(proxy_snapshot_has_exact_upstream(&matching, host, 8088));

        let stale = crate::domain::ProxySnapshot {
            engine: crate::domain::ProxyEngine::Caddy,
            routes: vec![crate::domain::RouteObservation {
                host: host.to_string(),
                upstream: Some("127.0.0.1:8087".to_string()),
                timeout_secs: None,
                limit: None,
            }],
        };
        assert!(!proxy_snapshot_has_exact_upstream(&stale, host, 8088));
    }

    #[test]
    fn deployment_failure_diagnostics_redact_and_bound_secret_values() {
        let detail = redact_and_bound_failure(
            "runtime rejected token=very-secret-value and still returned details",
            &["very-secret-value".to_string()],
        );
        assert!(!detail.contains("very-secret-value"));
        assert!(detail.contains("[REDACTED]"));
        assert_eq!(redact_and_bound_failure("x", &["x".to_string()]), "[REDACTED]");

        let oversized = redact_and_bound_failure(&"x".repeat(1200), &[]);
        assert!(oversized.chars().count() <= 1025);
        assert!(oversized.ends_with('…'));
    }


    #[test]
    fn container_recovery_starts_only_created_or_exited_containers() {
        use crate::ports::ContainerLifecycleState as State;
        assert_eq!(container_needs_start(State::Created), Ok(true));
        assert_eq!(container_needs_start(State::Exited), Ok(true));
        assert_eq!(container_needs_start(State::Running), Ok(false));
        assert_eq!(container_needs_start(State::Restarting), Ok(false));
        for unsafe_state in [State::Paused, State::Removing, State::Dead, State::Unknown] {
            assert_eq!(container_needs_start(unsafe_state), Err(()));
        }
    }

    #[test]
    fn default_health_timeout_is_sane() {
        // The health-probe budget must be > 0 and < 5 minutes (the
        // user-facing deploy promise is 30s).
        assert!(DEFAULT_HEALTH_TIMEOUT >= std::time::Duration::from_secs(5));
        assert!(DEFAULT_HEALTH_TIMEOUT <= std::time::Duration::from_secs(300));
    }
}
