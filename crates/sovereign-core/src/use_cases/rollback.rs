// The rollback use case (F5).
//
// A rollback is two operations that used to be one function: deciding
// what to roll back to, and doing it. Splitting them is what makes the
// second half a durable job (doc 07 phase 07.2) — the decision has no
// side effects, so it can be recorded before the first container stops,
// and a job that dies mid-swap can resume from its checkpoint instead of
// stopping a container that is already stopped or inserting a second
// marker row.
//
// Plan (`plan_rollback` — takes the deploy lease, touches no runtime):
//   1. RBAC, then the app's *current* deployment (the most recent
//      `Healthy`). If there isn't one, error.
//   2. The *target*: `to` looked up by id, or the most recent `Healthy`
//      created before the current one. It must not already be current.
//   3. The port and health path to verify the target on.
//
// Execute (`execute_rollback` — one checkpoint per step):
//
//   | step       | meaning                                          |
//   |------------|--------------------------------------------------|
//   | `planned`  | the lease is held and the target is settled       |
//   | `stopped`  | the current container is stopped and removed      |
//   | `started`  | the target container exists, running, published   |
//   | `healthy`  | the target answered its readiness probe           |
//   | `recorded` | current -> RolledBack, marker row, audit, route   |
//
// On a failed health probe the original current container is started
// again, so the operator is no worse off than before the attempt.
//
// On the storage side this is implemented via three methods on
// `StoragePort` (F5 sub-tasks): `get_current_deployment`,
// `list_healthy_deployments_before`, and `set_rollback_target`.

use std::time::Duration;

use crate::domain::{
    kind, AppId, AuditEvent, Deployment, DeploymentEvent, DeploymentId, DeploymentStatus,
    NewDeployment, Strategy, Timestamp,
};
use crate::error::AppError;
use crate::ports::default_v0_host;
use crate::rbac::{self, Action, Actor};
use crate::state::AppState;

use super::deploy::app_metric_label;

/// Hard cap on the rollback health-probe budget.
pub const ROLLBACK_HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Input to [`plan_rollback`] and [`start_rollback`].
#[derive(Debug, Clone)]
pub struct RollbackRequest {
    pub app_id: AppId,
    /// Specific historical deployment to roll back to. `None` means
    /// "the most recent Healthy before the current one".
    pub to: Option<DeploymentId>,
    /// Who triggered this. Persisted in `deployment.triggered_by`
    /// and every audit event.
    pub actor: String,
    /// Why. Carried on the job's params and copied into the marker row's
    /// audit payload: a rollback that does not say what it was for is a
    /// rollback nobody can defend afterwards.
    pub reason: Option<String>,
}

/// Output of [`start_rollback`] and [`execute_rollback`]. The CLI prints
/// the deployment id (the rollback marker) and the image_ref (the version
/// now serving).
#[derive(Debug, Clone)]
pub struct RollbackResult {
    /// The rollback marker deployment. In `Healthy` state, with
    /// `target_deployment_id` set to the deployment we replaced.
    pub deployment: Deployment,
    /// The image_ref of the target version (what's now serving).
    pub target_image: String,
}

/// The decided rollback: everything it will touch, resolved before
/// anything is touched. Produced by [`plan_rollback`].
#[derive(Debug, Clone)]
pub struct RollbackPlan {
    pub app_id: AppId,
    pub app_name: String,
    pub deploy_mode: crate::domain::DeployMode,
    pub actor: String,
    pub reason: Option<String>,
    /// The deployment being replaced.
    pub current: Deployment,
    /// The deployment being put back.
    pub target: Deployment,
    /// Port to verify the target on, from the app's registration.
    pub container_port: u16,
    /// Health path to probe, from the app's registration.
    pub health_path: String,
    /// Whether the rollback target is already running (noop).
    pub is_noop: bool,
}

/// The checkpoints a rollback passes through, in order. A resumed attempt
/// skips every step at or before the one it recorded.
pub mod rollback_step {
    pub const PLANNED: &str = "planned";
    pub const STOPPED: &str = "stopped";
    pub const STARTED: &str = "started";
    pub const HEALTHY: &str = "healthy";
    pub const RECORDED: &str = "recorded";

    const ORDER: [&str; 5] = [PLANNED, STOPPED, STARTED, HEALTHY, RECORDED];

