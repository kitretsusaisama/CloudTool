// The daemon's built-in job kinds — §8.3's *periodic* trigger class.
//
// Before the orchestrator, each of these was a hand-spawned loop in
// `commands_daemon.rs`: sleep, do the thing, log a warning if it failed,
// repeat. Running it as a job changes three things that all matter:
//
//   * the intent is durable. A daemon that dies mid-sweep leaves a row
//     saying so, and the next start resumes from the checkpoint or the
//     next slot instead of guessing;
//   * the failure is recorded, not a `warn!` line nobody reads. Retryable
//     work gets a backoff and a bounded budget; work that runs out of
//     attempts ends in a state an operator can list with `sovereign job`;
//   * the cadence survives a restart, because it lives in the `schedule`
//     row rather than in a `sleep()` that a crash resets to zero.
//
// What does *not* change is the work itself: every handler here calls the
// same use-case function the old loop called, with the same arguments.
// `reconcile_once`, `sweep_certificate_renewals`, `prune_once` and
// `ProberSupervisor::reconcile` are the units of behavior, and their tests
// (in `sovereign-core` and `sovereign-storage-sqlite`) are unchanged — the
// engine is a new *caller*, not a new implementation.
//
// All four kinds are convergent: the correct response to "did that
// already happen?" is to run the convergence again, so each handler also
// implements `inspect` by re-running. That is not a shortcut — an
// inspection exists to resolve an *unknown external effect*, and for a
// job whose every effect is idempotent by construction, re-deriving and
// re-applying the intent is precisely the observation. A job that cannot
// say that about itself (a deploy, in slice 1-B) must write a real
// `inspect`, and the default implementation parks it for an operator
// rather than reissuing blindly.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use sovereign_core::domain::{
    job_kind, AppStatus, BackupRestoreJobParams, DeployJobParams, DeploymentEvent, DeploymentStatus,
    NewDeployment, NewJob, NewRemoteDeploymentSaga, NewSchedule, PreviewJobParams,
    RemoteDeployPhase, RemoteDeployRuntimePolicy, RemoteDeploySpec, RollbackJobParams,
    SecretStatus, SelfUpdateJobParams,
    ServerId, ServerRole, ServerStatus, Strategy, Timestamp, PROTOCOL_VERSION,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{
    container_name, CertificateStorePort, Fenced, JobPort, ProxyPort, ProxyStatePort, Sha256,
    SecretsPort, StoragePort, UpdateChannel, UpdatePort,
};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::auto_rollback::ProberSupervisor;
use sovereign_core::use_cases::orchestrator::{
    Engine, EngineConfig, HandlerResult, JobContext, JobHandler, JobFailure,
};
use sovereign_core::use_cases::preview::{
    execute_preview_down, execute_preview_up, reap_due, NoPreviewDownProgress,
    PreviewDownProgress, PreviewDownResume, PreviewProgress, PreviewResume,
};
use sovereign_core::use_cases::reconcile::{
    sweep_certificate_renewals, ReconcileConfig, ReconcileOutcome, RoutingReconciler,
};
use sovereign_core::use_cases::retention;
use sovereign_core::use_cases::rollback::{
    execute_rollback, plan_rollback, release_rollback_lease, RollbackProgress, RollbackRequest,
    RollbackResume,
};

/// How often the routing table converges. The reconciler's own default
/// tick, so moving the work onto a schedule does not change how long a
/// domain edit takes to reach the engine.
pub fn route_reconcile_secs() -> i64 {
    ReconcileConfig::default().interval.as_secs() as i64
}

/// How often the prober set is reconciled against the inventory. Same
/// reasoning: the supervisor's own default.
pub fn health_probe_secs() -> i64 {
    ProberSupervisor::new(sovereign_core::use_cases::auto_rollback::ProberConfig::default())
        .reconcile_interval
        .as_secs() as i64
}

/// Certificate renewals are checked every six hours. The renewal window is
/// twenty days (§4.3 of the hosting blueprint), so this is ~80 chances per
/// certificate to notice it — and the sweep is a bounded inventory read,
/// which is why it can afford to be more frequent than a day.
pub const CERTS_RENEW_SECS: i64 = 6 * 3600;

/// The retention horizon, in slots. One prune a day, like the loop it
/// replaced; `retention::default_cutoff` decides what "old" means.
pub const RETENTION_PRUNE_SECS: i64 = 24 * 3600;

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `routes.reconcile` — one convergence tick of the routing table.
pub struct RouteReconcileHandler {
    reconciler: RoutingReconciler,
}

impl RouteReconcileHandler {
    pub fn new(
        storage: Arc<dyn StoragePort>,
        route_state: Arc<dyn ProxyStatePort>,
        proxy: Arc<dyn ProxyPort>,
    ) -> Self {
        Self {
            reconciler: RoutingReconciler::new(
                storage,
                route_state,
                proxy,
                ReconcileConfig::default(),
            ),
        }
    }
}

#[async_trait]
impl JobHandler for RouteReconcileHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let outcome = self.reconciler.reconcile_once().await?;
        Ok(Some(json!({
            "outcome": describe(&outcome),
            "routes": route_count(&outcome),
        })))
    }

    /// Converging twice is the same as converging once: the derive reads the
    /// inventory, the apply delivers the whole set atomically, and the
    /// verification compares the engine's own observation.
    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        "routes.reconcile"
    }
}

fn describe(outcome: &ReconcileOutcome) -> &'static str {
    match outcome {
        ReconcileOutcome::NothingToDo => "nothing_to_do",
        ReconcileOutcome::InSync { .. } => "in_sync",
        ReconcileOutcome::Applied { .. } => "applied",
    }
}

fn route_count(outcome: &ReconcileOutcome) -> u64 {
    match outcome {
        ReconcileOutcome::Applied { routes, .. } => *routes as u64,
        _ => 0,
    }
}

/// `certs.renew` — one pass of the renewal-window sweep.
pub struct CertsRenewHandler {
    certs: Arc<dyn CertificateStorePort>,
}

impl CertsRenewHandler {
    pub fn new(certs: Arc<dyn CertificateStorePort>) -> Self {
        Self { certs }
    }
}

#[async_trait]
impl JobHandler for CertsRenewHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let moved = sweep_certificate_renewals(self.certs.as_ref(), Timestamp::now()).await?;
        let issuer = sovereign_core::use_cases::cert_issuance::LocalInternalIssuer;
        let issued = sovereign_core::use_cases::cert_issuance::drive_cert_issuance(
            self.certs.as_ref(),
            &issuer,
            false,
            false,
            "daemon:certs.renew",
        )
        .await?;
        Ok(Some(json!({ "marked_renewal_due": moved, "issued_or_renewed": issued })))
    }

    /// The sweep's effect is a durable state change on our own row, not an
    /// external call: re-running it either finds the certificate already
    /// marked or marks it.
    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        "certs.renew"
    }
}

/// `health.probe` — reconcile the prober set with the inventory. The
/// per-app watchers the supervisor starts are not jobs: they are
/// long-lived observers, and `ProberSupervisor::shutdown` is what stops
/// them when the daemon drains.
pub struct HealthProbeHandler {
    supervisor: ProberSupervisor,
    state: AppState,
}

impl HealthProbeHandler {
    pub fn new(supervisor: ProberSupervisor, state: AppState) -> Self {
        Self { supervisor, state }
    }
}

#[async_trait]
impl JobHandler for HealthProbeHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        self.supervisor.reconcile(&self.state).await?;
        Ok(Some(json!({
            "probers": self.supervisor.running_apps().await.len(),
        })))
    }

    /// `reconcile` is idempotent by design (the supervisor says so), so the
    /// observation is the same call. A crash mid-reconcile leaves at worst a
    /// prober that never started, and this closes it.
    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        "health.probe"
    }
}

/// `retention.prune` — one bounded pass over the operational tables.
pub struct RetentionPruneHandler {
    storage: Arc<dyn StoragePort>,
}

impl RetentionPruneHandler {
    pub fn new(storage: Arc<dyn StoragePort>) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl JobHandler for RetentionPruneHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let cutoff = retention::default_cutoff(Timestamp::now());
        let report = retention::prune_once(self.storage.as_ref(), cutoff).await?;
        // The counts are the point of the row: `sovereign job show` on a
        // prune answers "what did the retention sweep actually remove",
        // which the old loop only ever wrote to a log line.
        let total = report.total();
        Ok(Some(json!({
            "removed": total,
            "detail": serde_json::to_value(report).map_err(|e| {
                JobFailure::permanent(format!("retention report could not be encoded: {e}"))
            })?,
        })))
    }

    /// A `DELETE` that was interrupted is simply continued.
    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        "retention.prune"
    }
}

// ---------------------------------------------------------------------------
// Deploy Handler
// ---------------------------------------------------------------------------

/// `deploy` — durable orchestrator handler for app deployments.
/// Runs step by step, checkpoints progress, and implements non-reissuing `inspect`.
pub struct DeployHandler {
    app_state: AppState,
    jobs: Arc<dyn JobPort>,
}

impl DeployHandler {
    pub fn new(app_state: AppState, jobs: Arc<dyn JobPort>) -> Self {
        Self { app_state, jobs }
    }
}

#[async_trait]
impl JobHandler for DeployHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;

        // 1. Resolve parameters from job checkpoint
        let params: DeployJobParams = match ctx.params.as_ref() {
            Some(p) => serde_json::from_value(p.clone()).map_err(|e| {
                JobFailure::permanent(format!("invalid deploy job params: {e}"))
            })?,
            None => {
                return Err(JobFailure::permanent("deploy job missing params"));
            }
        };

        let app = match self.app_state.storage.get_app(params.app_id).await {
            Ok(Some(a)) => a,
            Ok(None) => return Err(JobFailure::permanent("app not found")),
            Err(e) => return Err(JobFailure::retryable(format!("storage error: {e}"))),
        };

        let strategy = match params.strategy.as_deref() {
            Some("recreate") => Strategy::Recreate,
            _ => Strategy::BlueGreen,
        };

        // Determine image ref: from params or app
        let image_ref = params
            .image_ref
            .clone()
            .or_else(|| app.image_ref.clone())
            .ok_or_else(|| JobFailure::permanent("neither deploy params nor app has image_ref"))?;

        // P23: authoritative worker-side enforcement. Any policy storage,
        // compilation, timeout, or audit failure is fail-closed; the CLI
        // preflight is UX only and is not a security boundary.
        crate::commands_policy::enforce_deploy(
            &self.app_state.db_path, &app, &image_ref, app.env,
            &format!("job:{}", ctx.job_id), params.policy_warn_allow,
            self.app_state.secrets.as_deref(), None,
        ).await.map_err(JobFailure::permanent)?;

        // Checkpoint: resolved
        let checkpoint_resolved = json!({
            "step": "resolved",
            "app_id": params.app_id,
            "image_ref": image_ref,
            "strategy": strategy,
        });
        let progress_writer = ctx.progress_writer();
        progress_writer.save_progress(&checkpoint_resolved).await
            .map_err(JobFailure::from)?;
        ctx.check_cancel().await?;

        // Build deploy request
        let req = sovereign_core::use_cases::deploy::DeployRequest {
            app_id: params.app_id,
            image_ref: Some(image_ref),
            strategy,
            wait: true,
            job_id: Some(ctx.job_id),
            progress: Some(progress_writer.clone()),
            actor: format!("job:{}", ctx.job_id),
        };

        // Execute deploy use case
        let deploy_result = sovereign_core::use_cases::deploy::start_deploy(&self.app_state, req).await;
        enqueue_route_reconcile_after_mutation(
            &self.jobs, &self.app_state, &format!("routes-after-deploy:{}", ctx.job_id),
        ).await;
        match deploy_result {
            Ok(res) => {
                // If git commit was part of deploy, record it in git_source as deployed commit
                if let Some(commit) = &params.commit {
                    let prev_commit = self
                        .app_state
                        .storage
                        .get_git_source(params.app_id)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|s| s.last_deployed_commit);
                    let _ = self
                        .app_state
                        .storage
                        .record_deployed_commit(
                            params.app_id,
                            prev_commit.as_deref(),
                            commit,
                            Timestamp::now(),
                        )
                        .await;
                }

                let checkpoint_promoted = json!({
                    "step": "promoted",
                    "deployment_id": res.deployment.id,
                    "url": res.url,
                    "status": res.deployment.status,
                });
                progress_writer.save_progress(&checkpoint_promoted).await
                    .map_err(JobFailure::from)?;

                Ok(Some(json!({
                    "deployment_id": res.deployment.id,
                    "url": res.url,
                    "status": res.deployment.status,
                })))
            }
            Err(e) => {
                match &e {
                    AppError::Validation(_) | AppError::NotFound(_) => Err(JobFailure::permanent(e.to_string())),
                    AppError::Upstream(_) => {
                        // If failure occurred during swap / external call, could be ambiguous or retryable
                        Err(JobFailure::ambiguous(e.to_string()))
                    }
                    _ => Err(JobFailure::retryable(e.to_string())),
                }
            }
        }
    }

    /// `inspect` reads the state of the deployment/runtime without reissuing the deploy.
    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        if let Some(progress) = &ctx.progress {
            if let Some(dep_id_val) = progress.get("deployment_id").and_then(|v| v.as_str()) {
                if let Ok(dep_uuid) = uuid::Uuid::parse_str(dep_id_val) {
                    let dep_id = sovereign_core::domain::DeploymentId::from(dep_uuid);
                    if let Ok(Some(dep)) = self.app_state.storage.get_deployment(dep_id).await {
                        if dep.status == sovereign_core::domain::DeploymentStatus::Healthy {
                            return Ok(Some(json!({
                                "inspected": true,
                                "deployment_id": dep.id,
                                "status": dep.status,
                            })));
                        } else if dep.status == sovereign_core::domain::DeploymentStatus::Failed {
                            return Err(JobFailure::permanent(format!(
                                "deployment {} failed during execution",
                                dep.id
                            )));
                        }
                    }
                }
            }
        }
        Err(JobFailure::needs_operator(
            "deploy in ambiguous state cannot be automatically verified; operator attention required",
        ))
    }

    fn name(&self) -> &'static str {
        job_kind::DEPLOY
    }
}

// ---------------------------------------------------------------------------
// Build Handler (Phase 04)
// ---------------------------------------------------------------------------

/// `build`   executes an on-host sandboxed OCI build via BuildPort.
pub struct BuildHandler {
    app_state: AppState,
    builder: Arc<dyn sovereign_core::ports::build::BuildPort>,
}

impl BuildHandler {
    pub fn new(app_state: AppState, builder: Arc<dyn sovereign_core::ports::build::BuildPort>) -> Self {
        Self { app_state, builder }
    }
}

#[async_trait]
impl JobHandler for BuildHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;

        let params: sovereign_core::domain::BuildJobParams = ctx
            .params.as_ref().and_then(|v| serde_json::from_value(v.clone()).ok())
            .ok_or_else(|| JobFailure::permanent("invalid build job parameters"))?;

        let build_id = sovereign_core::domain::BuildId::new();
        let engine_info = self.builder.probe().await.map_err(|e| {
            JobFailure::permanent(format!("no build engine available: {e}"))
        })?;

        let network_policy = params
            .network
            .as_deref()
            .and_then(sovereign_core::ports::build::BuildNetwork::parse)
            .unwrap_or(sovereign_core::ports::build::BuildNetwork::Registry);

        let new_record = sovereign_core::domain::NewBuildRecord {
            id: build_id,
            app_id: params.app_id,
            job_id: Some(ctx.job_id),
            commit_sha: params.commit_sha.clone(),
            repo_url: params.repo_url.clone(),
            subpath: params.subpath.clone(),
            dockerfile: params.dockerfile.clone(),
            engine_kind: engine_info.kind,
            engine_version: engine_info.version.clone(),
            rootless: engine_info.rootless,
            network_policy,
            started_at: Timestamp::now(),
        };

        let _ = self.app_state.storage.insert_build_record(new_record).await;

        let commit_short = if params.commit_sha.len() >= 8 { &params.commit_sha[..8] } else { &params.commit_sha };
        let image_tag = format!("sovereign-app-{}:{}", params.app_id, commit_short);

        let req = sovereign_core::ports::build::BuildRequest {
            app_id: params.app_id,
            context_dir: std::path::PathBuf::from("."),
            dockerfile: params.dockerfile.clone(),
            build_args: std::collections::BTreeMap::new(),
            target: None,
            network: network_policy,
            resources: sovereign_core::ports::build::BuildResources::default(),
            labels: std::collections::BTreeMap::new(),
            image_tag: image_tag.clone(),
        };

        match self.builder.build(&req).await {
            Ok(outcome) => {
                let _ = self.app_state.storage.update_build_record_state(
                    build_id,
                    sovereign_core::domain::BuildState::Succeeded,
                    Some(outcome.digest.as_str()),
                    None,
                    Some(&outcome.log_excerpt),
                    Some(Timestamp::now()),
                ).await;

                Ok(Some(json!({
                    "build_id": build_id.to_string(),
                    "image_tag": outcome.image_ref,
                    "digest": outcome.digest.as_str(),
                })))
            }
            Err(e) => {
                let err_str = e.to_string();
                let _ = self.app_state.storage.update_build_record_state(
                    build_id,
                    sovereign_core::domain::BuildState::Failed,
                    None,
                    Some(&err_str),
                    None,
                    Some(Timestamp::now()),
                ).await;

                Err(JobFailure::retryable(err_str))
            }
        }
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        if let Some(progress) = &ctx.progress {
            if let Some(tag) = progress.get("image_tag").and_then(|v| v.as_str()) {
                if let Ok(Some(digest)) = self.builder.image_digest(tag).await {
                    return Ok(Some(json!({
                        "inspected": true,
                        "image_tag": tag,
                        "digest": digest.as_str(),
                    })));
                }
            }
        }
        Err(JobFailure::needs_operator("build image not found during inspection"))
    }

    fn name(&self) -> &'static str {
        job_kind::BUILD
    }
}
// ---------------------------------------------------------------------------
// Git Poll Handler
// ---------------------------------------------------------------------------