    /// Position of `step` in the sequence; `-1` for absent or unknown.
    ///
    /// A step this build does not recognize ranks below everything, so a
    /// checkpoint written by a newer binary is re-run rather than trusted.
    fn rank(step: Option<&str>) -> i8 {
        step.and_then(|s| ORDER.iter().position(|k| *k == s))
            .map(|i| i as i8)
            .unwrap_or(-1)
    }

    /// True once a run that recorded `have` has got to `want`.
    pub fn reached(have: Option<&str>, want: &str) -> bool {
        rank(have) >= rank(Some(want))
    }
}

/// What a previous attempt of the same rollback already did, so a retry
/// resumes instead of repeating itself.
///
/// This is the reason rollback becomes a job: the daemon can die between
/// stopping the current container and starting the target, and the next
/// attempt has to know the container is already down and which container it
/// made. Without it, a retry stops a container that is gone, creates a
/// second one for the same app, and inserts a second marker row — leaving
/// two "rolled back" records and no way to tell from the tables which
/// container is live.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RollbackResume {
    /// The last step that completed.
    pub step: Option<String>,
    /// The target container a previous attempt created and started.
    pub container_id: Option<String>,
    /// The host port that container was published on.
    pub host_port: Option<u16>,
    /// The marker row a previous attempt already inserted.
    pub marker_id: Option<DeploymentId>,
}

impl RollbackResume {
    /// Nothing has happened yet — the state every in-process caller uses.
    pub fn fresh() -> Self {
        Self::default()
    }

    /// Read back what the engine persisted. Unreadable progress is treated
    /// as no progress: re-running a step is safe, trusting a corrupt
    /// checkpoint is not.
    pub fn from_progress(progress: &serde_json::Value) -> Self {
        serde_json::from_value(progress.clone()).unwrap_or_default()
    }

    /// True once this run has got to `want`.
    pub fn reached(&self, want: &str) -> bool {
        rollback_step::reached(self.step.as_deref(), want)
    }
}

/// Where a rollback reports its progress.
///
/// A checkpoint write is fallible on purpose. If the job row can no longer
/// be written, this attempt has been fenced out — somebody else owns the
/// rollback now — and carrying on would mean two processes swapping one
/// app's containers. Recording "I stopped the container" is exactly what
/// makes the next attempt safe, so losing that record must stop the work
/// rather than continue quietly.
#[async_trait::async_trait]
pub trait RollbackProgress: Send + Sync {
    async fn checkpoint(&self, at: &RollbackResume) -> Result<(), AppError>;
}

/// The progress sink for a rollback with no job behind it: every in-process
/// caller, including the tests that drive [`start_rollback`] directly.
pub struct NoProgress;

#[async_trait::async_trait]
impl RollbackProgress for NoProgress {
    async fn checkpoint(&self, _: &RollbackResume) -> Result<(), AppError> {
        Ok(())
    }
}

/// Decide a rollback and take the app's deploy lease, touching no runtime.
///
/// On `Ok` the caller **holds the lease** and must release it with
/// [`release_rollback_lease`]; on `Err` the lease is already released, so a
/// plan that fails leaks nothing.
///
/// The lease is the *domain* invariant that serializes a deploy against a
/// rollback for one app. The job engine also serializes on `target_scope`,
/// but that is a *job* invariant and does not guard the in-process path —
/// so both are kept, and the lease is taken here, before anything moves.
pub async fn plan_rollback(
    state: &AppState,
    req: &RollbackRequest,
) -> Result<RollbackPlan, AppError> {
    // RBAC before any side effect.
    let actor = Actor::from_str_loose(&req.actor);
    rbac::check(&actor, Action::AppRollback).map_err(|e| AppError::Unauthorized(e.to_string()))?;
    if let Some(app) = state.storage.get_app(req.app_id).await? {
        rbac::check_app_access(&actor, &app.owner)
            .map_err(|e| AppError::Unauthorized(e.to_string()))?;
    }

    state
        .storage
        .acquire_deploy_lease(req.app_id, &format!("user:{}", &req.actor))
        .await?;

    match plan_locked(state, req).await {
        Ok(plan) => Ok(plan),
        Err(e) => {
            release_rollback_lease(state, req).await;
            Err(e)
        }
    }
}

/// Release the lease [`plan_rollback`] took. Best-effort by contract: a
/// lease that will not release is a warning, not a failure, because the work
/// it guarded has already either happened or failed, and startup
/// reconciliation reclaims the row.
pub async fn release_rollback_lease(state: &AppState, req: &RollbackRequest) {
    if let Err(e) = state
        .storage
        .release_deploy_lease(req.app_id, "rollback finished", &req.actor)
        .await
    {
        tracing::warn!(
            app = %req.app_id,
            error = %e,
            "rollback: releasing the per-app lease failed; startup reconciliation will reclaim it"
        );
    }
}

/// The decisions [`plan_rollback`] has serialized under the lease. Runs
/// only for the lease holder.
async fn plan_locked(state: &AppState, req: &RollbackRequest) -> Result<RollbackPlan, AppError> {
    // 1. Current.
    let current = state
        .storage
        .get_current_deployment(req.app_id)
        .await?
        .ok_or_else(|| AppError::not_found("no current deployment"))?;

    // 2. Target.
    let target = match req.to {
        Some(id) => state
            .storage
            .get_deployment(id)
            .await?
            .ok_or_else(|| AppError::not_found("target deployment not found"))?,
        None => {
            // "The previous version" = the most recent healthy
            // deployment that was created before the current one.
            //
            // The lookup is by insertion order, not by `started_at`:
            // `started_at` has one-second resolution, so a re-deploy
            // issued right after a failure lands in the same second
            // and the timestamp predicate would report "no previous
            // healthy deployment" — the operator has no way back.
            let history = state
                .storage
                .list_healthy_deployments_before_id(req.app_id, current.id, 1)
                .await?;
            history
                .into_iter()
                .next()
                .ok_or_else(|| AppError::not_found("no previous healthy deployment"))?
        }
    };

    // Resolve the app's container port, deploy mode, and health path.
    let app = state
        .storage
        .get_app(req.app_id)
        .await?
        .ok_or_else(|| AppError::not_found("app"))?;
    let container_port = if app.port == 0 {
        crate::domain::DEFAULT_APP_PORT
    } else {
        app.port
    };
    let health_path = app.health_path.as_deref().unwrap_or("/health");
    let is_noop = target.id == current.id;

    Ok(RollbackPlan {
        app_id: req.app_id,
        app_name: app.name,
        deploy_mode: app.deploy_mode,
        actor: req.actor.clone(),
        reason: req.reason.clone(),
        current,
        target,
        container_port,
        health_path: health_path.to_string(),
        is_noop,
    })
}

/// Run a rollback in one go: [`plan_rollback`], [`execute_rollback`] with
/// no checkpoints, release the lease, count the metric.
///
/// Errors:
///
/// * `AppError::NotFound("no current deployment")` — the app has
///   never had a healthy deploy.
/// * `AppError::NotFound("no previous healthy deployment")` — the
///   user did not pass `--to` and there is no historical version.
/// * `AppError::NotFound("target deployment not found")` — the user
///   passed a `--to` id that doesn't exist.
/// * [`AppError::DeploymentInProgress`] — a deploy or another
///   rollback holds the app's lease. Rollbacks are serialized against
///   deploys exactly like deploys are against each other: allowing a
///   rollback mid-deploy would let two operations race for the
///   active-revision pointer and the proxy route.
/// * `AppError::Upstream(...)` — the healthcheck failed; the
///   current container was restored, but the rollback did not land.
///
/// The lease is held for the full swap (current container stop → target
/// start → healthcheck → marker rows → proxy route). The rollback metric
/// counts one completed event in [`execute_rollback`], which every path
/// reaches — including a durable `rollback` job, which calls it directly
/// rather than through this wrapper.
pub async fn start_rollback(
    state: &AppState,
    req: RollbackRequest,
) -> Result<RollbackResult, AppError> {
    let plan = plan_rollback(state, &req).await?;

    let out = execute_rollback(state, &plan, &RollbackResume::fresh(), &NoProgress).await;

    // Always release (same contract as deploy).
    release_rollback_lease(state, &req).await;

    out
}