/// `git.poll` — polls git sources configured for periodic checking and enqueues deploys on new commits.
pub struct GitPollHandler {
    app_state: AppState,
    jobs: Arc<dyn JobPort>,
}

impl GitPollHandler {
    pub fn new(app_state: AppState, jobs: Arc<dyn JobPort>) -> Self {
        Self { app_state, jobs }
    }
}

#[async_trait]
impl JobHandler for GitPollHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;

        let sources = self
            .app_state
            .storage
            .list_pollable_sources()
            .await
            .map_err(|e| JobFailure::retryable(format!("failed to list pollable git sources: {e}")))?;

        let mut enqueued = 0;
        let now = Timestamp::now();

        for source in sources {
            ctx.check_cancel().await?;

            // Resolve secret if configured
            let ssh_key = if let Some(secret_ref) = &source.key_secret_ref {
                if let Some(secrets) = &self.app_state.secrets {
                    let secrets_list = self
                        .app_state
                        .storage
                        .list_secrets(source.app_id)
                        .await
                        .unwrap_or_default();
                    if let Some(sec) = secrets_list
                        .iter()
                        .find(|s| &s.key == secret_ref && s.status == sovereign_core::domain::SecretStatus::Active)
                    {
                        secrets.decrypt(&sec.ciphertext).ok()
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let remote_refs = match sovereign_git::ls_remote(&source.repo_url, ssh_key.as_deref()) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(repo = %source.repo_url, error = %e, "git.poll ls_remote failed");
                    continue;
                }
            };

            let matched = remote_refs.iter().find_map(|(r_name, r_sha)| {
                if r_name == &source.git_ref || r_name == &format!("refs/heads/{}", source.git_ref) {
                    Some(r_sha.clone())
                } else {
                    None
                }
            });

            if let Some(observed_commit) = matched {
                let _ = self
                    .app_state
                    .storage
                    .record_observed_commit(
                        source.app_id,
                        source.last_observed_commit.as_deref(),
                        &observed_commit,
                        now,
                    )
                    .await;

                // If auto_pull enabled and new commit seen != last_deployed_commit
                if source.auto_pull
                    && source.last_deployed_commit.as_deref() != Some(&observed_commit)
                {
                    let params = DeployJobParams {
                        app_id: source.app_id,
                        image_ref: None,
                        strategy: Some("bluegreen".to_string()),
                        commit: Some(observed_commit.clone()),
                        repo: Some(source.repo_url.clone()),
                        source: "poll".to_string(),
                        policy_warn_allow: false,
                    };

                    let new_job = NewJob::new(job_kind::DEPLOY, "system:git.poll")
                        .scoped(format!("app:{}", source.app_id))
                        .idempotent(format!("deploy:{}:{}", source.app_id, observed_commit))
                        .attempts(1)
                        .params(serde_json::to_value(params).unwrap());

                    if (self.jobs.submit_job(new_job).await).is_ok() {
                        enqueued += 1;
                    }
                }
            }
        }

        Ok(Some(json!({
            "enqueued_deploys": enqueued,
        })))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        job_kind::GIT_POLL
    }
}

// ---------------------------------------------------------------------------
// Delivery Drain Handler (Outbox)
// ---------------------------------------------------------------------------

/// `delivery` — drains batches of queued platform events from `event_outbox`
/// to matching channel subscriptions, enforcing classification and retry/deadletter.
pub struct DeliveryHandler {
    app_state: AppState,
}

impl DeliveryHandler {
    pub fn new(app_state: AppState) -> Self {
        Self { app_state }
    }
}

#[async_trait]
impl JobHandler for DeliveryHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let now = Timestamp::now();

        // Claim a batch of up to 32 events with a 60-second lease
        let batch = self
            .app_state
            .storage
            .claim_outbox_batch(now, 60, 32)
            .await
            .map_err(|e| JobFailure::retryable(format!("claim outbox batch: {e}")))?;

        if batch.is_empty() {
            return Ok(Some(json!({ "delivered": 0 })));
        }

        let channels = self
            .app_state
            .storage
            .list_notifier_channels()
            .await
            .unwrap_or_default();
        let channel_map: std::collections::HashMap<uuid::Uuid, sovereign_core::ports::notifier::ChannelRecord> =
            channels.into_iter().map(|c| (c.id, c)).collect();

        let subscriptions = self
            .app_state
            .storage
            .list_outbox_subscriptions(None)
            .await
            .unwrap_or_default();

        let notifier = sovereign_notify::Notifier;
        let mut delivered_count = 0usize;

        for msg in batch {
            ctx.check_cancel().await?;

            // Find matching subscriptions
            let matching_subs: Vec<&sovereign_core::domain::OutboxSubscription> = subscriptions
                .iter()
                .filter(|s| {
                    if s.topic == "*" || s.topic == msg.topic {
                        true
                    } else if s.topic.ends_with(".*") {
                        let prefix = &s.topic[..s.topic.len() - 2];
                        msg.topic.starts_with(prefix)
                    } else {
                        false
                    }
                })
                .collect();

            if matching_subs.is_empty() {
                // Settle success directly if no active subscribers
                let _ = self
                    .app_state
                    .storage
                    .settle_outbox(msg.id, true, None, None, false, now)
                    .await;
                delivered_count += 1;
                continue;
            }

            let mut all_succeeded = true;
            let mut last_error = None;
            let mut should_deadletter = false;
            let mut retry_backoff = 30i64;

            for sub in matching_subs {
                let Some(ch) = channel_map.get(&sub.channel_id) else {
                    continue;
                };
                if !ch.enabled {
                    continue;
                }

                // Parse event body or format
                let parsed_val: serde_json::Value =
                    serde_json::from_str(&msg.payload_json).unwrap_or(serde_json::Value::Null);

                let event = sovereign_core::ports::notifier::NotifyEvent {
                    severity: match sub.min_severity.as_str() {
                        "critical" => sovereign_core::ports::notifier::NotifySeverity::Critical,
                        "warning" => sovereign_core::ports::notifier::NotifySeverity::Warn,
                        _ => sovereign_core::ports::notifier::NotifySeverity::Info,
                    },
                    title: format!("Event: {}", msg.topic),
                    body: msg.payload_json.clone(),
                    target: msg.correlation_id.clone(),
                    payload: parsed_val,
                    ts: now,
                };

                let res = notifier.deliver(ch, &event).await;
                let _ = self
                    .app_state
                    .storage
                    .log_notifier_delivery(
                        ch.id,
                        event.severity.as_str(),
                        &event.title,
                        &event.body,
                        event.target.as_deref(),
                        &res.status,
                        res.error_message.as_deref(),
                        res.latency_ms,
                    )
                    .await;

                if res.status != "ok" {
                    all_succeeded = false;
                    last_error = res.error_message;
                    if let Some(sovereign_core::domain::ErrorClass::Permanent) = res.class {
                        should_deadletter = true;
                    } else if let Some(sovereign_core::domain::ErrorClass::Ambiguous) = res.class {
                        // Ambiguous outcome treated conservatively
                        retry_backoff = 60;
                    }
                }
            }

            if all_succeeded {
                let _ = self
                    .app_state
                    .storage
                    .settle_outbox(msg.id, true, None, None, false, now)
                    .await;
                delivered_count += 1;
            } else if should_deadletter || msg.attempts >= 5 {
                let _ = self
                    .app_state
                    .storage
                    .settle_outbox(
                        msg.id,
                        false,
                        last_error.as_deref(),
                        None,
                        true,
                        now,
                    )
                    .await;
            } else {
                let next_try = now + Timestamp(retry_backoff * (msg.attempts.max(1)));
                let _ = self
                    .app_state
                    .storage
                    .settle_outbox(
                        msg.id,
                        false,
                        last_error.as_deref(),
                        Some(next_try),
                        false,
                        now,
                    )
                    .await;
            }
        }

        Ok(Some(json!({
            "delivered": delivered_count,
        })))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        job_kind::DELIVERY
    }
}

// ---------------------------------------------------------------------------
// Self-update Handler (Phase 06.3)
// ---------------------------------------------------------------------------

/// `self_update` — fetch, verify, stage, atomically swap, doctor, record.
///
/// This is the one job kind in the tree whose effect is *another
/// process*: it renames a file that is currently executing. The engine
/// gives us `run` (at-least-once, checkpointed) and `inspect` (did it
/// land?), and the whole design follows from that asymmetry.
pub struct SelfUpdateHandler {
    #[allow(dead_code)]
    app_state: AppState,
    update_port: Arc<dyn UpdatePort>,
}

impl SelfUpdateHandler {
    pub fn new(app_state: AppState, update_port: Arc<dyn UpdatePort>) -> Self {
        Self { app_state, update_port }
    }

    /// The running binary's path.
    fn running_binary(&self) -> Result<std::path::PathBuf, JobFailure> {
        std::env::current_exe()
            .map_err(|e| JobFailure::permanent(format!("cannot read current_exe: {e}")))
    }

    /// Resolve the job's durable intent from its submitted params. The
    /// params live in the checkpoint document under `params` (the engine
    /// owns that split, so a handler can never overwrite them).
    fn params_of(ctx: &JobContext) -> Result<SelfUpdateJobParams, JobFailure> {
        let raw = ctx.params.as_ref().ok_or_else(|| {
            JobFailure::permanent("self_update job missing params")
        })?;
        serde_json::from_value(raw.clone()).map_err(|e| {
            JobFailure::permanent(format!("invalid self_update job params: {e}"))
        })
    }

    /// The staging path an artifact lands on before it is swapped in.
    fn staging_path(target_version: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sovereign-new-{}", target_version))
    }

    /// The previous binary is kept next to the running one as `<exe>.old`,
    /// so a failed doctor (or a lost rollback record) still leaves the
    /// previous bytes recoverable.
    fn previous_binary(exe: &std::path::Path) -> std::path::PathBuf {
        let mut name = exe.as_os_str().to_os_string();
        name.push(".old");
        std::path::PathBuf::from(name)
    }

    /// Write the verified staged bytes to `<exe>.new`, set exec permissions
    /// and leave the swap to the caller as a single rename.
    async fn stage(exe: &std::path::Path, staging: &std::path::Path) -> Result<(), JobFailure> {
        let bytes = tokio::fs::read(staging)
            .await
            .map_err(|e| {
                JobFailure::retryable(format!(
                    "self_update: cannot read the staged artifact {}: {e}",
                    staging.display()
                ))
            })?;
        let tmp = exe.with_extension("new");
        tokio::fs::write(&tmp, &bytes)
            .await
            .map_err(|e| {
                JobFailure::retryable(format!(
                    "self_update: cannot stage {} -> {}: {e}",
                    tmp.display(),
                    e
                ))
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).await;
        }
        Ok(())
    }

    /// The `doctor_passed` checkpoint: run the **new** binary's doctor and
    /// only then settle.
    async fn run_doctor(
        &self,
        ctx: &JobContext,
        params: &SelfUpdateJobParams,
        exe: &std::path::Path,
        step: &str,
    ) -> HandlerResult {
        if step != "doctor_passed" {
            // The check runs the NEWLY installed binary — the path we just
            // overwrote — not this process, which is still the old image.
            if let Err(reason) = crate::commands_update::post_update_doctor(exe).await {
                return Err(JobFailure::needs_operator(format!(
                    "self_update: the new binary failed its post-update doctor ({reason}); \
                     the swap to {} left this host on an unverified build",
                    params.target_version
                )));
            }
            let cp =
                serde_json::json!({ "step": "doctor_passed", "to_version": params.target_version });
            if let Err(e) = ctx.save_progress(&cp).await {
                return Err(JobFailure::retryable(format!(
                    "self_update: cannot checkpoint the doctor: {e}"
                )));
            }
        }
        Ok(Some(serde_json::json!({
            "step": "doctor_passed",
            "to_version": params.target_version,
            "restart_required": true,
            "channel": params.channel,
        })))
    }
}

#[async_trait]
impl JobHandler for SelfUpdateHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;

        let params = SelfUpdateHandler::params_of(ctx)?;

        let exe = self.running_binary()?;
        let staging = SelfUpdateHandler::staging_path(&params.target_version);
        let channel = UpdateChannel::parse(&params.channel).unwrap_or(UpdateChannel::Stable);

        let progress = ctx
            .progress
            .clone()
            .unwrap_or_else(|| serde_json::json!({ "step": "fetched" }));
        let mut step = progress
            .get("step")
            .and_then(|v| v.as_str())
            .unwrap_or("fetched")
            .to_string();

        // Resume: a swap that already happened on an earlier attempt must
        // not be swapped twice — the retry goes straight to the doctor.
        if step != "swapped" {
            // 1. `fetched` — download + verify into staging.
            if step != "fetched" {
                let release = match self.update_port.latest(channel).await {
                    Ok(r) => r,
                    Err(e) => {
                        return Err(JobFailure::retryable(format!(
                            "self_update: cannot resolve channel '{}': {e}",
                            params.channel
                        )));
                    }
                };
                let sha = match self.update_port.fetch(&release, &params.target_triple, &staging).await {
                    Ok(s) => s,
                    Err(e) => {
                        return Err(JobFailure::retryable(format!(
                            "self_update: fetch failed: {e}"
                        )));
                    }
                };
                let cp = serde_json::json!({
                    "step": "fetched",
                    "to_version": params.target_version,
                    "sha256": sha.to_string(),
                });
                if let Err(e) = ctx.save_progress(&cp).await {
                    return Err(JobFailure::retryable(format!(
                        "self_update: cannot checkpoint the fetch: {e}"
                    )));
                }
                ctx.check_cancel().await?;
                step = "fetched".to_string();
            }

            // 2. `staged` — write the verified bytes to `<exe>.new`, set
            //    exec permissions, fsync.
            if step != "staged" {
                SelfUpdateHandler::stage(&exe, &staging).await?;
                let cp = serde_json::json!({
                    "step": "staged",
                    "to_version": params.target_version,
                    "staging": staging.display().to_string(),
                });
                if let Err(e) = ctx.save_progress(&cp).await {
                    return Err(JobFailure::retryable(format!(
                        "self_update: cannot checkpoint the staging: {e}"
                    )));
                }
                ctx.check_cancel().await?;
                step = "staged".to_string();
            }

            // `--no-swap` is preserved for staging only: the operator asked
            // for the bytes to be fetched and verified, not for the swap.
            if params.no_swap {
                return Ok(Some(serde_json::json!({
                    "step": "staged",
                    "to_version": params.target_version,
                    "restart_required": false,
                })));
            }

            // 3. `swapped` — atomic rename, previous binary kept as `<exe>.old`.
            if step != "swapped" {
                let previous = SelfUpdateHandler::previous_binary(&exe);
                if let Err(e) = tokio::fs::copy(&exe, &previous).await {
                    return Err(JobFailure::retryable(format!(
                        "self_update: cannot keep the previous binary at {}: {e}",
                        previous.display()
                    )));
                }
                if let Err(e) = sovereign_core::use_cases::update::atomic_swap(&staging, &exe).await {
                    return Err(JobFailure::retryable(format!(
                        "self_update: atomic swap failed: {e}"
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = tokio::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).await;
                }
                let cp = serde_json::json!({ "step": "swapped", "to_version": params.target_version });
                if let Err(e) = ctx.save_progress(&cp).await {
                    return Err(JobFailure::retryable(format!(
                        "self_update: cannot checkpoint the swap: {e}"
                    )));
                }
                ctx.check_cancel().await?;
                step = "swapped".to_string();
            }
        }

        // 4. `doctor_passed` — the NEW binary runs `doctor --level basic`.
        self.run_doctor(ctx, &params, &exe, &step).await
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let params = SelfUpdateHandler::params_of(ctx)?;
        let progress = ctx
            .progress
            .clone()
            .unwrap_or_else(|| serde_json::json!({ "step": "fetched" }));
        let step = progress
            .get("step")
            .and_then(|v| v.as_str())
            .unwrap_or("fetched")
            .to_string();

        if step != "swapped" && step != "doctor_passed" {
            // Inspection answers questions about a settled outcome, not a
            // mid-flight step — for those the operator cancels and lets the
            // retry resume from the checkpoint.
            return Err(JobFailure::needs_operator(format!(
                "self_update job is at step `{step}`; inspect answers settled outcomes only"
            )));
        }

        let exe = self.running_binary()?;
        let previous = SelfUpdateHandler::previous_binary(&exe);
        let has_previous = tokio::fs::metadata(&previous)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !has_previous {
            return Err(JobFailure::needs_operator(format!(
                "self_update: the previous binary is not recoverable at {}",
                previous.display()
            )));
        }

        let bytes = tokio::fs::read(&exe).await.map_err(|e| {
            JobFailure::retryable(format!("self_update: cannot read the running binary: {e}"))
        })?;
        let digest = Sha256::compute(&bytes).to_string();
        if let Some(recorded) = progress.get("sha256").and_then(|v| v.as_str()) {
            if digest != recorded {
                return Err(JobFailure::needs_operator(format!(
                    "self_update: the swap did not land: the running binary hashes to {digest}, \
                     not the verified {recorded}"
                )));
            }
        }

        Ok(Some(serde_json::json!({
            "step": step,
            "to_version": params.target_version,
            "previous_binary": previous.display().to_string(),
            "restart_required": true,
        })))
    }

    fn name(&self) -> &'static str {
        job_kind::SELF_UPDATE
    }
}

// ---------------------------------------------------------------------------
// Update Check Handler (06.4)
// ---------------------------------------------------------------------------

/// `update.check` — scheduled, report-only check against the manifest base.
/// Publishes `PlatformEvent::UpdateAvailable` and records evidence without auto-applying.
pub struct UpdateCheckHandler {
    app_state: AppState,
    update_port: Arc<dyn UpdatePort>,
}

impl UpdateCheckHandler {
    pub fn new(app_state: AppState, update_port: Arc<dyn UpdatePort>) -> Self {
        Self {
            app_state,
            update_port,
        }
    }
}

#[async_trait]
impl JobHandler for UpdateCheckHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        use sovereign_core::domain::PlatformEvent;
        use sovereign_core::ports::update::UpdatePolicyPort;

        ctx.check_cancel().await?;

        // 1. Read host policy
        let policy_port = sovereign_storage_sqlite::SqliteState::open(&self.app_state.db_path)
            .await
            .map_err(|e| JobFailure::retryable(format!("open db for update policy: {e}")))?;
        let policy = policy_port
            .policy()
            .await
            .map_err(|e| JobFailure::retryable(format!("read update policy: {e}")))?;

        let current_version = self
            .update_port
            .current_version()
            .await
            .map_err(|e| JobFailure::retryable(format!("current version check failed: {e}")))?
            .to_string();

        // 2. Fetch latest release on host's policy channel
        let release = self
            .update_port
            .latest(policy.channel)
            .await
            .map_err(|e| JobFailure::retryable(format!("update check manifest fetch failed: {e}")))?;

        // 3. If a newer version is available and not pinned/refused
        if release.version != current_version {
            let now = Timestamp::now();
            let dedupe_key = format!("update:{}:{}", release.version, policy.channel);
            let event = PlatformEvent::UpdateAvailable {
                current: current_version.clone(),
                available: release.version.clone(),
                channel: policy.channel.to_string(),
            };
            let payload = serde_json::to_string(&event).unwrap_or_default();

            // Enqueue platform event into the outbox
            let _ = self
                .app_state
                .storage
                .enqueue_outbox(
                    event.topic(),
                    &payload,
                    Some(&dedupe_key),
                    None,
                    now,
                )
                .await;

            tracing::info!(
                current = %current_version,
                available = %release.version,
                channel = %policy.channel,
                "update available detected by scheduled check"
            );

            Ok(Some(serde_json::json!({
                "update_available": true,
                "current": current_version,
                "available": release.version,
                "channel": policy.channel.to_string(),
            })))
        } else {
            Ok(Some(serde_json::json!({
                "update_available": false,
                "current": current_version,
            })))
        }
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }

    fn name(&self) -> &'static str {
        job_kind::UPDATE_CHECK
    }
}

// ---------------------------------------------------------------------------
// Rollback Handler (07.2)
// ---------------------------------------------------------------------------

/// `rollback` — the durable form of F5. The job row is the evidence: it
/// carries the target, the reason, and who asked, and the swap itself is
/// checkpointed step by step so a daemon that dies mid-rollback resumes
/// from the step it reached.
///
/// `run` plans first — RBAC, the deploy lease, target resolution, no
/// runtime side effects — then executes. `inspect` is **not** `run`: a
/// rollback whose outcome is unknown is never re-issued, because swapping a
/// running app twice is how an operator ends up with two containers and two
/// "rolled back" records that disagree about which one is live.
pub struct RollbackHandler {
    app_state: AppState,
    jobs: Arc<dyn JobPort>,
}

impl RollbackHandler {
    pub fn new(app_state: AppState, jobs: Arc<dyn JobPort>) -> Self {
        Self { app_state, jobs }
    }

    fn params_of(ctx: &JobContext) -> Result<RollbackJobParams, JobFailure> {
        match ctx.params.as_ref() {
            Some(p) => serde_json::from_value(p.clone())
                .map_err(|e| JobFailure::permanent(format!("invalid rollback job params: {e}"))),
            None => Err(JobFailure::permanent("rollback job missing params")),
        }
    }
}

/// The job's checkpoint sink: every step the rollback reaches is written to
/// the job's progress, so a requeue resumes from there rather than from the
/// top.
///
/// A stale fence is fatal to the attempt on purpose. The row belongs to
/// another worker now, and a second process continuing to stop and start
/// this app's containers is exactly the race the lease and the fencing
/// token exist to prevent.
struct JobRollbackProgress<'a> {
    ctx: &'a JobContext,
}

#[async_trait]
impl RollbackProgress for JobRollbackProgress<'_> {
    async fn checkpoint(&self, at: &RollbackResume) -> Result<(), AppError> {
        let detail =
            serde_json::to_value(at).map_err(|e| AppError::internal(format!("rollback checkpoint: {e}")))?;
        match self.ctx.save_progress(&detail).await? {
            Fenced::Stale => Err(AppError::internal(
                "rollback: this attempt no longer holds the job; stopping before the next container move",
            )),
            _ => Ok(()),
        }
    }
}

/// How a rollback failure classifies for the engine.
///
/// A lease held by a deploy or another rollback is *retryable* — that
/// operation finishes, and this one should then run. A missing target, an
/// RBAC denial or a bad parameter will fail identically forever, and
/// retrying them turns one operator mistake into three queued attempts.
/// A failure inside the swap itself is *ambiguous*: the containers were
/// being moved when it happened, so the truth is on the runtime, not in
/// this error string.
fn classify_rollback_failure(e: &AppError) -> JobFailure {
    match e {
        AppError::DeploymentInProgress(_) => JobFailure::retryable(e.to_string()),
        AppError::Validation(_) | AppError::NotFound(_) | AppError::Unauthorized(_) => {
            JobFailure::permanent(e.to_string())
        }
        AppError::Upstream(_) => JobFailure::ambiguous(e.to_string()),
        _ => JobFailure::retryable(e.to_string()),
    }
}

#[async_trait]
impl JobHandler for RollbackHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let params = Self::params_of(ctx)?;

        let req = RollbackRequest {
            app_id: params.app_id,
            to: params.target_deployment_id,
            actor: params.triggered_by.clone(),
            reason: Some(params.reason.clone()),
        };

        // Decide before anything moves. `plan_rollback` holds the app's
        // deploy lease on success, and releases it itself on failure.
        let plan = match plan_rollback(&self.app_state, &req).await {
            Ok(p) => p,
            Err(e) => return Err(classify_rollback_failure(&e)),
        };

        // Where a previous attempt got. Fresh when this is the first.
        let resume = ctx
            .progress
            .as_ref()
            .map(RollbackResume::from_progress)
            .unwrap_or_default();

        let out =
            execute_rollback(&self.app_state, &plan, &resume, &JobRollbackProgress { ctx }).await;

        // Release on every exit path, a fenced-out abort included: a leaked
        // lease would block this app's next deploy until startup
        // reconciliation, which is a long time to be unable to ship.
        release_rollback_lease(&self.app_state, &req).await;

        if !plan.is_noop {
            enqueue_route_reconcile_after_mutation(
                &self.jobs, &self.app_state, &format!("routes-after-rollback:{}", ctx.job_id),
            ).await;
        }

        match out {
            Ok(res) if plan.is_noop => Ok(Some(json!({
                "step": "recorded",
                "noop": true,
                "app": plan.app_id,
                "current_deployment": plan.current.id,
                "target_deployment": plan.target.id,
                "message": "app is already running the target deployment",
            }))),
            Ok(res) => Ok(Some(json!({
                "step": "recorded",
                "marker_deployment": res.deployment.id,
                "replaced_deployment": plan.current.id,
                "target_deployment": plan.target.id,
                "serving_image": res.target_image,
                "reason": params.reason,
            }))),
            Err(e) => Err(classify_rollback_failure(&e)),
        }
    }

    /// Ask the runtime and the storage what is true now, and compare them
    /// with what this job meant to do. Never re-issues the swap.
    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        let params = Self::params_of(ctx)?;
        let progress = ctx.progress.clone().unwrap_or_default();
        let resume = RollbackResume::from_progress(&progress);

        let Some(container) = resume.container_id.clone() else {
            // Nothing was swapped before this attempt lost its lease, so
            // there is no outcome to verify — and nothing to redo either,
            // because the retry path is `run`, not this.
            return Err(JobFailure::needs_operator(format!(
                "rollback job recorded no container: the swap had not started when the attempt ended (app {})",
                params.app_id
            )));
        };
        let Some(marker_id) = resume.marker_id else {
            return Err(JobFailure::needs_operator(format!(
                "rollback started container {container} but never recorded a marker row; the app's history does not say what is serving"
            )));
        };

        let running = self
            .app_state
            .runtime
            .describe_service(&container)
            .await
            .map(|svc| svc.running)
            .unwrap_or(false);
        let marker = self.app_state.storage.get_deployment(marker_id).await.ok().flatten();
        let current = self
            .app_state
            .storage
            .get_current_deployment(params.app_id)
            .await
            .ok()
            .flatten();

        match (marker, current) {
            (Some(marker), Some(current))
                if running && current.image_ref == marker.image_ref =>
            {
                Ok(Some(json!({
                    "step": "recorded",
                    "inspected": true,
                    "container": container,
                    "marker_deployment": marker.id,
                    "serving_image": current.image_ref,
                })))
            }
            (Some(marker), current) => Err(JobFailure::needs_operator(format!(
                "rollback expected {} to be serving, but the app's current deployment is {:?} (container {container} running={running})",
                marker.image_ref,
                current.map(|c| c.image_ref),
            ))),
            (None, _) => Err(JobFailure::needs_operator(format!(
                "rollback marker {marker_id} is gone; the app's history cannot say what is serving"
            ))),
        }
    }

    fn name(&self) -> &'static str {
        job_kind::ROLLBACK
    }
}

/// `backup.restore` — durable orchestrator handler for backup restores (10.2).
pub struct BackupRestoreHandler {
    app_state: AppState,
}

impl BackupRestoreHandler {
    pub fn new(app_state: AppState) -> Self {
        Self { app_state }
    }

    fn params_of(ctx: &JobContext) -> Result<BackupRestoreJobParams, JobFailure> {
        match ctx.params.as_ref() {
            Some(p) => serde_json::from_value(p.clone())
                .map_err(|e| JobFailure::permanent(format!("invalid restore job params: {e}"))),
            None => Err(JobFailure::permanent("restore job missing params")),
        }
    }
}

#[async_trait]
impl JobHandler for BackupRestoreHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await?;
        let params = Self::params_of(ctx)?;

        let req = sovereign_core::use_cases::restore::RestoreRequest {
            set_id: params.set_id,
            to: params.to.map(std::path::PathBuf::from),
            force: params.force,
            reason: params.reason,
        };

        let set = sovereign_core::use_cases::restore::execute_restore(
            &self.app_state,
            req,
            &params.actor,
        )
        .await
        .map_err(|e| JobFailure::permanent(e.to_string()))?;

        Ok(Some(json!({
            "step": "installed",
            "set_id": set.id,
            "scope": set.scope.to_string(),
            "data_epoch": set.data_epoch,
        })))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        let params = Self::params_of(ctx)?;
        let current_epoch = self
            .app_state
            .storage
            .get_data_epoch()
            .await
            .map_err(|e| JobFailure::needs_operator(format!("inspect get_data_epoch: {e}")))?;

        let set = self
            .app_state
            .storage
            .get_backup_set(params.set_id)
            .await
            .map_err(|e| JobFailure::needs_operator(format!("inspect get_backup_set: {e}")))?
            .ok_or_else(|| JobFailure::needs_operator("backup set not found"))?;

        if current_epoch > set.data_epoch {
            Ok(Some(json!({
                "inspected": true,
                "current_epoch": current_epoch,
                "set_epoch": set.data_epoch,
            })))
        } else {
            Err(JobFailure::needs_operator(format!(
                "restore of set {} at epoch {} not installed; current epoch is {}",
                set.id, set.data_epoch, current_epoch
            )))
        }
    }

    fn name(&self) -> &'static str {
        job_kind::BACKUP_RESTORE
    }
}

/// Persist a route-convergence job after deploy/rollback and wake the engine.
/// A 15-second schedule remains the recovery fallback if the queue write fails.
async fn enqueue_route_reconcile_after_mutation(
    jobs: &Arc<dyn JobPort>,
    app_state: &AppState,
    idempotency_key: &str,
) {
    if app_state.proxy.is_none() {
        return;
    }
    let job = NewJob::new(job_kind::ROUTES_RECONCILE, "system:route-convergence")
        .scoped("global:routes")
        .idempotent(idempotency_key)
        .attempts(3);
    match jobs.submit_job(job).await {
        Ok(submitted) => {
            tracing::debug!(job_id = %submitted.id, "route convergence durably queued after runtime mutation");
            if let Some(wake) = &app_state.wake.engine {
                wake.notify_one();
            }
        }
        Err(error) => {
            tracing::error!(%error, "could not enqueue route convergence; periodic reconciliation remains the fallback");
        }
    }
}

// ---------------------------------------------------------------------------
// Composition
// ---------------------------------------------------------------------------

/// Everything the built-in engine needs. The two `Option`s are the gates
/// the hand-spawned loops already had, and they are gates on the *registry*
/// rather than on the schedule: a kind with no handler is still claimed, and
/// a claim starts an attempt, so an unregistrable kind must not be
/// scheduled at all.
pub struct BuiltinEngine {
    pub app_state: AppState,
    pub jobs: Arc<dyn JobPort>,
    pub route_state: Arc<dyn ProxyStatePort>,
    pub certs: Arc<dyn CertificateStorePort>,
    /// `None` when no ingress engine is configured: there is nothing to
    /// converge, and a job failing every 15 seconds is theater.
    pub proxy: Option<Arc<dyn ProxyPort>>,
    /// `None` when the container runtime is unreachable. A prober whose
    /// every probe errors would roll back healthy apps — the reason the old
    /// loop refused to start too.
    pub prober: Option<ProberSupervisor>,
    pub builder: Option<Arc<dyn sovereign_core::ports::build::BuildPort>>,
    /// The release-fetching port. `None` when there is no release endpoint
    /// to ask; the `self_update` handler then parks rather than guessing a
    /// source of truth.
    pub update_port: Option<Arc<dyn UpdatePort>>,
    pub config: EngineConfig,
}

/// One periodic declaration: the kind, its interval, and when its first
/// slot fires.
struct Cadence {
    kind: String,
    every_secs: i64,
    /// Whether the first slot is this instant instead of one interval out.
    /// The retention sweep did exactly that as a hand-spawned loop — an
    /// install that has never pruned should not wait a day to find out.
    at_startup: bool,
}

impl Cadence {
    fn every(kind: impl Into<String>, every_secs: i64) -> Self {
        Self {
            kind: kind.into(),
            every_secs,
            at_startup: false,
        }
    }

    fn now(mut self) -> Self {
        self.at_startup = true;
        self
    }

    fn spec(&self, now: Timestamp) -> NewSchedule {
        let mut schedule = NewSchedule::every(self.kind.clone(), self.every_secs, now);
        if self.at_startup {
            // `every` puts the first fire one interval out.
            schedule.next_run_at = Some(now);
        }
        schedule
    }
}

/// `fleet.sweep` — sweeps healthy servers with expired heartbeats and marks them unreachable (Phase 11.3).
pub struct FleetSweepHandler {
    app_state: AppState,
    sweep_timeout_secs: i64,
}