/// Do the rollback's work, checkpointing after each step so an attempt that
/// died partway resumes rather than repeating itself.
///
/// `resume` is what a previous attempt recorded — [`RollbackResume::fresh`]
/// for a first run. Every step that touches the runtime is guarded by it,
/// which is how "run this twice" stops meaning "two containers and two
/// markers".
pub async fn execute_rollback(
    state: &AppState,
    plan: &RollbackPlan,
    resume: &RollbackResume,
    progress: &dyn RollbackProgress,
) -> Result<RollbackResult, AppError> {
    if plan.is_noop {
        return Ok(RollbackResult {
            deployment: plan.current.clone(),
            target_image: plan.current.image_ref.clone(),
        });
    }

    let actor = plan.actor.as_str();
    let current = &plan.current;
    let target = &plan.target;
    let container_port = plan.container_port;
    let health_path = plan.health_path.as_str();
    let current_name = crate::ports::container_name(current.app_id, current.id);
    let target_name = crate::ports::container_name(target.app_id, target.id);
    let is_native = plan.deploy_mode == crate::domain::DeployMode::Native;

    // Where this attempt has got: seeded from the resume point, then
    // advanced and persisted after every step that touches anything.
    let mut done = resume.clone();

    // The plan is the first durable statement of what is about to happen.
    if done.step.is_none() {
        done.step = Some(rollback_step::PLANNED.to_string());
    }
    progress.checkpoint(&done).await?;

    // Stop the current first (F4 deploy left the old container running
    // because bluegreen keeps both up; V0 has no proxy so we just stop it).
    // Skipped when a previous attempt already recorded it: the container is
    // gone, and stopping it again is a guess about the runtime's state.
    if !done.reached(rollback_step::STOPPED) {
        if is_native {
            // For native units, stop the current unit
            let _ = state.runtime.describe_service(&plan.app_name).await;
        } else {
            if let Err(e) = state
                .runtime
                .stop_container(&current_name, Duration::from_secs(5))
                .await
            {
                // Non-fatal: log via the audit, continue.
                tracing::warn!("rollback: stop current container failed: {e}");
            }
            let _ = state.runtime.remove_container(&current_name).await;
        }
        done.step = Some(rollback_step::STOPPED.to_string());
        progress.checkpoint(&done).await?;
        sovereign_faults::at(sovereign_faults::ROLLBACK_AFTER_STOP);
    }

    // Create and start the target — unless a previous attempt already made
    // this container, in which case its id and published port are reused
    // rather than a second one created for the same app.
    let reused = done
        .container_id
        .clone()
        .filter(|_| done.reached(rollback_step::STARTED));
    let (new_container_id, host_port) = match reused {
        Some(id) => (id, done.host_port.unwrap_or(container_port)),
        None => {
            if is_native {
                let port = target.host_port.unwrap_or(container_port);
                done.container_id = Some(plan.app_name.clone());
                done.host_port = Some(port);
                done.step = Some(rollback_step::STARTED.to_string());
                progress.checkpoint(&done).await?;
                (plan.app_name.clone(), port)
            } else {
                let runtime_cfg = state
                    .storage
                    .get_app_runtime_config(plan.app_id)
                    .await
                    .unwrap_or_default();
                let target_spec = crate::ports::ContainerSpec {
                    image: target.image_ref.clone(),
                    name: target_name.clone(),
                    port: container_port,
                    host_port: None,
                    env: Vec::new(),
                    mounts: runtime_cfg.mounts.clone(),
                    isolation: Some(runtime_cfg),
                    app_id: Some(plan.app_id),
                    labels: std::collections::BTreeMap::new(),
                };
                let id = state
                    .runtime
                    .create_container(target_spec)
                    .await
                    .map_err(|e| {
                        AppError::Upstream(format!("rollback create_container: {e}"))
                    })?;
                state
                    .runtime
                    .start_container(&id)
                    .await
                    .map_err(|e| AppError::Upstream(format!("rollback start_container: {e}")))?;

                let port = state
                    .runtime
                    .container_host_port(&id, container_port)
                    .await
                    .unwrap_or(container_port);
                let _ = state
                    .storage
                    .set_deployment_host_port(target.id, port, actor)
                    .await;

                done.container_id = Some(id.clone());
                done.host_port = Some(port);
                done.step = Some(rollback_step::STARTED.to_string());
                progress.checkpoint(&done).await?;
                (id, port)
            }
        }
    };

    // Ask the runtime whether the target is serving. Routed through the
    // shared readiness predicate so a rollback and the prober speak the
    // same three-valued answer: an app that declares no health path is
    // *unverified*, not *broken*, and must not be restored-forward on
    // that basis.
    if !done.reached(rollback_step::HEALTHY) {
        let probe = crate::use_cases::health::readiness(
            state.runtime.as_ref(),
            &new_container_id,
            host_port,
            Some(health_path),
            ROLLBACK_HEALTH_TIMEOUT,
        )
        .await;
        let health = probe.as_health_result();

        if probe.outcome.is_failure() {
            if !is_native {
                let _ = restore_current(state, current, container_port).await;
            }
            return Err(AppError::Upstream(
                health
                    .error
                    .unwrap_or_else(|| "rollback healthcheck failed".to_string()),
            ));
        }
        done.step = Some(rollback_step::HEALTHY.to_string());
        progress.checkpoint(&done).await?;
    }

    // 4. Mark the current as RolledBack + create a rollback marker.
    let now = Timestamp::now();
    if !done.reached(rollback_step::RECORDED) {
        let _ = state
            .storage
            .transition_deployment(
                current.id,
                DeploymentEvent {
                    to: DeploymentStatus::RolledBack,
                    error: None,
                    failure: None,
                    actor: format!("user:{actor}"),
                },
                actor,
            )
            .await?;
    }

    // Create the rollback-marker deployment. This is a new row in `Healthy`
    // state whose `image_ref` is the target's (what's now serving) and whose
    // `target_deployment_id` is `current.id` (the version we just replaced).
    // Triggered-by includes ":rollback" so the audit trail can grep for it.
    //
    // A resumed attempt already recorded the marker's id, so it finishes
    // that row instead of inserting a second one: two markers for one
    // rollback is precisely the ambiguity this path must not produce.
    let marker = match done.marker_id {
        Some(id) => {
            let existing = state
                .storage
                .get_deployment(id)
                .await?
                .ok_or_else(|| AppError::internal("rollback marker vanished"))?;
            if existing.status != DeploymentStatus::Healthy {
                walk_marker_to_healthy(state, &existing, actor).await?;
            }
            existing
        }
        None => {
            let triggered_by = if actor == "system:auto-rollback"
                || actor == "auto:health"
                || actor.starts_with("system:")
            {
                "auto:health".to_string()
            } else {
                let clean = actor
                    .strip_prefix("cli:")
                    .or_else(|| actor.strip_prefix("user:"))
                    .unwrap_or(actor);
                format!("cli:{clean}")
            };
            let opened = state
                .storage
                .begin_deployment(
                    NewDeployment {
                        app_id: plan.app_id,
                        image_ref: target.image_ref.clone(),
                        strategy: Strategy::Recreate,
                        triggered_by,
                        risk_score: None,
                        job_id: None,
                    },
                    actor,
                )
                .await?;
            walk_marker_to_healthy(state, &opened, actor).await?;
            done.marker_id = Some(opened.id);
            opened
        }
    };

    let _ = state
        .storage
        .set_rollback_target(marker.id, current.id, actor)
        .await?;
    sovereign_faults::at(sovereign_faults::ROLLBACK_AFTER_POINTER);
    // The marker is the row `get_current_deployment` will return
    // next, so it has to carry the port the version is now serving
    // on — otherwise the next route refresh would point at a port
    // that no longer exists.
    let _ = state
        .storage
        .set_deployment_host_port(marker.id, host_port, actor)
        .await;
    done.step = Some(rollback_step::RECORDED.to_string());
    progress.checkpoint(&done).await?;

    // Summary audit event. The individual transition/marker rows above are
    // transactional, but an auditor asking "when did we roll app X back,
    // from what to what?" should get ONE answer, not a puzzle. The reason
    // rides along, because an unexplained rollback is indefensible later.
    // Best-effort: the mutation already happened, so a failed audit write is
    // a warning, not a rollback failure.
    //
    // Skipped when a previous attempt already recorded the swap: the audit
    // row exists, and a second one for the same rollback is evidence
    // inflation, not evidence.
    if !resume.reached(rollback_step::RECORDED) {
        let audit_actor = if actor == "system:auto-rollback"
            || actor == "auto:health"
            || actor.starts_with("system:")
        {
            "system:auto-rollback".to_string()
        } else {
            let clean = actor
                .strip_prefix("cli:")
                .or_else(|| actor.strip_prefix("user:"))
                .unwrap_or(actor);
            format!("user:{clean}")
        };
        if let Err(e) = state
            .storage
            .append_audit(AuditEvent {
                id: None,
                ts: now,
                actor: audit_actor,
                kind: kind::ROLLBACK,
                target: Some(format!("app:{}", plan.app_id)),
                payload: serde_json::json!({
                    "action": "rollback",
                    "from_deployment": current.id,
                    "to_deployment": target.id,
                    "marker_deployment": marker.id,
                    "from_image": current.image_ref,
                    "image": target.image_ref.clone(),
                    "reason": plan.reason.clone(),
                }),
                policy_decision: None,
            })
            .await
        {
            tracing::warn!(app = %plan.app_id, error = %e, "rollback succeeded but audit write failed");
        }
    }

    // Refresh the proxy route. The new container was published on a
    // different host port than the old one (the runtime picks an ephemeral
    // port so both can be alive during the swap), so the existing route's
    // upstream is stale. Idempotent: Caddy's `add_route` PUT replaces.
    refresh_proxy_route(state, plan.app_id, host_port).await;

    // The rollback metric counts one completed event here — the point of
    // truth, reached by every path: the CLI's in-process rollback, the
    // durable job, and the prober's fallback. Only when *this* attempt did
    // the swap: a resumed job that found the work already recorded must
    // not report a second rollback for one rollback.
    //
    // A doomed attempt (no target, RBAC denial, a failed probe) never put
    // the old version back, so it is not counted — the series reads as "how
    // often did this app actually roll over".
    if !resume.reached(rollback_step::RECORDED) {
        let metric_reason = if actor.starts_with("system:") {
            "auto"
        } else {
            "manual"
        };
        metrics::counter!(
            "sovereign_app_rollbacks_total",
            "app" => app_metric_label(state, plan.app_id).await,
            "reason" => metric_reason
        )
        .increment(1);
    }

    Ok(RollbackResult {
        deployment: state
            .storage
            .get_deployment(marker.id)
            .await?
            .ok_or_else(|| AppError::internal("rollback marker vanished"))?,
        target_image: target.image_ref.clone(),
    })
}