impl FleetSweepHandler {
    pub fn new(app_state: AppState) -> Self {
        Self {
            app_state,
            sweep_timeout_secs: 90, // 3 x 30s interval
        }
    }

    #[allow(dead_code)]
    pub fn with_timeout(app_state: AppState, timeout_secs: i64) -> Self {
        Self {
            app_state,
            sweep_timeout_secs: timeout_secs,
        }
    }
}

#[async_trait]
impl JobHandler for FleetSweepHandler {
    async fn run(&self, _ctx: &JobContext) -> HandlerResult {
        let now = Timestamp::now();
        let servers = self
            .app_state
            .storage
            .list_servers()
            .await
            .map_err(|e| JobFailure::retryable(format!("fleet.sweep: {e}")))?;

        let mut unreachable_count = 0;
        for s in servers {
            if s.status == sovereign_core::domain::ServerStatus::Healthy {
                let silent = match s.last_heartbeat_at {
                    Some(hb) => (now.0 - hb.0) >= self.sweep_timeout_secs,
                    None => (now.0 - s.joined_at.0) >= self.sweep_timeout_secs,
                };
                if silent {
                    if let Err(e) = self
                        .app_state
                        .storage
                        .set_server_status(
                            s.id,
                            sovereign_core::domain::ServerStatus::Unreachable,
                            "sweeper",
                        )
                        .await
                    {
                        tracing::warn!(server_id = %s.id, error = %e, "failed to set server unreachable");
                        continue;
                    }

                    // Audit
                    let _ = self
                        .app_state
                        .storage
                        .append_audit(sovereign_core::domain::AuditEvent {
                            id: None,
                            ts: now,
                            actor: "sweeper".to_string(),
                            kind: sovereign_core::domain::AuditKind::Server,
                            target: Some(format!("server:{}", s.id)),
                            payload: json!({
                                "hostname": s.hostname,
                                "server_id": s.id.to_string(),
                                "last_heartbeat_at": s.last_heartbeat_at.map(|t| t.as_secs()),
                                "silent_secs": s.last_heartbeat_at.map(|t| now.0 - t.0),
                            }),
                            policy_decision: None,
                        })
                        .await;

                    // Outbox event
                    let dedupe = format!("unreachable:{}", s.id);
                    let payload = json!({
                        "server_id": s.id.to_string(),
                        "hostname": s.hostname,
                        "event": "unreachable",
                        "ts": now.as_secs(),
                    })
                    .to_string();
                    let _ = self
                        .app_state
                        .storage
                        .enqueue_outbox(
                            "server.unreachable",
                            &payload,
                            Some(&dedupe),
                            None,
                            now,
                        )
                        .await;

                    unreachable_count += 1;
                }
            }
        }

        Ok(Some(json!({
            "unreachable_count": unreachable_count,
            "ts": now.as_secs(),
        })))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        self.run(ctx).await
    }
}

/// `deploy.remote` — records the complete typed deployment intent, then parks
/// until the fleet has an authenticated secret channel and a proxy that can
/// route to a remote host. This handler intentionally does NOT enqueue the old
/// `deploy.remote` agent command: the worker executor rejects it, and the
/// current ProxyPort contract is loopback-only.
pub struct RemoteDeployHandler {
    app_state: AppState,
    jobs: Arc<dyn JobPort>,
}

impl RemoteDeployHandler {
    pub fn new(app_state: AppState, jobs: Arc<dyn JobPort>) -> Self {
        Self { app_state, jobs }
    }

    async fn ensure_saga(&self, ctx: &JobContext) -> Result<(sovereign_core::domain::Deployment, sovereign_core::domain::RemoteDeploymentSaga, Vec<&'static str>), JobFailure> {
        let job = self.jobs.get_job(ctx.job_id).await
            .map_err(JobFailure::from)?
            .ok_or_else(|| JobFailure::permanent("remote deploy job not found"))?;
        let server_id = job.target_server
            .ok_or_else(|| JobFailure::permanent("remote deploy requires a target server"))?;
        let params: DeployJobParams = serde_json::from_value(ctx.params.clone().unwrap_or(serde_json::Value::Null))
            .map_err(|_| JobFailure::permanent("remote deploy job parameters are invalid"))?;
        let app = self.app_state.storage.get_app(params.app_id).await
            .map_err(JobFailure::from)?
            .ok_or_else(|| JobFailure::permanent("remote deploy application not found"))?;
        if app.status != AppStatus::Active {
            return Err(JobFailure::permanent("remote deploy application is not active"));
        }
        let server = self.app_state.storage.get_server(server_id).await
            .map_err(JobFailure::from)?
            .ok_or_else(|| JobFailure::permanent("remote deploy target server not found"))?;
        if server.status != ServerStatus::Healthy
            || !matches!(server.role, ServerRole::Agent | ServerRole::Canary)
            || server.protocol_version != PROTOCOL_VERSION
        {
            return Err(JobFailure::needs_operator("remote deploy target is not an enrolled, healthy, protocol-compatible agent"));
        }

        let strategy = params.strategy.as_deref().unwrap_or("bluegreen").parse::<Strategy>()
            .map_err(JobFailure::permanent)?;
        if strategy != Strategy::BlueGreen {
            return Err(JobFailure::permanent("remote deploy currently supports only bluegreen strategy"));
        }
        let image_ref = params.image_ref.clone().or_else(|| app.image_ref.clone())
            .ok_or_else(|| JobFailure::permanent("remote deploy has no image reference"))?;
        if image_ref.trim().is_empty() || image_ref.len() > 512 || image_ref.chars().any(char::is_control) {
            return Err(JobFailure::permanent("remote deploy image reference is invalid"));
        }
        crate::commands_policy::enforce_deploy(
            &self.app_state.db_path, &app, &image_ref, app.env,
            &format!("job:{}", ctx.job_id), params.policy_warn_allow,
            self.app_state.secrets.as_deref(), None,
        ).await.map_err(JobFailure::permanent)?;

        // Deployment creation is idempotent by job_id. This makes a worker
        // retry reuse the durable deployment identity rather than invent a
        // second deploy after a daemon crash.
        let deployment = match self.app_state.storage.get_deployment_by_job_id(ctx.job_id).await
            .map_err(JobFailure::from)? {
            Some(existing) => {
                if existing.app_id != app.id || existing.image_ref != image_ref {
                    return Err(JobFailure::needs_operator("existing deployment record does not match the retried remote job"));
                }
                existing
            }
            None => self.app_state.storage.begin_deployment(NewDeployment {
                app_id: app.id,
                image_ref: image_ref.clone(),
                strategy,
                triggered_by: job.created_by.clone(),
                risk_score: None,
                job_id: Some(ctx.job_id),
            }, &job.created_by).await.map_err(JobFailure::from)?,
        };

        let runtime_config = self.app_state.storage.get_app_runtime_config(app.id).await
            .map_err(JobFailure::from)?;
        let has_host_mounts = !runtime_config.mounts.is_empty();
        let mut remote_runtime_config = runtime_config.clone();
        // Host source paths are never serialized or sent to an agent. Mounts
        // remain an explicit preflight blocker until recipient path authority exists.
        remote_runtime_config.mounts.clear();
        let runtime_policy = RemoteDeployRuntimePolicy::from_app_runtime_config(&remote_runtime_config)
            .map_err(JobFailure::needs_operator)?;
        let spec = RemoteDeploySpec {
            schema_version: 3,
            app_id: app.id,
            deployment_id: deployment.id,
            server_id,
            // This identity fence belongs to this unique deployment lifecycle;
            // job ownership is carried only by the command envelope and saga row.
            fencing_token: 0,
            deployment_fence: 1,
            image_ref: image_ref.clone(),
            container_port: app.port,
            health_path: app.health_path.clone().unwrap_or_else(|| "/health".to_string()),
            health_timeout_seconds: 30,
            strategy: strategy.as_str().to_string(),
            runtime_policy,
        };
        let spec_json = spec.canonical_json().map_err(JobFailure::permanent)?;
        let spec_sha256 = spec.sha256().map_err(JobFailure::permanent)?;
        let mut blockers = vec![
            "remote_agent_deploy_executor_unavailable",
            "immutable_oci_digest_resolver_unavailable",
            "remote_upstream_proxy_unsupported",
        ];
        if has_host_mounts {
            blockers.push("recipient_mount_authorization_unavailable");
        }
        if !runtime_config.ports.is_port_allowed(app.port) {
            blockers.push("deployment_container_port_not_allowed_by_app_policy");
        }
        let secrets = self.app_state.storage.list_secrets(app.id).await
            .map_err(JobFailure::from)?;
        if secrets.iter().any(|secret| matches!(secret.status, SecretStatus::Active | SecretStatus::Rotating)) {
            blockers.push("recipient_encrypted_secret_transfer_unavailable");
        }

        let saga = match self.app_state.storage.get_remote_deployment_saga(deployment.id).await
            .map_err(JobFailure::from)? {
            Some(existing) => {
                if existing.app_id != app.id || existing.server_id != server_id
                    || existing.requested_image_ref != image_ref
                {
                    return Err(JobFailure::needs_operator("persisted deployment saga does not match the requested identity or image"));
                }
                // A retried job has a newer job fence. The saga's immutable
                // spec retains the fence from its creation attempt; the new
                // owner may advance the saga only with its current job fence.
                if ctx.fencing_token < existing.fencing_token {
                    return Err(JobFailure::ambiguous("remote deployment saga is owned by a newer fencing epoch"));
                }
                existing
            }
            None => self.app_state.storage.create_remote_deployment_saga(NewRemoteDeploymentSaga {
                deployment_id: deployment.id,
                app_id: app.id,
                server_id,
                fencing_token: ctx.fencing_token.max(1),
                deployment_fence: spec.deployment_fence,
                spec_sha256,
                spec_json,
                requested_image_ref: image_ref,
                container_name: container_name(app.id, deployment.id),
            }).await.map_err(JobFailure::from)?,
        };

        Ok((deployment, saga, blockers))
    }
}

#[async_trait]
impl JobHandler for RemoteDeployHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        ctx.check_cancel().await.map_err(|reason| JobFailure::ambiguous(format!("remote deploy stopped at a fenced boundary: {reason:?}")))?;
        let (deployment, saga, blockers) = self.ensure_saga(ctx).await?;

        if saga.phase == RemoteDeployPhase::Committed {
            return Ok(Some(json!({"deployment_id": deployment.id, "phase": "committed"})));
        }
        if saga.phase == RemoteDeployPhase::Compensated {
            return Err(JobFailure::permanent(
                "remote deployment saga was compensated; no deployment is active from this attempt",
            ));
        }
        if saga.phase != RemoteDeployPhase::NeedsOperator {
            let _ = self.app_state.storage.advance_remote_deployment_saga(
                sovereign_core::domain::AdvanceRemoteDeploymentSaga {
                    deployment_id: saga.deployment_id,
                    expected_generation: saga.generation,
                    fencing_token: ctx.fencing_token,
                    next_phase: RemoteDeployPhase::NeedsOperator,
                    pinned_image_ref: None,
                    container_id: None,
                    host_port: None,
                    health_evidence: None,
                    proxy_generation: None,
                    failure_reason: Some("remote_deployment_effects_not_enabled".to_string()),
                    compensation_evidence: None,
                },
            ).await.map_err(JobFailure::from)?;
        }
        if matches!(deployment.status, DeploymentStatus::Pending | DeploymentStatus::Building | DeploymentStatus::Pushing | DeploymentStatus::Starting) {
            self.app_state.storage.transition_deployment(
                deployment.id,
                DeploymentEvent {
                    to: DeploymentStatus::Failed,
                    error: Some("remote deployment is parked before side effects; required fleet capabilities are unavailable".to_string()),
                    failure: None,
                    actor: "system:orchestrator".to_string(),
                },
                "system:orchestrator",
            ).await.map_err(JobFailure::from)?;
        }
        let mut detail = vec!["remote deployment saga was persisted and parked before external effects".to_string()];
        detail.extend(blockers.iter().map(|item| (*item).to_string()));
        Err(JobFailure::needs_operator(format!("{}; blockers={}", detail[0], detail[1..].join(","))))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        let deployment = self.app_state.storage.get_deployment_by_job_id(ctx.job_id).await
            .map_err(JobFailure::from)?
            .ok_or_else(|| JobFailure::needs_operator("remote deployment has no durable deployment record"))?;
        let saga = self.app_state.storage.get_remote_deployment_saga(deployment.id).await
            .map_err(JobFailure::from)?
            .ok_or_else(|| JobFailure::needs_operator("remote deployment has no durable saga record"))?;
        if saga.phase == RemoteDeployPhase::Committed {
            return Ok(Some(json!({"deployment_id": deployment.id, "phase": "committed"})));
        }
        Err(JobFailure::needs_operator(format!(
            "remote deployment {} is parked at phase {}; no automatic side effect replay is permitted",
            deployment.id, saga.phase
        )))
    }
}

/// Periodically parks stale in-flight deployment sagas. It deliberately
/// does not replay or compensate external effects: without a remote runtime
/// identity inspection and remote-upstream proxy contract, a blind retry can
/// create duplicates or interrupt a serving workload.
pub struct RemoteDeployRecoveryHandler {
    storage: Arc<dyn StoragePort>,
}

impl RemoteDeployRecoveryHandler {
    pub fn new(storage: Arc<dyn StoragePort>) -> Self { Self { storage } }
}

#[async_trait]
impl JobHandler for RemoteDeployRecoveryHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        const STALE_AFTER_SECS: i64 = 120;
        ctx.check_cancel().await.map_err(|reason| JobFailure::ambiguous(format!("deployment recovery fenced: {reason:?}")))?;
        let rows = self.storage.list_recoverable_remote_deployment_sagas(500).await.map_err(JobFailure::from)?;
        let now = Timestamp::now().as_secs();
        let mut examined = 0usize;
        let mut parked = 0usize;
        for saga in rows {
            examined += 1;
            ctx.check_cancel().await.map_err(|reason| JobFailure::ambiguous(format!("deployment recovery fenced: {reason:?}")))?;
            if now.saturating_sub(saga.updated_at.as_secs()) < STALE_AFTER_SECS {
                continue;
            }
            if !saga.phase.can_transition_to(RemoteDeployPhase::NeedsOperator) {
                continue;
            }
            match self.storage.advance_remote_deployment_saga(
                sovereign_core::domain::AdvanceRemoteDeploymentSaga {
                    deployment_id: saga.deployment_id,
                    expected_generation: saga.generation,
                    // This reconciler performs no external effect. It retains
                    // the saga's own monotonic fence and relies on generation CAS.
                    fencing_token: saga.fencing_token,
                    next_phase: RemoteDeployPhase::NeedsOperator,
                    pinned_image_ref: None,
                    container_id: None,
                    host_port: None,
                    health_evidence: None,
                    proxy_generation: None,
                    failure_reason: Some("ambiguous_effect_requires_operator".to_string()),
                    compensation_evidence: None,
                },
            ).await {
                Ok(_) => parked += 1,
                Err(AppError::Conflict(_, _)) => continue,
                Err(error) => return Err(JobFailure::from(error)),
            }
        }
        Ok(Some(json!({"examined": examined, "parked": parked, "stale_after_seconds": STALE_AFTER_SECS})))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult { self.run(ctx).await }
}

/// `rollback.remote` remains fail-closed. Remote rollback cannot safely run
/// until remote proxy upstreams, image/artifact identity, and compensating
/// runtime operations have production contracts.
pub struct RemoteRollbackHandler;

impl RemoteRollbackHandler {
    pub fn new(_app_state: AppState, _jobs: Arc<dyn JobPort>) -> Self { Self }
}

#[async_trait]
impl JobHandler for RemoteRollbackHandler {
    async fn run(&self, _ctx: &JobContext) -> HandlerResult {
        Err(JobFailure::needs_operator(
            "remote rollback is disabled: remote upstream proxy and effect-verified compensation are not available",
        ))
    }
}

/// `server.provision` - provisions a cloud VM, registers the server, and issues enroll credentials (Phase 12.3).
/// Dispatch one of the constrained P11 worker operations through a durable
/// command row. A missing/late acknowledgement is ambiguous; this handler does
/// not mint a second external effect from the same lease.
pub struct RemoteAgentCommandHandler {
    jobs: Arc<dyn JobPort>,
    storage: Arc<dyn StoragePort>,
    command_kind: &'static str,
    /// Stable workflow step identity; deliberately independent of command kind.
    step_key: &'static str,
}

impl RemoteAgentCommandHandler {
    /// Compatibility constructor for one-command operations whose kind is also
    /// their stable step key.
    pub fn new(
        jobs: Arc<dyn JobPort>,
        storage: Arc<dyn StoragePort>,
        command_kind: &'static str,
    ) -> Self {
        Self::new_with_step_key(jobs, storage, command_kind, command_kind)
    }

    /// Construct a handler with an explicit workflow-step identity. A single
    /// job attempt can then dispatch distinct steps of the same command kind.
    pub fn new_with_step_key(
        jobs: Arc<dyn JobPort>,
        storage: Arc<dyn StoragePort>,
        command_kind: &'static str,
        step_key: &'static str,
    ) -> Self {
        Self { jobs, storage, command_kind, step_key }
    }

    fn deployment_receipt_identity(
        &self,
        params: &serde_json::Value,
        params_json: &str,
        expected_server: ServerId,
    ) -> Result<Option<(sovereign_core::domain::AppId, sovereign_core::domain::DeploymentId, ServerId, i64, String, String)>, JobFailure> {
        use sovereign_core::domain::agent_command_kind;
        if ![
            agent_command_kind::DEPLOY_IMAGE_PULL,
            agent_command_kind::DEPLOY_CONTAINER_CREATE,
            agent_command_kind::DEPLOY_CONTAINER_START,
            agent_command_kind::DEPLOY_HEALTH_VERIFY,
        ].contains(&self.command_kind) {
            return Ok(None);
        }
        let context = params.get("context")
            .ok_or_else(|| JobFailure::permanent("deployment step command is missing its immutable context"))?;
        let spec_value = context.get("spec")
            .cloned()
            .ok_or_else(|| JobFailure::permanent("deployment step command is missing its specification"))?;
        let spec: RemoteDeploySpec = serde_json::from_value(spec_value)
            .map_err(|_| JobFailure::permanent("deployment step specification is invalid"))?;
        spec.validate().map_err(JobFailure::permanent)?;
        let expected_digest = spec.sha256().map_err(JobFailure::permanent)?;
        let supplied_digest = context.get("spec_sha256").and_then(serde_json::Value::as_str)
            .ok_or_else(|| JobFailure::permanent("deployment step context is missing spec_sha256"))?;
        if !matches!(spec.schema_version, 2 | 3) || spec.server_id != expected_server
            || supplied_digest != expected_digest || spec.deployment_fence < 1
        {
            return Err(JobFailure::permanent("deployment step context does not match the immutable deployment identity"));
        }
        use sha2::Digest;
        let params_sha256 = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));
        Ok(Some((spec.app_id, spec.deployment_id, spec.server_id, spec.deployment_fence, expected_digest, params_sha256)))
    }

    async fn existing_deployment_receipt(
        &self,
        identity: Option<&(sovereign_core::domain::AppId, sovereign_core::domain::DeploymentId, ServerId, i64, String, String)>,
    ) -> Result<Option<serde_json::Value>, JobFailure> {
        let Some((app_id, deployment_id, server_id, deployment_fence, spec_sha256, params_sha256)) = identity else {
            return Ok(None);
        };
        let receipt = self.storage.get_remote_deployment_step_receipt(*deployment_id, self.step_key).await
            .map_err(|error| JobFailure::ambiguous(format!("cannot inspect durable deployment step receipt: {error}")))?;
        let Some(receipt) = receipt else { return Ok(None) };
        if receipt.app_id != *app_id
            || receipt.deployment_id != *deployment_id
            || receipt.server_id != *server_id
            || receipt.step_key != self.step_key
            || receipt.deployment_fence != *deployment_fence
            || receipt.spec_sha256 != *spec_sha256
            || receipt.params_sha256 != *params_sha256
            || receipt.kind != self.command_kind
        {
            return Err(JobFailure::needs_operator("persisted deployment step receipt conflicts with the retried immutable effect identity"));
        }
        let result = serde_json::from_str(&receipt.result_json)
            .map_err(|_| JobFailure::needs_operator("persisted deployment step receipt contains invalid result JSON"))?;
        Ok(Some(result))
    }

    async fn persist_deployment_receipt(
        &self,
        identity: Option<&(sovereign_core::domain::AppId, sovereign_core::domain::DeploymentId, ServerId, i64, String, String)>,
        job_id: sovereign_core::domain::JobId,
        server_id: ServerId,
        job_fencing_token: i64,
        step_key: &str,
        command_id: uuid::Uuid,
        result: serde_json::Value,
    ) -> Result<serde_json::Value, JobFailure> {
        let Some((app_id, deployment_id, _server_id, deployment_fence, spec_sha256, params_sha256)) = identity else {
            return Ok(result);
        };
        let receipt = self.storage.record_remote_deployment_step_receipt(
            sovereign_core::domain::NewRemoteDeploymentStepReceipt {
                app_id: *app_id,
                deployment_id: *deployment_id,
                step_key: step_key.to_string(),
                server_id,
                deployment_fence: *deployment_fence,
                spec_sha256: spec_sha256.clone(),
                kind: self.command_kind.to_string(),
                params_sha256: params_sha256.clone(),
                command_id,
                job_id,
                job_fencing_token,
                result,
            },
        ).await.map_err(|error| JobFailure::ambiguous(format!("agent command settled but deployment receipt could not be durably recorded: {error}")))?;
        serde_json::from_str(&receipt.result_json)
            .map_err(|_| JobFailure::needs_operator("durable deployment step receipt contains invalid JSON"))
    }

    async fn settled_result(&self, command_id: uuid::Uuid) -> Result<Option<serde_json::Value>, JobFailure> {
        use sovereign_core::domain::AgentCommandState;
        let command = self.jobs.get_command(command_id).await
            .map_err(|e| JobFailure::ambiguous(format!("cannot determine remote command outcome because command inspection failed: {e}")))?;
        let Some(command) = command else { return Ok(None) };
        match command.state {
            AgentCommandState::Acked => {
                let result = command.result_json
                    .map(|raw| serde_json::from_str(&raw)
                        .map_err(|e| JobFailure::permanent(format!("remote command result is corrupt: {e}"))))
                    .transpose()?;
                Ok(Some(result.unwrap_or(serde_json::Value::Null)))
            }
            AgentCommandState::Failed => {
                let class = command.error_class.unwrap_or(sovereign_core::domain::ErrorClass::Permanent);
                let message = command.error.unwrap_or_else(|| "remote agent command failed without diagnostic".to_string());
                Err(JobFailure::new(class, message))
            }
            AgentCommandState::Expired => Err(JobFailure::permanent("remote command expired before execution")),
            AgentCommandState::Pending | AgentCommandState::Dispatched => Ok(None),
        }
    }
}

#[async_trait]
impl JobHandler for RemoteAgentCommandHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        use sovereign_core::domain::{derive_step_command_id, validate_command_step_key, AgentCommand, AgentCommandState};
        let job = self.jobs.get_job(ctx.job_id).await
            .map_err(|e| JobFailure::retryable(format!("cannot load remote operation job: {e}")))?
            .ok_or_else(|| JobFailure::permanent("remote operation job does not exist"))?;
        let server_id = job.target_server
            .ok_or_else(|| JobFailure::permanent("remote operation requires target_server"))?;
        let params = ctx.params.clone()
            .filter(|value| value.is_object())
            .ok_or_else(|| JobFailure::permanent("remote operation parameters must be a JSON object"))?;
        let params_json = serde_json::to_string(&params)
            .map_err(|e| JobFailure::permanent(format!("cannot encode remote operation parameters: {e}")))?;
        if params_json.len() > 16 * 1024 {
            return Err(JobFailure::permanent("remote operation parameters exceed 16 KiB"));
        }
        let receipt_identity = self.deployment_receipt_identity(&params, &params_json, server_id)?;
        if let Some(receipt) = self.existing_deployment_receipt(receipt_identity.as_ref()).await? {
            return Ok(Some(receipt));
        }

        let step_key = self.step_key;
        validate_command_step_key(step_key)
            .map_err(|reason| JobFailure::permanent(format!("invalid remote command step key: {reason}")))?;
        let command_id = derive_step_command_id(ctx.job_id, ctx.fencing_token, step_key);
        let requested = AgentCommand {
            id: command_id,
            server_id,
            job_id: ctx.job_id,
            fencing_token: ctx.fencing_token,
            step_key: step_key.to_string(),
            kind: self.command_kind.to_string(),
            params_json: params_json.clone(),
            state: AgentCommandState::Pending,
            created_at: Timestamp::now(),
            dispatched_at: None,
            acked_at: None,
            error_class: None,
            error: None,
            result_json: None,
        };
        let persisted = self.jobs.enqueue_command(requested).await
            .map_err(|e| JobFailure::ambiguous(format!("remote command persistence outcome is uncertain: {e}")))?;
        if persisted.id != command_id || persisted.job_id != ctx.job_id
            || persisted.server_id != server_id || persisted.fencing_token != ctx.fencing_token
            || persisted.step_key != step_key || persisted.kind != self.command_kind || persisted.params_json != params_json
        {
            return Err(JobFailure::permanent("existing remote command identity does not match the current job fence"));
        }

        let command_wait_secs = if self.command_kind == job_kind::APP_STOP {
            ctx.params.as_ref()
                .and_then(|params| params.get("timeout_seconds"))
                .and_then(serde_json::Value::as_u64)
                .filter(|seconds| (1..=300).contains(seconds))
                .ok_or_else(|| JobFailure::permanent("app.stop requires timeout_seconds between 1 and 300"))?
                .saturating_add(30)
        } else {
            45
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(command_wait_secs);
        let renewal_interval = std::time::Duration::from_secs((ctx.lease_secs.max(2) / 2) as u64);
        let mut renew_at = std::time::Instant::now() + renewal_interval;
        while std::time::Instant::now() < deadline {
            if ctx.check_cancel().await.is_err() {
                return Err(JobFailure::ambiguous("remote operation cancellation arrived after command persistence; external effect may be in flight"));
            }
            if std::time::Instant::now() >= renew_at {
                match ctx.renew_lease().await {
                    Ok(Fenced::Applied) => {
                        renew_at = std::time::Instant::now() + renewal_interval;
                    }
                    Ok(Fenced::Stale) => {
                        return Err(JobFailure::ambiguous("remote operation lost its job fence after command persistence; external effect may be in flight"));
                    }
                    Ok(Fenced::Absent) => {
                        return Err(JobFailure::ambiguous("remote operation job no longer holds a renewable lease; external effect may be in flight"));
                    }
                    Err(error) => {
                        return Err(JobFailure::ambiguous(format!("remote operation could not renew its lease after command persistence: {error}")));
                    }
                }
            }
            if let Some(result) = self.settled_result(command_id).await? {
                let result = self.persist_deployment_receipt(
                    receipt_identity.as_ref(), ctx.job_id, server_id, ctx.fencing_token,
                    step_key, command_id, result,
                ).await?;
                return Ok(Some(result));
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        Err(JobFailure::ambiguous(format!("remote command {command_id} did not settle before timeout; inspect its durable command row")))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        use sovereign_core::domain::{derive_step_command_id, validate_command_step_key};
        let step_key = self.step_key;
        validate_command_step_key(step_key)
            .map_err(|reason| JobFailure::permanent(format!("invalid remote command step key: {reason}")))?;
        let job = self.jobs.get_job(ctx.job_id).await
            .map_err(|error| JobFailure::ambiguous(format!("cannot load remote operation job during inspection: {error}")))?
            .ok_or_else(|| JobFailure::permanent("remote operation job does not exist"))?;
        let server_id = job.target_server
            .ok_or_else(|| JobFailure::permanent("remote operation requires target_server"))?;
        let params = ctx.params.clone()
            .filter(|value| value.is_object())
            .ok_or_else(|| JobFailure::permanent("remote operation parameters must be a JSON object"))?;
        let params_json = serde_json::to_string(&params)
            .map_err(|error| JobFailure::permanent(format!("cannot encode remote operation parameters: {error}")))?;
        let receipt_identity = self.deployment_receipt_identity(&params, &params_json, server_id)?;
        if let Some(receipt) = self.existing_deployment_receipt(receipt_identity.as_ref()).await? {
            return Ok(Some(receipt));
        }
        let command_id = derive_step_command_id(ctx.job_id, ctx.fencing_token, step_key);
        match self.settled_result(command_id).await? {
            Some(result) => {
                let result = self.persist_deployment_receipt(
                    receipt_identity.as_ref(), ctx.job_id, server_id, ctx.fencing_token,
                    step_key, command_id, result,
                ).await?;
                Ok(Some(result))
            }
            None => Err(JobFailure::ambiguous(format!("remote command {command_id} remains pending or dispatched; no duplicate effect was issued"))),
        }
    }
}

fn control_plane_ssh_key_label(server_id: ServerId) -> String {
    format!("sovereign-control-plane-{server_id}-ed25519-v2")
}

/// Generate a per-server Ed25519 OpenSSH key and encrypt its PKCS#8 private
/// key with the initialized vault before it reaches persistent storage.
fn generate_control_plane_ssh_key(
    secrets: &dyn SecretsPort,
    label: &str,
) -> Result<sovereign_core::domain::NewSshKey, JobFailure> {
    use base64::Engine as _;
    use ring::signature::KeyPair as _;
    use sha2::Digest as _;

    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| JobFailure::permanent("failed to generate Ed25519 control-plane SSH key"))?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| JobFailure::permanent("generated Ed25519 key could not be loaded"))?;
    let raw_public = pair.public_key().as_ref();

    // RFC 4253 SSH string encoding: algorithm name followed by raw Ed25519 key.
    let mut blob = Vec::with_capacity(4 + 11 + 4 + raw_public.len());
    blob.extend_from_slice(&11u32.to_be_bytes());
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&(raw_public.len() as u32).to_be_bytes());
    blob.extend_from_slice(raw_public);

    let public_key = format!(
        "ssh-ed25519 {} sovereign-control-plane",
        base64::engine::general_purpose::STANDARD.encode(&blob),
    );
    let fingerprint = format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&blob)),
    );
    let private_key = secrets.encrypt(pkcs8.as_ref())
        .map_err(|_| JobFailure::permanent("failed to encrypt control-plane SSH private key with the vault"))?;

    Ok(sovereign_core::domain::NewSshKey {
        label: label.to_string(),
        public_key,
        fingerprint,
        private_key,
    })
}

/// Verify the stable-label SSH record before reusing it after a restart.
fn validate_control_plane_ssh_key(
    key: &sovereign_core::domain::SshKey,
    secrets: &dyn SecretsPort,
) -> Result<(), JobFailure> {
    use base64::Engine as _;
    use ring::signature::KeyPair as _;
    use sha2::Digest as _;

    let mut fields = key.public_key.split_whitespace();
    if fields.next() != Some("ssh-ed25519") {
        return Err(JobFailure::needs_operator("stored control-plane SSH key has an unsupported public-key format"));
    }
    let encoded = fields.next().ok_or_else(|| JobFailure::needs_operator("stored control-plane SSH public key is incomplete"))?;
    let blob = base64::engine::general_purpose::STANDARD.decode(encoded)
        .map_err(|_| JobFailure::needs_operator("stored control-plane SSH public key is malformed"))?;

    let read_field = |bytes: &[u8], cursor: &mut usize| -> Option<Vec<u8>> {
        let len_bytes = bytes.get(*cursor..*cursor + 4)?;
        let len = u32::from_be_bytes(len_bytes.try_into().ok()?) as usize;
        *cursor += 4;
        let value = bytes.get(*cursor..*cursor + len)?.to_vec();
        *cursor += len;
        Some(value)
    };
    let mut cursor = 0usize;
    let algorithm = read_field(&blob, &mut cursor)
        .ok_or_else(|| JobFailure::needs_operator("stored SSH key blob is malformed"))?;
    let raw_public = read_field(&blob, &mut cursor)
        .ok_or_else(|| JobFailure::needs_operator("stored SSH key blob is malformed"))?;
    if cursor != blob.len() || algorithm.as_slice() != b"ssh-ed25519" || raw_public.len() != 32 {
        return Err(JobFailure::needs_operator("stored control-plane SSH public key is invalid"));
    }
    let expected_fingerprint = format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&blob)),
    );
    if key.fingerprint != expected_fingerprint {
        return Err(JobFailure::needs_operator("stored control-plane SSH key fingerprint does not match its public key"));
    }

    let private = zeroize::Zeroizing::new(secrets.decrypt(&key.private_key)
        .map_err(|_| JobFailure::needs_operator("stored control-plane SSH private key cannot be decrypted; restore the vault or rotate the key"))?);
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(private.as_slice())
        .map_err(|_| JobFailure::needs_operator("stored control-plane SSH private key is not a valid Ed25519 PKCS#8 key"))?;
    let matches = pair.public_key().as_ref() == raw_public.as_slice();
    if !matches {
        return Err(JobFailure::needs_operator("stored control-plane SSH public/private keypair does not match"));
    }
    Ok(())
}