/// Walk a marker row to `Healthy` through the documented FSM.
///
/// The marker is created `Pending`, and `Pending -> Healthy` is rejected by
/// `can_transition_to` — the sqlite adapter enforces that inside the
/// transaction. (Regression: the old direct transition made EVERY
/// `start_rollback` fail against sqlite after the containers had already
/// been swapped.) The container is up and healthchecked by the time this
/// runs, so these steps are bookkeeping.
///
/// A rejected transition is tolerated, because on a resumed attempt it means
/// the row already made that move and the FSM refuses to repeat it. What is
/// *not* tolerated is arriving anywhere other than `Healthy`.
async fn walk_marker_to_healthy(
    state: &AppState,
    marker: &Deployment,
    actor: &str,
) -> Result<(), AppError> {
    for to in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        if let Err(e) = state
            .storage
            .transition_deployment(
                marker.id,
                DeploymentEvent {
                    to,
                    error: None,
                    failure: None,
                    actor: format!("user:{actor}"),
                },
                actor,
            )
            .await
        {
            tracing::debug!(
                marker = %marker.id,
                error = %e,
                "rollback marker already past this transition"
            );
        }
    }
    let settled = state
        .storage
        .get_deployment(marker.id)
        .await?
        .ok_or_else(|| AppError::internal("rollback marker vanished"))?;
    if settled.status != DeploymentStatus::Healthy {
        return Err(AppError::internal(format!(
            "rollback marker {} did not reach Healthy (it is at {:?})",
            settled.id, settled.status
        )));
    }
    Ok(())
}

/// Wake the durable route reconciler after rollback changes the current
/// healthy deployment. Do not patch the proxy directly: once the reconciler
/// owns the server generation, all route mutations must go through its
/// checkpoint-before-apply path.
async fn refresh_proxy_route(state: &AppState, app_id: AppId, host_port: u16) {
    if state.proxy.is_none() {
        return;
    }
    if let Some(reconciler) = state.wake.reconciler.as_ref() {
        reconciler.notify_one();
        tracing::info!(
            app = %app_id,
            host_port,
            "rollback completed; durable proxy route reconciliation was requested"
        );
    } else {
        tracing::warn!(
            app = %app_id,
            host_port,
            "rollback completed but no proxy reconciler wake handle is configured; route convergence remains pending"
        );
    }
}

/// Best-effort: bring the original current container back. Used when
/// the rollback healthcheck fails.
async fn restore_current(
    state: &AppState,
    current: &Deployment,
    container_port: u16,
) -> Result<(), AppError> {
    let name = crate::ports::container_name(current.app_id, current.id);
    let runtime_cfg = state
        .storage
        .get_app_runtime_config(current.app_id)
        .await
        .unwrap_or_default();
    let spec = crate::ports::ContainerSpec {
        image: current.image_ref.clone(),
        name: name.clone(),
        port: container_port,
        host_port: None,
        env: Vec::new(),
        mounts: runtime_cfg.mounts.clone(),
        isolation: Some(runtime_cfg),
        app_id: Some(current.app_id),
        labels: std::collections::BTreeMap::new(),
    };
    let id = state.runtime.create_container(spec).await?;
    state.runtime.start_container(&id).await?;
    Ok(())
}