async fn ensure_control_plane_ssh_key(
    storage: &dyn StoragePort,
    secrets: &dyn SecretsPort,
    server_id: ServerId,
) -> Result<sovereign_core::domain::SshKey, JobFailure> {
    let label = control_plane_ssh_key_label(server_id);
    if let Some(existing) = storage.get_ssh_key_by_label(&label).await
        .map_err(|error| JobFailure::retryable(format!("cannot inspect control-plane SSH key: {error}")))?
    {
        validate_control_plane_ssh_key(&existing, secrets)?;
        return Ok(existing);
    }

    let generated = generate_control_plane_ssh_key(secrets, &label)?;
    match storage.add_ssh_key(generated).await {
        Ok(key) => {
            validate_control_plane_ssh_key(&key, secrets)?;
            Ok(key)
        }
        Err(insert_error) => {
            // Concurrent first-use jobs can race on the unique stable label.
            match storage.get_ssh_key_by_label(&label).await {
                Ok(Some(existing)) => {
                    validate_control_plane_ssh_key(&existing, secrets)?;
                    Ok(existing)
                }
                _ => Err(JobFailure::ambiguous(format!(
                    "control-plane SSH key insert outcome is uncertain: {insert_error}"
                ))),
            }
        }
    }
}

async fn build_server_cloud_registry(
    storage: Arc<dyn StoragePort>,
    secrets: Option<Arc<dyn SecretsPort>>,
) -> Result<sovereign_cloud::ProviderRegistry, AppError> {
    let resolver: Option<sovereign_cloud::CredentialResolver> = if let Some(secret_port) = secrets {
        match sovereign_core::use_cases::cloud::get_credential_token(
            storage.as_ref(), secret_port.as_ref(), "hetzner", "",
        ).await? {
            Some(token) => Some(Arc::new(move |provider: &str| {
                if provider == "hetzner" { Some(token.clone()) } else { None }
            })),
            None => None,
        }
    } else {
        None
    };
    Ok(sovereign_cloud::ProviderRegistry::with_resolver(resolver))
}

pub struct ServerProvisionHandler {
    app_state: AppState,
}

impl ServerProvisionHandler {
    pub fn new(app_state: AppState) -> Self {
        Self { app_state }
    }
}

async fn register_or_validate_provisioned_server(
    storage: &dyn StoragePort,
    server_id: ServerId,
    provider_name: &str,
    vm: &sovereign_core::ports::cloud::VmInfo,
    ssh_key_id: &str,
) -> Result<sovereign_core::domain::Server, JobFailure> {
    let ip = vm.public_ip.as_deref().ok_or_else(|| {
        JobFailure::retryable("cloud VM is not ready: public IP has not been assigned")
    })?;
    ip.parse::<std::net::IpAddr>().map_err(|_| {
        JobFailure::needs_operator("cloud provider returned a non-IP public address; refusing to register it")
    })?;
    if vm.state != sovereign_core::ports::cloud::VmState::Running {
        return Err(JobFailure::retryable(format!(
            "cloud VM {} is not running yet (state: {})", vm.id, vm.state
        )));
    }
    if vm.id.trim().is_empty() || vm.region.trim().is_empty() || vm.size.trim().is_empty() {
        return Err(JobFailure::needs_operator("cloud provider returned incomplete VM identity; refusing to register it"));
    }

    if let Some(existing) = storage.get_server(server_id).await
        .map_err(|error| JobFailure::retryable(format!("cannot inspect server record: {error}")))?
    {
        if existing.cloud_provider.as_deref() != Some(provider_name)
            || existing.cloud_instance_id.as_deref() != Some(vm.id.as_str())
        {
            return Err(JobFailure::needs_operator(
                "server record conflicts with the adopted cloud VM identity; refusing to overwrite ownership",
            ));
        }
        if existing.hostname != ip {
            return Err(JobFailure::needs_operator(
                "server record public IP differs from the adopted cloud VM; reconcile the server endpoint before continuing",
            ));
        }
        if existing.ssh_key_id.as_deref() != Some(ssh_key_id) {
            return Err(JobFailure::needs_operator(
                "server record SSH key reference differs from the adopted cloud VM; reconcile key ownership before continuing",
            ));
        }
        return Ok(existing);
    }

    let input = sovereign_core::use_cases::server::RegisterServerInput {
        id: Some(server_id),
        hostname: ip.to_string(),
        role: sovereign_core::domain::ServerRole::Agent,
        cloud_provider: Some(provider_name.to_string()),
        cloud_region: Some(vm.region.clone()),
        cloud_instance_id: Some(vm.id.clone()),
        ssh_key_id: Some(ssh_key_id.to_string()),
        actor: "provision".to_string(),
    };
    sovereign_core::use_cases::server::register_server(storage, input).await
        .map_err(|error| JobFailure::retryable(format!("cloud VM exists but server registration failed: {error}")))
}

fn derive_control_plane_enrollment_secret(
    secrets: &dyn SecretsPort,
    key: &sovereign_core::domain::SshKey,
    server_id: ServerId,
) -> Result<String, JobFailure> {
    use base64::Engine as _;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use zeroize::Zeroizing;

    // Domain-separated derivation makes the same server/job retry recover the
    // same bearer token without persisting plaintext or rotating a token that
    // may already have been delivered to an operator.
    let private = Zeroizing::new(secrets.decrypt(&key.private_key)
        .map_err(|_| JobFailure::needs_operator("cannot decrypt the control-plane key needed to recover the enrollment token"))?);
    let mut mac = Hmac::<Sha256>::new_from_slice(private.as_slice())
        .map_err(|_| JobFailure::permanent("cannot initialize enrollment token derivation"))?;
    mac.update(b"sovereign/server-provision/enrollment/v1\0");
    mac.update(server_id.to_string().as_bytes());
    let token = mac.finalize().into_bytes();
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token))
}

async fn issue_recoverable_enroll_credential(
    storage: &dyn StoragePort,
    server_id: ServerId,
    secrets: &dyn SecretsPort,
    key: &sovereign_core::domain::SshKey,
) -> Result<(String, sovereign_core::domain::ServerCredential), JobFailure> {
    let token = derive_control_plane_enrollment_secret(secrets, key, server_id)?;
    sovereign_core::use_cases::server::issue_recoverable_enroll_credential(
        storage, server_id, &token, 3600,
    ).await.map_err(|error| JobFailure::needs_operator(format!(
        "cannot issue or recover the deterministic enrollment credential: {error}"
    )))
}

#[async_trait]
impl JobHandler for ServerProvisionHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        let params = ctx.params.as_ref();
        let server_id: ServerId = params
            .and_then(|p| p.get("server_id"))
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| JobFailure::permanent("missing or invalid server_id in params"))?;
        let provider_name = params
            .and_then(|p| p.get("provider"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| JobFailure::permanent("missing provider in params"))?;
        let region = params.and_then(|p| p.get("region")).and_then(serde_json::Value::as_str)
            .ok_or_else(|| JobFailure::permanent("missing cloud region in params"))?;
        let size = params.and_then(|p| p.get("size")).and_then(serde_json::Value::as_str)
            .ok_or_else(|| JobFailure::permanent("missing cloud size in params"))?;
        let label = params.and_then(|p| p.get("label")).and_then(serde_json::Value::as_str)
            .ok_or_else(|| JobFailure::permanent("missing VM label in params"))?;
        if region.trim().is_empty() || size.trim().is_empty() || label.trim().is_empty() {
            return Err(JobFailure::permanent("cloud region, size and label must be non-empty"));
        }

        ctx.check_cancel().await.map_err(|reason| {
            JobFailure::ambiguous(format!("server provisioning was fenced before cloud work: {reason:?}"))
        })?;
        let storage = self.app_state.storage.clone();
        let secrets = self.app_state.secrets.clone();
        let secret_port = secrets.as_deref().ok_or_else(|| {
            JobFailure::needs_operator("the secrets vault must be initialized before cloud provisioning; refusing to create an unmanageable VM")
        })?;
        let registry = build_server_cloud_registry(storage.clone(), secrets.clone()).await
            .map_err(|error| JobFailure::permanent(format!("cannot resolve cloud credentials: {error}")))?;
        let provider = registry.for_shorthand(provider_name)
            .ok_or_else(|| JobFailure::permanent(format!("unknown cloud provider `{provider_name}`")))?;
        let capabilities = provider.capabilities();
        if !capabilities.list || !capabilities.create || !capabilities.ssh_keys {
            return Err(JobFailure::permanent(format!(
                "cloud provider `{provider_name}` lacks the list/create/SSH-key capabilities required for safe provisioning"
            )));
        }

        // Create or recover one real keypair. The private PKCS#8 material is
        // encrypted before StoragePort sees it; no synthetic key is accepted.
        let control_plane_key = ensure_control_plane_ssh_key(storage.as_ref(), secret_port, server_id).await?;
        let cloud_key_label = format!("sovereign-{server_id}");
        let cloud_key_id = match ctx.progress.as_ref().and_then(|progress| progress.get("cloud_ssh_key_id")) {
            Some(serde_json::Value::String(id)) if id.parse::<i64>().is_ok_and(|value| value > 0) => id.clone(),
            Some(_) => return Err(JobFailure::needs_operator(
                "durable provider SSH-key checkpoint is malformed; refusing to upload another key"
            )),
            None => {
                let id = provider.provision_ssh_key(&control_plane_key.public_key, &cloud_key_label)
                    .await
                    .map_err(|error| JobFailure::needs_operator(format!(
                        "cloud SSH-key upload outcome is uncertain for `{cloud_key_label}`; inspect the provider key list before explicitly resuming this job: {error}"
                    )))?;
                // Record the provider-issued key identity before the first VM
                // create. Retried run() calls reuse this checkpoint and never
                // reissue the mutating key-upload operation.
                let key_checkpoint = serde_json::json!({
                    "phase": "cloud_ssh_key_ready",
                    "cloud_ssh_key_id": id,
                    "cloud_ssh_key_label": cloud_key_label,
                });
                match ctx.save_progress(&key_checkpoint).await {
                    Ok(Fenced::Applied) => {}
                    Ok(Fenced::Stale | Fenced::Absent) => return Err(JobFailure::ambiguous(
                        "provisioning lost its job fence after SSH-key upload; no VM create was issued"
                    )),
                    Err(error) => return Err(JobFailure::needs_operator(format!(
                        "SSH key is available but its durable checkpoint could not be saved; no VM create was issued: {error}; inspect provider state before resuming"
                    ))),
                }
                id
            }
        };

        let label_filter = format!("sovereign-server={server_id}");
        let existing = provider.list_vms(Some(&label_filter)).await
            .map_err(|error| JobFailure::retryable(format!("cannot inspect VM before create: {error}")))?;
        if existing.len() > 1 {
            return Err(JobFailure::needs_operator(format!(
                "multiple cloud VMs carry ownership label `{label_filter}`; refusing to choose one"
            )));
        }
        let mut vm = existing.into_iter().next();

        if vm.is_none() {
            let mut labels = std::collections::BTreeMap::new();
            labels.insert("sovereign-server".to_string(), server_id.to_string());
            let request = sovereign_core::ports::cloud::CreateVmRequest {
                region: region.to_string(),
                size: size.to_string(),
                image: None,
                label: label.to_string(),
                ssh_key_ids: vec![cloud_key_id.clone()],
                labels,
            };
            ctx.check_cancel().await.map_err(|reason| {
                JobFailure::ambiguous(format!("server provisioning was fenced before VM create: {reason:?}"))
            })?;
            match provider.create_vm(request).await {
                Ok(created) => vm = Some(created),
                Err(create_error) => {
                    // A timeout can follow a successful provider-side POST.
                    // Never repeat it until the stable ownership label is read.
                    match provider.list_vms(Some(&label_filter)).await {
                        Ok(found) if found.len() == 1 => vm = found.into_iter().next(),
                        Ok(found) if found.len() > 1 => return Err(JobFailure::needs_operator(format!(
                            "VM create outcome is ambiguous and multiple instances carry `{label_filter}`"
                        ))),
                        Ok(_) => return Err(JobFailure::ambiguous(format!(
                            "VM create outcome is ambiguous; no instance is visible under `{label_filter}` yet: {create_error}"
                        ))),
                        Err(inspect_error) => return Err(JobFailure::ambiguous(format!(
                            "VM create outcome is ambiguous and label reconciliation failed ({inspect_error}); original error: {create_error}"
                        ))),
                    }
                }
            }
        }

        // Poll the same ownership label, bounded and cancellation-aware. A
        // VM found but not ready is retried/adopted; it is never recreated.
        let mut current_vm = vm.ok_or_else(|| JobFailure::ambiguous("no VM instance available after create/adopt"))?;
        let started = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(120);
        while current_vm.state != sovereign_core::ports::cloud::VmState::Running
            || current_vm.public_ip.is_none()
        {
            if started.elapsed() >= timeout {
                return Err(JobFailure::retryable(format!(
                    "VM {} exists but did not reach Running with a public IP before the provisioning poll deadline",
                    current_vm.id
                )));
            }
            ctx.check_cancel().await.map_err(|reason| {
                JobFailure::ambiguous(format!("server provisioning was fenced while waiting for VM readiness: {reason:?}"))
            })?;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let found = provider.list_vms(Some(&label_filter)).await
                .map_err(|error| JobFailure::retryable(format!("VM readiness inspection failed: {error}")))?;
            if found.len() > 1 {
                return Err(JobFailure::needs_operator(format!(
                    "multiple cloud VMs carry ownership label `{label_filter}` during readiness polling"
                )));
            }
            if let Some(updated) = found.into_iter().next() {
                current_vm = updated;
            }
        }

        let server = register_or_validate_provisioned_server(
            storage.as_ref(), server_id, provider_name, &current_vm, &cloud_key_id,
        ).await?;
        let (enroll_token, credential) = issue_recoverable_enroll_credential(
            storage.as_ref(), server_id, secret_port, &control_plane_key,
        ).await?;
        let enroll_token = zeroize::Zeroizing::new(enroll_token);
        // Job results are durable and inspectable. Persist only vault-encrypted
        // token bytes; the CLI decrypts them only for an explicit `job wait`.
        let encrypted_token = secret_port.encrypt(enroll_token.as_bytes())
            .map_err(|error| JobFailure::needs_operator(format!(
                "enrollment token was issued but cannot be protected in the durable job result: {error}"
            )))?;
        use base64::Engine as _;
        let enroll_url = format!("{}/api/v1/agent/enroll", server.api_url);
        Ok(Some(serde_json::json!({
            "server_id": server_id.to_string(),
            "hostname": server.hostname,
            "cloud_provider": provider_name,
            "cloud_region": current_vm.region,
            "cloud_instance_id": current_vm.id,
            "public_ip": current_vm.public_ip,
            "enroll_url": enroll_url,
            "enroll_token_ciphertext": base64::engine::general_purpose::STANDARD.encode(encrypted_token),
            "expires_at": credential.expires_at.map(|timestamp| timestamp.as_secs()),
            "status": server.status.to_string(),
        })))
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        let params = ctx.params.as_ref();
        let server_id: ServerId = params
            .and_then(|p| p.get("server_id"))
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| JobFailure::permanent("missing or invalid server_id in params"))?;
        let provider_name = params
            .and_then(|p| p.get("provider"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| JobFailure::permanent("missing provider in params"))?;

        let storage = self.app_state.storage.clone();
        let secrets = self.app_state.secrets.clone();
        let secret_port = secrets.as_deref().ok_or_else(|| {
            JobFailure::needs_operator("the secrets vault is unavailable; cloud provisioning recovery cannot verify its control-plane key")
        })?;
        let registry = build_server_cloud_registry(storage.clone(), secrets.clone()).await
            .map_err(|error| JobFailure::permanent(format!("cannot resolve cloud credentials: {error}")))?;
        let provider = registry.for_shorthand(provider_name)
            .ok_or_else(|| JobFailure::permanent(format!("unknown cloud provider `{provider_name}`")))?;
        let capabilities = provider.capabilities();
        if !capabilities.list || !capabilities.ssh_keys {
            return Err(JobFailure::permanent(format!(
                "cloud provider `{provider_name}` cannot inspect/adopt a provisioned VM safely"
            )));
        }

        let label_filter = format!("sovereign-server={server_id}");
        let found = provider.list_vms(Some(&label_filter)).await
            .map_err(|error| JobFailure::retryable(format!("cannot inspect cloud VM during recovery: {error}")))?;
        if found.is_empty() {
            return Err(JobFailure::ambiguous(format!(
                "no VM is visible with ownership label `{label_filter}` yet; keeping the create outcome ambiguous and refusing to issue a second create until provider state can be observed"
            )));
        }
        if found.len() > 1 {
            return Err(JobFailure::needs_operator(format!(
                "multiple cloud VMs carry ownership label `{label_filter}`; automatic recovery is unsafe"
            )));
        }
        let vm = found.into_iter().next().expect("length checked");
        if vm.state != sovereign_core::ports::cloud::VmState::Running || vm.public_ip.is_none() {
            return Err(JobFailure::retryable(format!(
                "adopted VM {} is not yet Running with a public IP", vm.id
            )));
        }

        // Inspection is read-only with respect to provider state. The key row
        // was committed before any provider SSH-key or VM request; if it is
        // missing now, database/vault recovery is required rather than silently
        // generating a different key for an already-created VM.
        let key_label = control_plane_ssh_key_label(server_id);
        let control_plane_key = storage.get_ssh_key_by_label(&key_label).await
            .map_err(|error| JobFailure::needs_operator(format!(
                "cannot inspect stored control-plane SSH key `{key_label}` during recovery: {error}"
            )))?
            .ok_or_else(|| JobFailure::needs_operator(
                "the control-plane SSH key record is missing while a provider VM exists; restore the matching database/vault backup before continuing"
            ))?;
        validate_control_plane_ssh_key(&control_plane_key, secret_port)?;

        let cloud_key_id = ctx.progress.as_ref()
            .and_then(|progress| progress.get("cloud_ssh_key_id"))
            .and_then(serde_json::Value::as_str)
            .filter(|value| value.parse::<i64>().is_ok_and(|id| id > 0))
            .map(|value| value.to_string())
            .ok_or_else(|| JobFailure::needs_operator(
                "the provider VM is visible but the durable SSH-key ID checkpoint is missing; reconcile the provider key and explicitly resume the job"
            ))?;
        let server = register_or_validate_provisioned_server(
            storage.as_ref(), server_id, provider_name, &vm, &cloud_key_id,
        ).await?;
        let (enroll_token, credential) = issue_recoverable_enroll_credential(
            storage.as_ref(), server_id, secret_port, &control_plane_key,
        ).await?;
        let enroll_token = zeroize::Zeroizing::new(enroll_token);
        let encrypted_token = secret_port.encrypt(enroll_token.as_bytes())
            .map_err(|error| JobFailure::needs_operator(format!(
                "recovered enrollment token cannot be protected in the durable job result: {error}"
            )))?;
        use base64::Engine as _;
        let enroll_url = format!("{}/api/v1/agent/enroll", server.api_url);
        Ok(Some(serde_json::json!({
            "server_id": server_id.to_string(),
            "hostname": server.hostname,
            "cloud_provider": provider_name,
            "cloud_region": vm.region,
            "cloud_instance_id": vm.id,
            "public_ip": vm.public_ip,
            "enroll_url": enroll_url,
            "enroll_token_ciphertext": base64::engine::general_purpose::STANDARD.encode(encrypted_token),
            "expires_at": credential.expires_at.map(|timestamp| timestamp.as_secs()),
            "status": server.status.to_string(),
            "recovered": true,
        })))
    }
}

/// `preview.up` and `preview.down` handler (Phase 15.2).
pub struct PreviewHandler {
    app_state: AppState,
    builder: Option<Arc<dyn sovereign_core::ports::build::BuildPort>>,
}

struct PreviewCheckout(PathBuf);

impl Drop for PreviewCheckout {
    fn drop(&mut self) {
        // Best-effort removal is the only safe action in Drop; the directory
        // is private (0700) and contains the checked-out source plus no key.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl PreviewHandler {
    pub fn new(
        app_state: AppState,
        builder: Option<Arc<dyn sovereign_core::ports::build::BuildPort>>,
    ) -> Self {
        Self { app_state, builder }
    }

    /// Build the exact PR/branch commit in an isolated checkout. The source
    /// is read from the configured GitSource; an SSH deploy key is resolved
    /// just-in-time and never persisted or passed on argv. The preview row is
    /// updated only after the builder returns a successful image digest.
    async fn build_preview_revision(
        &self,
        preview: &sovereign_core::domain::PreviewEnvironment,
    ) -> Result<(String, String), AppError> {
        use sovereign_core::ports::build::{BuildNetwork, BuildRequest, BuildResources};
        use std::collections::BTreeMap;
        use zeroize::Zeroizing;

        let builder = self.builder.as_ref()
            .ok_or_else(|| AppError::unsupported("branch preview requires a configured OCI build engine"))?;
        let source = self.app_state.storage.get_git_source(preview.base_app_id).await?
            .ok_or_else(|| AppError::validation("base application has no configured Git source"))?;
        sovereign_git::validate_ref(&preview.branch)
            .map_err(|e| AppError::validation(format!("invalid preview branch: {e}")))?;

        // A deploy key is only authorized for the exact configured repository.
        // Never forward a base repository's credential to a different remote.
        let build_repo = preview.repo.clone().unwrap_or_else(|| source.repo_url.clone());
        let same_repository = build_repo == source.repo_url;
        let ssh_key = if same_repository {
            if let Some(secret_name) = source.key_secret_ref.as_deref() {
                let secrets = self.app_state.secrets.as_ref()
                    .ok_or_else(|| AppError::unsupported("Git deploy key is configured but the secrets provider is unavailable"))?;
                let secret_rows = self.app_state.storage.list_secrets(preview.base_app_id).await?;
                let secret = secret_rows.into_iter()
                    .find(|candidate| candidate.key == secret_name && candidate.status == SecretStatus::Active)
                    .ok_or_else(|| AppError::not_found("active Git deploy key secret"))?;
                Some(Zeroizing::new(secrets.decrypt(&secret.ciphertext)?))
            } else {
                None
            }
        } else {
            None
        };

        let root = std::env::temp_dir().join(format!("sovereign-preview-{}-{}", preview.id, uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&root)
                .map_err(|e| AppError::upstream(format!("create private preview checkout directory: {e}")))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&root)
            .map_err(|e| AppError::upstream(format!("create private preview checkout directory: {e}")))?;
        let _checkout_guard = PreviewCheckout(root.clone());
        let branch = preview.branch.clone();
        let requested_commit = preview.commit_sha.clone();
        let root_for_git = root.clone();
        let key_for_git = ssh_key.as_ref().map(|key| Zeroizing::new(key.to_vec()));
        let built_commit = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let key_ref = key_for_git.as_ref().map(|key| key.as_slice());
            sovereign_git::clone(&build_repo, &branch, key_ref, &root_for_git)
                .map_err(|e| e.to_string())?;
            if let Some(requested) = requested_commit.as_deref() {
                sovereign_git::fetch_checkout(&root_for_git, requested, key_ref)
                    .map_err(|e| e.to_string())?;
            }
            let actual = sovereign_git::resolve_commit(&root_for_git, "HEAD")
                .map_err(|e| e.to_string())?;
            if let Some(requested) = requested_commit.as_deref() {
                let actual_lower = actual.to_ascii_lowercase();
                let requested_lower = requested.to_ascii_lowercase();
                if !actual_lower.starts_with(&requested_lower) {
                    return Err(format!("checkout resolved to {actual}, expected commit prefix {requested}"));
                }
            }
            Ok(actual)
        }).await.map_err(|e| AppError::internal(format!("preview Git worker failed: {e}")))?
            .map_err(|error| AppError::upstream(format!("preview Git checkout failed: {error}")))?;

        let root_canonical = std::fs::canonicalize(&root)
            .map_err(|e| AppError::upstream(format!("canonicalize preview checkout: {e}")))?;
        let candidate = source.subpath.as_deref().filter(|s| !s.trim().is_empty())
            .map(|s| root.join(s)).unwrap_or_else(|| root.clone());
        let context_dir = std::fs::canonicalize(&candidate)
            .map_err(|e| AppError::validation(format!("preview build subpath is missing: {e}")))?;
        if !context_dir.starts_with(&root_canonical) || !context_dir.is_dir() {
            return Err(AppError::validation("preview build context escapes the Git checkout or is not a directory"));
        }
        if !context_dir.join("Dockerfile").is_file() {
            return Err(AppError::validation("preview source does not contain a Dockerfile at the configured build context"));
        }

        builder.probe().await?;
        let tag_commit = &built_commit[..12.min(built_commit.len())];
        let image_tag = format!("sovereign-preview-{}:{tag_commit}", preview.id);
        let mut labels = BTreeMap::new();
        labels.insert("com.sovereign.preview-id".to_string(), preview.id.to_string());
        labels.insert("com.sovereign.base-app-id".to_string(), preview.base_app_id.to_string());
        labels.insert("com.sovereign.commit".to_string(), built_commit.clone());
        let request = BuildRequest {
            app_id: preview.base_app_id,
            context_dir: PathBuf::from(context_dir),
            dockerfile: "Dockerfile".to_string(),
            build_args: BTreeMap::new(),
            target: None,
            network: BuildNetwork::Registry,
            resources: BuildResources::default(),
            labels,
            image_tag,
        };
        let outcome = builder.build(&request).await?;
        let immutable_ref = format!("{}@{}", outcome.image_ref, outcome.digest.as_str());
        Ok((immutable_ref, built_commit))
    }
}

struct JobPreviewProgress<'a> {
    ctx: &'a JobContext,
}

#[async_trait::async_trait]
impl<'a> PreviewProgress for JobPreviewProgress<'a> {
    async fn checkpoint(&self, at: &PreviewResume) -> Result<(), AppError> {
        self.ctx.check_cancel().await.map_err(|e| AppError::internal(format!("{e:?}")))?;
        let v = serde_json::to_value(at).unwrap_or_default();
        self.ctx.save_progress(&v).await.map_err(|e| AppError::internal(format!("{e:?}")))?;
        Ok(())
    }
}

struct JobPreviewDownProgress<'a> {
    ctx: &'a JobContext,
}

#[async_trait::async_trait]
impl<'a> PreviewDownProgress for JobPreviewDownProgress<'a> {
    async fn checkpoint(&self, at: &PreviewDownResume) -> Result<(), AppError> {
        self.ctx.check_cancel().await.map_err(|e| AppError::internal(format!("{e:?}")))?;
        let v = serde_json::to_value(at).unwrap_or_default();
        self.ctx.save_progress(&v).await.map_err(|e| AppError::internal(format!("{e:?}")))?;
        Ok(())
    }
}

#[async_trait]
impl JobHandler for PreviewHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        let params: PreviewJobParams = match ctx.params.as_ref() {
            Some(p) => serde_json::from_value(p.clone())
                .map_err(|e| JobFailure::permanent(format!("invalid preview params: {e}")))?,
            None => return Err(JobFailure::permanent("missing preview params")),
        };

        if ctx.kind == job_kind::PREVIEW_UP {
            let resume = ctx
                .progress
                .as_ref()
                .map(PreviewResume::from_progress)
                .unwrap_or_else(PreviewResume::fresh);
            let progress = JobPreviewProgress { ctx };

            let persisted = self.app_state.storage.get_preview(params.preview_id).await
                .map_err(|e| JobFailure::retryable(format!("read preview before build: {e}")))?
                .ok_or_else(|| JobFailure::permanent("preview row not found"))?;
            if persisted.status == sovereign_core::domain::PreviewStatus::Destroying
                || persisted.status == sovereign_core::domain::PreviewStatus::Destroyed
            {
                let _ = execute_preview_down(&self.app_state, params.preview_id, &PreviewDownResume::fresh(), &NoPreviewDownProgress).await
                    .map_err(|e| JobFailure::retryable(format!("converge preview teardown: {e}")))?;
                return Ok(Some(serde_json::json!({"preview_id": params.preview_id.to_string(), "status": "destroyed"})));
            }
            let requires_git_build = persisted.commit_sha.is_some() || persisted.branch != "manual";
            if requires_git_build {
                let mut built = false;
                for _attempt in 0..3 {
                    let current = self.app_state.storage.get_preview(params.preview_id).await
                        .map_err(|e| JobFailure::retryable(format!("refresh preview revision: {e}")))?
                        .ok_or_else(|| JobFailure::permanent("preview row disappeared during branch build"))?;
                    if current.status == sovereign_core::domain::PreviewStatus::Destroying
                        || current.status == sovereign_core::domain::PreviewStatus::Destroyed
                    {
                        execute_preview_down(&self.app_state, params.preview_id, &PreviewDownResume::fresh(), &NoPreviewDownProgress).await
                            .map_err(|e| JobFailure::retryable(format!("converge preview teardown during build: {e}")))?;
                        return Ok(Some(serde_json::json!({"preview_id": params.preview_id.to_string(), "status": "destroyed"})));
                    }
                    if current.commit_sha.is_some()
                        && current.built_commit_sha.as_deref() == current.commit_sha.as_deref()
                        && current.image_ref.is_some()
                    {
                        built = true;
                        break;
                    }

                    match self.build_preview_revision(&current).await {
                        Ok((image_ref, built_commit)) => {
                            match self.app_state.storage.set_preview_build(
                                params.preview_id,
                                current.commit_sha.as_deref(),
                                &built_commit,
                                &image_ref,
                                Timestamp::now(),
                            ).await {
                                Ok(()) => {
                                    let latest = self.app_state.storage.get_preview(params.preview_id).await
                                        .map_err(|e| JobFailure::retryable(format!("verify built preview revision: {e}")))?
                                        .ok_or_else(|| JobFailure::permanent("preview row disappeared after build"))?;
                                    if latest.commit_sha.as_deref() == Some(built_commit.as_str()) {
                                        built = true;
                                        break;
                                    }
                                    // A synchronize arrived while the builder was running. Rebuild the latest SHA.
                                }
                                Err(AppError::ConflictMessage { resource: "preview_revision", .. }) => {
                                    // CAS lost to synchronize; re-read and build that desired SHA.
                                }
                                Err(error) => {
                                    let permanent = matches!(&error,
                                        AppError::Validation(_) | AppError::NotFound(_) | AppError::Unauthorized(_)
                                        | AppError::Unauthenticated(_) | AppError::Unsupported(_)
                                    );
                                    let failure = sovereign_core::domain::FailureReport::new(
                                        sovereign_core::domain::DeployStep::Built,
                                        sovereign_core::domain::FailureCode::BuildFailed,
                                        if permanent { sovereign_core::domain::ErrorClass::Permanent } else { sovereign_core::domain::ErrorClass::Retryable },
                                        format!("preview {} build checkpoint failed: {}", params.preview_id, error),
                                    ).with_hint("inspect the Git source, builder, and preview revision before retrying");
                                    self.app_state.storage.set_preview_failure(params.preview_id, &failure, Timestamp::now()).await
                                        .map_err(|store_error| JobFailure::retryable(format!("build checkpoint failed and failure report persistence also failed: {store_error}")))?;
                                    return if permanent { Err(JobFailure::permanent(error.to_string())) }
                                        else { Err(JobFailure::retryable(error.to_string())) };
                                }
                            }
                        }
                        Err(error) => {
                            let permanent = matches!(&error,
                                AppError::Validation(_) | AppError::NotFound(_) | AppError::Unauthorized(_)
                                | AppError::Unauthenticated(_) | AppError::Unsupported(_)
                            );
                            let failure = sovereign_core::domain::FailureReport::new(
                                sovereign_core::domain::DeployStep::Built,
                                sovereign_core::domain::FailureCode::BuildFailed,
                                if permanent { sovereign_core::domain::ErrorClass::Permanent } else { sovereign_core::domain::ErrorClass::Retryable },
                                format!("preview {} build failed: {}", params.preview_id, error),
                            ).with_hint("check the Git source, deploy-key secret, Dockerfile/subpath, and configured OCI build engine");
                            self.app_state.storage.set_preview_failure(params.preview_id, &failure, Timestamp::now()).await
                                .map_err(|store_error| JobFailure::retryable(format!("build failed and failure report could not be persisted: {store_error}")))?;
                            return if permanent { Err(JobFailure::permanent(error.to_string())) }
                                else { Err(JobFailure::retryable(error.to_string())) };
                        }
                    }
                }
                if !built {
                    return Err(JobFailure::retryable("preview branch changed repeatedly during build; retrying latest revision"));
                }
            }

            match execute_preview_up(&self.app_state, params.preview_id, &resume, &progress).await {
                Ok(res) => Ok(Some(serde_json::json!({
                    "preview_id": res.preview.id.to_string(),
                    "hostname": res.preview.hostname,
                    "url": res.url,
                    "status": res.preview.status.as_str(),
                }))),
                Err(e) => {
                    if matches!(&e, AppError::ConflictMessage { resource: "preview", reason } if reason == "destroying_or_destroyed") {
                        return Ok(Some(serde_json::json!({
                            "preview_id": params.preview_id.to_string(),
                            "status": "destroyed",
                        })));
                    }
                    let permanent = matches!(&e,
                        AppError::Validation(_) | AppError::NotFound(_) | AppError::Unauthorized(_)
                        | AppError::Unauthenticated(_) | AppError::Unsupported(_)
                    );
                    let failure = sovereign_core::domain::FailureReport::new(
                        sovereign_core::domain::DeployStep::Built,
                        sovereign_core::domain::FailureCode::BuildFailed,
                        if permanent { sovereign_core::domain::ErrorClass::Permanent } else { sovereign_core::domain::ErrorClass::Retryable },
                        format!("preview {} failed: {}", params.preview_id, e),
                    ).with_hint("inspect `sovereign preview list --json` and the corresponding job; correct the source or builder failure before retrying");
                    self.app_state.storage.set_preview_failure(params.preview_id, &failure, Timestamp::now()).await
                        .map_err(|store_error| JobFailure::retryable(format!("preview failed and failure report persistence also failed: {store_error}")))?;
                    if permanent { Err(JobFailure::permanent(e.to_string())) }
                    else { Err(JobFailure::retryable(e.to_string())) }
                }
            }
        } else if ctx.kind == job_kind::PREVIEW_DOWN {
            let resume = ctx
                .progress
                .as_ref()
                .map(PreviewDownResume::from_progress)
                .unwrap_or_else(PreviewDownResume::fresh);
            let progress = JobPreviewDownProgress { ctx };

            execute_preview_down(&self.app_state, params.preview_id, &resume, &progress)
                .await
                .map_err(|e| match e {
                    AppError::Validation(_) | AppError::NotFound(_) | AppError::ConflictMessage { .. }
                    | AppError::Conflict(_, _) | AppError::Unsupported(_) => JobFailure::permanent(e.to_string()),
                    _ => JobFailure::retryable(e.to_string()),
                })?;

            Ok(Some(serde_json::json!({
                "preview_id": params.preview_id.to_string(),
                "status": "destroyed",
            })))
        } else {
            Err(JobFailure::permanent(format!("unknown preview job kind: {}", ctx.kind)))
        }
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        let params: PreviewJobParams = match ctx.params.as_ref() {
            Some(p) => serde_json::from_value(p.clone())
                .map_err(|e| JobFailure::permanent(format!("invalid preview params: {e}")))?,
            None => return Err(JobFailure::permanent("missing preview params")),
        };

        let prev = self
            .app_state
            .storage
            .get_preview(params.preview_id)
            .await
            .map_err(|e| JobFailure::retryable(format!("inspect preview storage: {e}")))?;

        let Some(preview) = prev else { return Ok(None); };
        let mut observation = serde_json::json!({
            "preview_id": preview.id.to_string(),
            "status": preview.status.as_str(),
            "hostname": preview.hostname,
            "url": preview.url,
            "shadow_app_id": preview.shadow_app_id.map(|id| id.to_string()),
            "failure": preview.failure,
        });
        if let Some(shadow_id) = preview.shadow_app_id {
            let deployments = self.app_state.storage.list_deployments(shadow_id, 10).await
                .map_err(|e| JobFailure::retryable(format!("inspect preview deployments: {e}")))?;
            if let Some(deployment) = deployments.first() {
                let name = sovereign_core::ports::container_name(shadow_id, deployment.id);
                let runtime = self.app_state.runtime.inspect_container(&name).await
                    .map_err(|e| JobFailure::retryable(format!("inspect preview runtime: {e}")))?;
                observation["deployment_id"] = serde_json::json!(deployment.id.to_string());
                observation["deployment_status"] = serde_json::json!(deployment.status);
                observation["container_present"] = serde_json::json!(runtime.is_some());
                if let Some(runtime) = runtime {
                    observation["container_state"] = serde_json::json!(runtime.state);
                }
            }
        }
        Ok(Some(observation))
    }
}

/// `preview.reap` handler (Phase 15.4).
pub struct PreviewReapHandler {
    app_state: AppState,
    jobs: Arc<dyn JobPort>,
}

impl PreviewReapHandler {
    pub fn new(app_state: AppState, jobs: Arc<dyn JobPort>) -> Self {
        Self { app_state, jobs }
    }
}

#[async_trait]
impl JobHandler for PreviewReapHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        let now = Timestamp::now();
        let due = reap_due(self.app_state.storage.as_ref(), now)
            .await
            .map_err(|e| JobFailure::retryable(format!("reap_due: {e}")))?;

        let mut enqueued = 0;
        for id in due.into_iter().take(32) {
            ctx.check_cancel().await?;
            let Some(prev) = self.app_state.storage.get_preview(id).await
                .map_err(|e| JobFailure::retryable(format!("load due preview {id}: {e}")))? else {
                continue;
            };
            if prev.status == sovereign_core::domain::PreviewStatus::Destroyed {
                continue;
            }
            let retrying_interrupted_teardown =
                prev.status == sovereign_core::domain::PreviewStatus::Destroying;
            if retrying_interrupted_teardown {
                // A destroying row is only returned by reap_due after its
                // recovery grace. Do not race a live worker or an ambiguous
                // job whose external outcome must first be inspected.
                if let Some(previous_job_id) = prev.job_id {
                    if let Some(previous_job) = self.jobs.get_job(previous_job_id).await
                        .map_err(|e| JobFailure::retryable(format!("inspect prior preview teardown {}: {e}", previous_job_id)))?
                    {
                        if !previous_job.state.is_terminal() {
                            continue;
                        }
                    }
                }
            }
            let params = PreviewJobParams {
                preview_id: prev.id,
                base_app_id: prev.base_app_id,
                branch: prev.branch.clone(),
                commit_sha: prev.commit_sha.clone(),
            };
            let new_job = NewJob::new(
                job_kind::PREVIEW_DOWN,
                format!("job:{}", ctx.job_id),
            )
            .scoped(format!("preview:{}", prev.id))
            .idempotent(if retrying_interrupted_teardown {
                // Anchor the retry key to the previous teardown job ID. If
                // queue submission succeeds but persisting the new job link
                // fails, the next sweep reuses that exact job instead of
                // creating another destroy intent.
                format!("preview-down:{}:reap:{}", prev.id, prev.job_id.map(|id| id.to_string()).unwrap_or_else(|| "unlinked".into()))
            } else {
                format!("preview-down:{}", prev.id)
            })
            .attempts(3)
            .params(serde_json::to_value(&params).map_err(|e| JobFailure::permanent(format!("serialize preview teardown: {e}")))?);

            let submitted = self.jobs.submit_job(new_job).await
                .map_err(|e| JobFailure::retryable(format!("enqueue preview teardown {}: {e}", prev.id)))?;
            self.app_state.storage.update_preview_status(
                prev.id,
                sovereign_core::domain::PreviewStatus::Destroying,
                prev.shadow_app_id,
                prev.image_ref.as_deref(),
                prev.url.as_deref(),
                Some(submitted.id),
                now,
            ).await.map_err(|e| JobFailure::retryable(format!("persist preview teardown intent {}: {e}", prev.id)))?;
            enqueued += 1;
        }

        Ok(Some(serde_json::json!({ "enqueued_downs": enqueued })))
    }
}

/// The engine plus the one thing it cannot own: the prober supervisor,
/// whose per-app watchers outlive any single job.
pub struct Orchestrator {
    pub engine: Arc<Engine>,
    prober: Option<ProberSupervisor>,
    cadence: Vec<Cadence>,
}

impl Orchestrator {
    pub fn build(deps: BuiltinEngine) -> Self {
        let BuiltinEngine {
            app_state,
            jobs,
            route_state,
            certs,
            proxy,
            prober,
            builder,
            update_port,
            config,
        } = deps;

        let mut app_state = app_state;
        let mut engine = Engine::with_config(jobs.clone(), config);
        let engine_wake = engine.wake_handle();
        app_state.wake.engine = Some(engine_wake.clone());
        // Route convergence is a durable engine job in this composition.
        // Its wake therefore shares the engine notifier; the reconciler's
        // own backoff remains inside RouteReconcileHandler.
        app_state.wake.reconciler = Some(engine_wake);
        let mut cadence = Vec::new();

        // Routes need an engine to converge. Without one the kind is not
        // registered *and* not scheduled: an unregistered kind is still
        // claimed, and a claim starts an attempt.
        if let Some(proxy) = proxy {
            engine = engine.register(
                job_kind::ROUTES_RECONCILE.to_string(),
                Arc::new(RouteReconcileHandler::new(
                    app_state.storage.clone(),
                    route_state,
                    proxy,
                )) as Arc<dyn JobHandler>,
            );
            cadence.push(Cadence::every(
                job_kind::ROUTES_RECONCILE,
                route_reconcile_secs(),
            ));
        }

        engine = engine.register(
            job_kind::CERTS_RENEW.to_string(),
            Arc::new(CertsRenewHandler::new(certs)) as Arc<dyn JobHandler>,
        );
        cadence.push(Cadence::every(job_kind::CERTS_RENEW, CERTS_RENEW_SECS));

        engine = engine.register(
            job_kind::RETENTION_PRUNE.to_string(),
            Arc::new(RetentionPruneHandler::new(app_state.storage.clone())) as Arc<dyn JobHandler>,
        );
        // The sweep runs at startup rather than one interval in, like the
        // loop it replaced.
        cadence.push(Cadence::every(job_kind::RETENTION_PRUNE, RETENTION_PRUNE_SECS).now());

        if let Some(supervisor) = prober.clone() {
            engine = engine.register(
                job_kind::HEALTH_PROBE.to_string(),
                Arc::new(HealthProbeHandler::new(supervisor, app_state.clone())) as Arc<dyn JobHandler>,
            );
            cadence.push(Cadence::every(job_kind::HEALTH_PROBE, health_probe_secs()));
        }

        // Deploy handler is registered unconditionally: deploys are submitted, never periodic.
        engine = engine.register(
            job_kind::DEPLOY.to_string(),
            Arc::new(DeployHandler::new(app_state.clone(), jobs.clone())) as Arc<dyn JobHandler>,
        );

        if let Some(builder_port) = builder.clone() {
            engine = engine.register(
                job_kind::BUILD.to_string(),
                Arc::new(BuildHandler::new(app_state.clone(), builder_port)) as Arc<dyn JobHandler>,
            );
        }

        // Self-update is submit-only: a host applies a release by handing
        // the engine the intent, and the handler turns it into the
        // checkpointed fetch → stage → swap → doctor sequence. It is not
        // scheduled — an operator (or the future check-driven trigger) asks
        // for it, and the policy gate has already said yes.
        if let Some(update_port) = update_port.clone() {
            engine = engine.register(
                job_kind::SELF_UPDATE.to_string(),
                Arc::new(SelfUpdateHandler::new(app_state.clone(), update_port.clone())) as Arc<dyn JobHandler>,
            );

            // Phase 06.4: Scheduled report-only update check
            engine = engine.register(
                job_kind::UPDATE_CHECK.to_string(),
                Arc::new(UpdateCheckHandler::new(app_state.clone(), update_port)) as Arc<dyn JobHandler>,
            );
            cadence.push(Cadence::every(job_kind::UPDATE_CHECK, 86400));
        }

        // Rollback is submit-only, like deploy: the CLI and the health
        // prober record the intent, and the engine performs the swap under
        // the app's deploy lease with a checkpoint per step.
        engine = engine.register(
            job_kind::ROLLBACK.to_string(),
            Arc::new(RollbackHandler::new(app_state.clone(), jobs.clone())) as Arc<dyn JobHandler>,
        );

        // Git poll handler is registered unconditionally; polls remote repositories
        engine = engine.register(
            job_kind::GIT_POLL.to_string(),
            Arc::new(GitPollHandler::new(app_state.clone(), jobs.clone())) as Arc<dyn JobHandler>,
        );
        cadence.push(Cadence::every(job_kind::GIT_POLL, 60));

        // Delivery handler drains platform events from outbox queue
        engine = engine.register(
            job_kind::DELIVERY.to_string(),
            Arc::new(DeliveryHandler::new(app_state.clone())) as Arc<dyn JobHandler>,
        );
        cadence.push(Cadence::every(job_kind::DELIVERY, 15).now());

        // Backup restore handler
        engine = engine.register(
            job_kind::BACKUP_RESTORE.to_string(),
            Arc::new(BackupRestoreHandler::new(app_state.clone())) as Arc<dyn JobHandler>,
        );

        // Fleet sweep handler (Phase 11.3)
        engine = engine.register(
            job_kind::FLEET_SWEEP.to_string(),
            Arc::new(FleetSweepHandler::new(app_state.clone())) as Arc<dyn JobHandler>,
        );
        cadence.push(Cadence::every(job_kind::FLEET_SWEEP, 60));

        // Remote worker dispatch handlers (Phase 11.4)
        engine = engine.register(
            job_kind::DEPLOY_REMOTE.to_string(),
            Arc::new(RemoteDeployHandler::new(app_state.clone(), jobs.clone())) as Arc<dyn JobHandler>,
        );
        engine = engine.register(
            job_kind::ROLLBACK_REMOTE.to_string(),
            Arc::new(RemoteRollbackHandler::new(app_state.clone(), jobs.clone())) as Arc<dyn JobHandler>,
        );
        engine = engine.register(
            job_kind::REMOTE_DEPLOY_RECOVER.to_string(),
            Arc::new(RemoteDeployRecoveryHandler::new(app_state.storage.clone())) as Arc<dyn JobHandler>,
        );
        cadence.push(Cadence::every(job_kind::REMOTE_DEPLOY_RECOVER, 60));
        for kind in [job_kind::APP_DESCRIBE, job_kind::APP_STOP] {
            engine = engine.register(
                kind.to_string(),
                Arc::new(RemoteAgentCommandHandler::new(jobs.clone(), app_state.storage.clone(), kind)) as Arc<dyn JobHandler>,
            );
        }
        engine = engine.register(
            job_kind::SERVER_PROVISION.to_string(),
            Arc::new(ServerProvisionHandler::new(app_state.clone())) as Arc<dyn JobHandler>,
        );

        // Preview handlers (Phase 15.2, 15.4)
        let preview_handler = Arc::new(PreviewHandler::new(app_state.clone(), builder.clone())) as Arc<dyn JobHandler>;
        engine = engine.register(job_kind::PREVIEW_UP.to_string(), preview_handler.clone());
        engine = engine.register(job_kind::PREVIEW_DOWN.to_string(), preview_handler);

        engine = engine.register(
            job_kind::PREVIEW_REAP.to_string(),
            Arc::new(PreviewReapHandler::new(app_state.clone(), jobs.clone())) as Arc<dyn JobHandler>,
        );
        cadence.push(Cadence::every(job_kind::PREVIEW_REAP, 900));

        Self {
            engine: Arc::new(engine),
            prober,
            cadence,
        }
    }

    /// The kinds this daemon will run. Printed at startup so an operator can
    /// see what the engine is responsible for without reading the code.
    pub fn kinds(&self) -> Vec<String> {
        self.engine.registered_kinds()
    }

    /// Declare the periodic work. Idempotent per kind, and it never rewinds
    /// `next_run_at`, so a restart does not re-fire a slot that already ran.
    pub async fn install_schedules(&self, now: Timestamp) -> Result<usize, AppError> {
        let specs: Vec<NewSchedule> = self
            .cadence
            .iter()
            .map(|c| c.spec(now))
            .collect();
        self.engine.install_schedules(specs).await
    }

    /// Stop the watchers the engine does not own. Called after the daemon's
    /// shutdown drain, when the cancel token has already tripped.
    pub async fn shutdown(&self) {
        if let Some(prober) = &self.prober {
            prober.shutdown().await;
        }
    }
}


#[cfg(test)]
mod cloud_provision_crypto_tests {
    use super::*;
    use std::path::PathBuf;

    struct TestSecrets;
    #[async_trait]
    impl SecretsPort for TestSecrets {
        fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, AppError> {
            let mut ciphertext = b"sealed:".to_vec();
            ciphertext.extend(plaintext.iter().map(|byte| byte ^ 0x5a));
            Ok(ciphertext)
        }

        fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, AppError> {
            let plaintext = ciphertext.strip_prefix(b"sealed:")
                .ok_or_else(|| AppError::validation("invalid test ciphertext"))?;
            Ok(plaintext.iter().map(|byte| byte ^ 0x5a).collect())
        }

        fn master_key_path(&self) -> PathBuf { PathBuf::from("/test/master.key") }
    }

    #[test]
    fn provisioning_enrollment_token_is_deterministic_and_server_scoped() {
        let secrets = TestSecrets;
        let server_id = ServerId::generate();
        let key = generate_control_plane_ssh_key(&secrets, "test-key")
            .expect("generate encrypted control-plane key");
        let first = derive_control_plane_enrollment_secret(&secrets, &key_as_stored(&key), server_id)
            .expect("derive first token");
        let second = derive_control_plane_enrollment_secret(&secrets, &key_as_stored(&key), server_id)
            .expect("derive retry token");
        let other_server = derive_control_plane_enrollment_secret(&secrets, &key_as_stored(&key), ServerId::generate())
            .expect("derive other server token");

        assert_eq!(first, second, "a retry must recover the identical token");
        assert_ne!(first, other_server, "tokens must be scoped to server identity");
        assert!(first.len() >= 40);
    }

    fn key_as_stored(key: &sovereign_core::domain::NewSshKey) -> sovereign_core::domain::SshKey {
        sovereign_core::domain::SshKey {
            id: sovereign_core::domain::SshKeyId::generate(),
            label: key.label.clone(),
            public_key: key.public_key.clone(),
            fingerprint: key.fingerprint.clone(),
            private_key: key.private_key.clone(),
            created_at: Timestamp::now(),
            last_used_at: None,
        }
    }
}
