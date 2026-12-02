// The auto-rollback use case (F8b).
//
// A `Prober` runs in the background (one per app with
// `auto_rollback = true`). It loops every `interval` and probes the
// current Healthy deployment. On `threshold` consecutive **readiness**
// failures, it triggers `rollback::start_rollback` to the previous
// Healthy deployment and appends an audit event. The prober is
// cancelable (caller passes a `tokio_util::sync::CancellationToken`) and
// is the only piece of "background work" in V0.
//
// Readiness only. Before probing, the prober asks the runtime whether
// the service is running at all (`describe_service`) and declines to
// probe one that is not: a timeout against a dead port and a 500 from a
// live app used to be the same signal, and only one of them means "this
// version is not serving, put the last one back".
//
// The spec (`docs/phase-00-mvp.md` F8b) calls for an end-to-end CI
// test that runs `nginx:alpine` + a broken image in Docker and
// asserts the rollback within 90s. The CI matrix does not yet have
// Docker, so the integration test in this step is a state-machine
// test against a `MockRuntime` — the real-Docker test is queued for
// the Step 9 Hetzner CX22 run (per the user's chosen scope).
//
// V0 defaults: `interval = 30s`, `threshold = 3`, `timeout = 5s`.
// The prober refuses to start if the current deployment is
// `Failed`/`RolledBack` (no work to do).
//
// The unit tests for this module live in
// `sovereign-storage-sqlite/tests/auto_rollback_integration.rs` —
// they need a real `StoragePort` implementation, which sovereign-core
// does not itself depend on (so the dep cycle would not surprise us).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, instrument, warn};

use crate::domain::{
    AppId, AuditEvent, AuditKind, DeploymentEvent, DeploymentId, DeploymentStatus, Timestamp,
};
use crate::error::AppError;
use crate::state::AppState;
use crate::use_cases::health::ProbeOutcome;

/// Per-app prober configuration. Lives next to the use case (not on
/// the `app` row) so the V0 surface stays migration-free; the spec's
/// "health: { interval, timeout, threshold } in app.yaml" is a V0.5
/// extension.
#[derive(Debug, Clone)]
pub struct ProberConfig {
    /// Time between probes.
    pub interval: Duration,
    /// Per-probe timeout.
    pub timeout: Duration,
    /// Number of consecutive failures that triggers the auto-rollback.
    pub threshold: u32,
    /// Container port to probe. Defaults to 8080.
    pub port: u16,
    /// Health path (HTTP) — falls back to TCP if empty.
    pub health_path: String,
}

impl Default for ProberConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(30),
            timeout: Duration::from_secs(5),
            threshold: 3,
            port: 8080,
            health_path: "/health".to_string(),
        }
    }
}

/// The state the prober tracks between iterations. Pure data, no I/O.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProberState {
    /// Total probes run.
    pub probes: u64,
    /// Failures counted so far in the current streak. Reset on success.
    pub consecutive_failures: u32,
    /// True iff the prober has fired an auto-rollback in this lifetime
    /// (the prober stops probing after a rollback — the previous
    /// version needs a chance to prove itself).
    pub rolled_back: bool,
    /// Last seen current deployment id (for change detection).
    pub last_seen: Option<DeploymentId>,
}

impl ProberState {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` once `consecutive_failures` has reached `threshold` and
    /// the prober has not yet rolled back. The prober logic uses
    /// this to decide when to fire the rollback.
    pub fn should_roll_back(&self, threshold: u32) -> bool {
        !self.rolled_back && self.consecutive_failures >= threshold
    }
}

/// The prober itself. Cheap to construct; `run` consumes it and loops
/// until the cancel token is tripped.
pub struct Prober {
    pub app_id: AppId,
    pub config: ProberConfig,
    pub state: Arc<Mutex<ProberState>>,
    /// Where a reached threshold is submitted — the job store behind the
    /// engine's `rollback` handler. `None` means this prober has no engine
    /// to hand the work to, and it then rolls back in-process (see
    /// [`trigger_auto_rollback`]).
    pub jobs: Option<Arc<dyn crate::ports::JobPort>>,
}

/// The target a prober interrogates (doc 07 §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeTarget {
    Container { id: String, port: u16 },
    Unit { name: String, port: u16 },
}

impl ProbeTarget {
    pub fn identifier(&self) -> &str {
        match self {
            Self::Container { id, .. } => id.as_str(),
            Self::Unit { name, .. } => name.as_str(),
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            Self::Container { port, .. } | Self::Unit { port, .. } => *port,
        }
    }
}

impl Prober {
    /// A prober with no job store: it drives the rollback itself.
    pub fn new(app_id: AppId, config: ProberConfig) -> Self {
        Self {
            app_id,
            config,
            state: Arc::new(Mutex::new(ProberState::new())),
            jobs: None,
        }
    }

    /// A prober that hands the rollback to the engine and stops at the
    /// decision. This is what the daemon builds.
    pub fn with_jobs(
        app_id: AppId,
        config: ProberConfig,
        jobs: Arc<dyn crate::ports::JobPort>,
    ) -> Self {
        Self {
            app_id,
            config,
            state: Arc::new(Mutex::new(ProberState::new())),
            jobs: Some(jobs),
        }
    }

    /// One iteration of the loop. Exposed for the test (so the test
    /// does not have to wait `interval` real seconds). Returns
    /// `true` if a rollback was fired this iteration.
    #[instrument(skip(self, state), fields(app = %self.app_id))]
    pub async fn step(&self, state: &AppState) -> Result<bool, AppError> {
        let mut s = self.state.lock().await;
        s.probes += 1;

        // Resolve the current Healthy deployment. If there's no
        // current (e.g. the app was just created), reset the
        // failure counter so a future deploy starts clean.
        let current = state.storage.get_current_deployment(self.app_id).await?;
        let Some(current) = current else {
            s.consecutive_failures = 0;
            return Ok(false);
        };
        s.last_seen = Some(current.id);

        if !matches!(current.status, DeploymentStatus::Healthy) {
            // Prober only watches Healthy deployments. If the current
            // is already Failed / RollingBack / etc., there's nothing
            // useful to probe.
            s.consecutive_failures = 0;
            return Ok(false);
        }

        if s.rolled_back {
            // We already fired in this lifetime. The rollback use
            // case has presumably restored the previous Healthy; we
            // wait for the operator to either redeploy or accept the
            // rollback as the new baseline (next probe resets).
            return Ok(false);
        }

        // Canonical naming; see `ports::container_name` for why this
        // must not be assembled by hand at each call site.
        let container_id = crate::ports::container_name(self.app_id, current.id);

        // Where to probe.
        //
        // `RuntimePort::healthcheck` takes the **container** port: the
        // Docker adapter resolves the container's own IP and probes
        // it from the inside. (The *host* port — the one the reverse
        // proxy talks to — is a different number and is not what this
        // call wants.) Both the port and the health path come from
        // the app's registration, so an operator who changes
        // `health_path` in `app.yaml` gets the new path probed
        // without restarting the daemon.
        let (port, health_path, app_label, deploy_mode) = match state.storage.get_app(self.app_id).await {
            Ok(Some(app)) => {
                let port = if app.port == 0 {
                    self.config.port
                } else {
                    app.port
                };
                let path = app
                    .health_path
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| self.config.health_path.clone());
                (port, path, app.name, app.deploy_mode)
            }
            Ok(None) => {
                warn!(app = %self.app_id, "prober: the app is no longer registered");
                (
                    self.config.port,
                    self.config.health_path.clone(),
                    self.app_id.to_string(),
                    crate::domain::DeployMode::Pull,
                )
            }
            Err(e) => {
                warn!(app = %self.app_id, error = %e, "prober: cannot read the app's health config");
                (
                    self.config.port,
                    self.config.health_path.clone(),
                    self.app_id.to_string(),
                    crate::domain::DeployMode::Pull,
                )
            }
        };

        let target = if deploy_mode == crate::domain::DeployMode::Native {
            ProbeTarget::Unit {
                name: app_label.clone(),
                port,
            }
        } else {
            ProbeTarget::Container {
                id: container_id,
                port,
            }
        };

        // Liveness comes first, and from the runtime's own observation
        // rather than from a network guess: a service the runtime says is
        // not running has no port to probe, and a timeout against it is
        // indistinguishable from a live app answering badly.
        let described = state.runtime.describe_service(target.identifier()).await.ok();
        let probe = match super::health::liveness(described.as_ref()) {
            // The runtime has already answered "is it up?" with no.
            dead if dead.outcome.is_failure() => dead,
            // Either it is running, or the runtime cannot tell — and a
            // runtime that cannot describe its own services has not
            // earned the right to declare an app dead on silence. Ask
            // readiness the ordinary way.
            _ => {
                super::health::readiness(
                    state.runtime.as_ref(),
                    target.identifier(),
                    target.port(),
                    Some(health_path.as_str()),
                    self.config.timeout,
                )
                .await
            }
        };
        let last_probe = probe.as_health_result();

        // The health gauge is the operator's dashboard: 1 = the
        // current Healthy deployment answers, 0 = it does not. A probe
        // that could not be asked is absence, not a lying 0.
        if !matches!(probe.outcome, ProbeOutcome::Skipped { .. }) {
            metrics::gauge!("sovereign_app_health_status", "app" => app_label.clone())
                .set(if probe.outcome.passed() { 1.0 } else { 0.0 });
        }

        if !probe.outcome.is_failure() {
            s.consecutive_failures = 0;
            return Ok(false);
        }

        s.consecutive_failures = s.consecutive_failures.saturating_add(1);
        if !s.should_roll_back(self.config.threshold) {
            return Ok(false);
        }

        // Threshold reached — fire the rollback.
        warn!(
            app = %self.app_id,
            deployment = %current.id,
            failures = s.consecutive_failures,
            reason = probe.outcome.reason().unwrap_or("no reason recorded"),
            "readiness threshold reached; auto-rolling back"
        );
        s.rolled_back = true;
        drop(s); // release the lock before the I/O below

        trigger_auto_rollback(
            state,
            self.jobs.as_deref(),
            self.app_id,
            current.id,
            &last_probe,
        )
        .await?;
        Ok(true)
    }

    /// Run the prober loop. Returns when `cancel` is tripped or
    /// immediately if the prober has already rolled back (one
    /// rollback per prober lifetime, by design).
    pub async fn run(self, state: AppState, cancel: CancellationToken) -> Result<(), AppError> {
        info!(app = %self.app_id, "auto-rollback prober started");
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!(app = %self.app_id, "auto-rollback prober cancelled");
                    return Ok(());
                }
                _ = sleep(self.config.interval) => {}
            }
            if let Err(e) = self.step(&state).await {
                warn!(app = %self.app_id, error = %e, "prober step errored");
            }
            // After a rollback we let the next interval reset the
            // counter (the new "current" is the previous version).
            // We don't kill the prober — if THAT version also
            // fails, we want to know.
            let s = self.state.lock().await;
            if s.rolled_back && s.consecutive_failures >= self.config.threshold * 2 {
                warn!(
                    app = %self.app_id,
                    "post-rollback deployment is also failing; stopping the prober"
                );
                return Ok(());
            }
        }
    }
}

/// Supervises one [`Prober`] per app.
///
/// The prober itself existed but was never started: nothing in the
/// binary referenced it, so the "continuous health check with
/// auto-rollback" feature (F8b) did not run in production at all.
///
/// The supervisor reconciles the set of running probers against the
/// set of registered apps on every tick:
///   * an app that gains a healthy deployment gets a prober;
///   * an app that loses its last deployment has its prober
///     cancelled;
///   * an app that already has a running prober is left alone.
///
/// One prober per app keeps the "one rollback per prober lifetime"
/// rule meaningful: a fresh prober starts with a clean failure
/// counter.
#[derive(Clone)]
pub struct ProberSupervisor {
    /// The probe configuration every prober is created with.
    pub config: ProberConfig,
    /// How often the supervisor reconciles the prober set.
    pub reconcile_interval: Duration,
    /// The job store each prober submits its rollback to. `None` leaves
    /// the probers driving the swap themselves.
    pub jobs: Option<Arc<dyn crate::ports::JobPort>>,
    running: Arc<Mutex<HashMap<AppId, CancellationToken>>>,
}

// Hand-written: `dyn JobPort` is not `Debug`, and a prober set printed at
// startup is worth more than a derived impl that cannot compile.
impl std::fmt::Debug for ProberSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProberSupervisor")
            .field("config", &self.config)
            .field("reconcile_interval", &self.reconcile_interval)
            .field("submits_jobs", &self.jobs.is_some())
            .finish_non_exhaustive()
    }
}

impl ProberSupervisor {
    /// A supervisor whose probers roll back in-process.
    pub fn new(config: ProberConfig) -> Self {
        Self {
            config,
            reconcile_interval: Duration::from_secs(30),
            jobs: None,
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// A supervisor whose probers submit a durable `rollback` job — the
    /// daemon's shape, since the engine is what owns the runtime.
    pub fn with_jobs(config: ProberConfig, jobs: Arc<dyn crate::ports::JobPort>) -> Self {
        Self {
            jobs: Some(jobs),
            ..Self::new(config)
        }
    }

    /// The apps that currently have a prober running.
    pub async fn running_apps(&self) -> Vec<AppId> {
        self.running.lock().await.keys().copied().collect()
    }

    /// Stop every prober this supervisor started and empty the registry.
    ///
    /// `run` does this itself when its token trips; this is the same
    /// teardown for the composition root that drives `reconcile` from
    /// outside — a schedule-materialized `health.probe` job, for instance.
    /// Without it, the per-app watchers would outlive the daemon's drain:
    /// they are not jobs, so the engine's shutdown path cannot reach them.
    pub async fn shutdown(&self) {
        let mut running = self.running.lock().await;
        for (_, cancel) in running.drain() {
            cancel.cancel();
        }
    }

    /// Start, stop, and keep the probers in line with the apps.
    ///
    /// Safe to call repeatedly; it is idempotent.
    pub async fn reconcile(&self, state: &AppState) -> Result<(), AppError> {
        let apps = state.storage.list_apps(None).await?;

        // Which apps are worth probing: the ones with a current
        // healthy deployment.
        let mut wanted: Vec<AppId> = Vec::new();
        for app in &apps {
            match state.storage.get_current_deployment(app.id).await {
                Ok(Some(dep)) if dep.status == DeploymentStatus::Healthy => wanted.push(app.id),
                Ok(_) => {}
                Err(e) => {
                    warn!(app = %app.name, error = %e, "prober: cannot read the current deployment");
                }
            }
        }

        // Stop the probers for apps that are no longer wanted.
        {
            let mut running = self.running.lock().await;
            let stale: Vec<AppId> = running
                .keys()
                .filter(|id| !wanted.contains(id))
                .copied()
                .collect();
            for id in stale {
                if let Some(cancel) = running.remove(&id) {
                    cancel.cancel();
                    info!(app = %id, "prober stopped");
                }
            }
        }

        // Start a prober for each newly-wanted app.
        for app_id in wanted {
            let already = {
                let running = self.running.lock().await;
                running.contains_key(&app_id)
            };
            if already {
                continue;
            }
            let cancel = CancellationToken::new();
            {
                let mut running = self.running.lock().await;
                running.insert(app_id, cancel.clone());
            }
            // Each prober inherits the supervisor's submit path, so a
            // threshold reached at 3 a.m. becomes a queued job rather than
            // a container swap in a background task.
            let prober = match self.jobs.clone() {
                Some(jobs) => Prober::with_jobs(app_id, self.config.clone(), jobs),
                None => Prober::new(app_id, self.config.clone()),
            };
            let state = state.clone();
            tokio::spawn(async move {
                if let Err(e) = prober.run(state, cancel).await {
                    warn!(app = %app_id, error = %e, "prober exited with an error");
                }
            });
            info!(app = %app_id, "prober started");
        }

        Ok(())
    }

    /// Run the supervisor until `cancel` is tripped.
    pub async fn run(self, state: AppState, cancel: CancellationToken) -> Result<(), AppError> {
        info!("auto-rollback supervisor started");
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("auto-rollback supervisor cancelled");
                    // Stop every prober.
                    let mut running = self.running.lock().await;
                    for (_, c) in running.drain() {
                        c.cancel();
                    }
                    return Ok(());
                }
                _ = sleep(self.reconcile_interval) => {}
            }
            if let Err(e) = self.reconcile(&state).await {
                warn!(error = %e, "prober supervisor: reconcile failed");
            }
        }
    }
}

/// Drive the actual rollback. Extracted from `Prober::step` so the
/// test can call it directly with a synthetic `HealthResult` and
/// assert the audit event.
///
/// `jobs` is where the rollback intent is submitted. The prober's own job
/// ends at the *decision* — which version to put back, and why; a
/// `rollback` job does the work, so it carries the checkpointed steps and
/// the evidence. A background task swapping containers in-process leaves
/// neither, which is the defect doc 07 phase 07.2 closes.
///
/// With no job store wired the prober still rolls back in-process, because
/// the alternative is letting a badly-serving version stay live: an app
/// that is broken now is the worse failure, and a host without an engine
/// has nowhere to queue the intent. It is logged — a rollback run this way
/// is not durable and cannot resume if it dies halfway.
#[instrument(skip(state, jobs), fields(app = %app_id, deployment = %deployment_id))]
pub async fn trigger_auto_rollback(
    state: &AppState,
    jobs: Option<&dyn crate::ports::JobPort>,
    app_id: AppId,
    deployment_id: DeploymentId,
    last_probe: &crate::ports::HealthResult,
) -> Result<(), AppError> {
    // Find the previous Healthy deployment to roll back to.
    //
    // By insertion order, not by timestamp. `started_at` has one-second
    // resolution, so a re-deploy issued right after a failure landed in the
    // same second as the version before it — and the timestamp lookup then
    // reported "no previous healthy deployment", marking a perfectly
    // roll-back-able app Failed and leaving it serving badly. The manual
    // path had this fixed already (`rollback::plan_locked`); the automatic
    // path is the one that actually has to work at 3 a.m.
    let prev = state
        .storage
        .list_healthy_deployments_before_id(app_id, deployment_id, 2)
        .await?;
    let target = prev.into_iter().find(|d| d.id != deployment_id);

    let Some(target) = target else {
        // No previous Healthy — mark the current as Failed and
        // leave it at that; the operator can intervene.
        let _ = state
            .storage
            .transition_deployment(
                deployment_id,
                DeploymentEvent {
                    to: DeploymentStatus::Failed,
                    error: Some("auto-rollback: no previous healthy deployment".into()),
                    failure: None,
                    actor: "system:auto-rollback".into(),
                },
                "system:auto-rollback",
            )
            .await;
        // The operator asked "how often did rollback try to save this
        // app?" — this path (health failure, nothing safe to roll to)
        // is a rollback attempt too, so count it with its own reason.
        metrics::counter!(
            "sovereign_app_rollbacks_total",
            "app" => super::deploy::app_metric_label(state, app_id).await,
            "reason" => "auto_no_target"
        )
        .increment(1);
        let _ = state
            .storage
            .append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: "system:auto-rollback".into(),
                kind: AuditKind::Rollback,
                target: Some(format!("app:{app_id}")),
                payload: serde_json::json!({
                    "reason": "health_failure",
                    "deployment_id": deployment_id,
                    "target": null,
                    "error": "no previous healthy deployment",
                    "last_probe": last_probe,
                }),
                policy_decision: None,
            })
            .await;
        return Ok(());
    };

    // Why this is happening, in the prober's own words. Recorded on the
    // job's params and copied into the marker row's audit payload: the
    // probe outcome is the evidence that made the decision.
    let reason = format!(
        "readiness failures on deployment {deployment_id}: {}",
        last_probe.error.as_deref().unwrap_or("no reason recorded")
    );

    match jobs {
        Some(store) => {
            let params = crate::domain::RollbackJobParams::new(
                app_id,
                Some(target.id),
                reason,
                "auto:health",
            );
            let new_job = crate::domain::NewJob::new(
                crate::domain::job_kind::ROLLBACK,
                "auto:health",
            )
            .scoped(format!("app:{app_id}"))
            // One intent per failing deployment. The prober keeps ticking
            // until a rollback lands; without this key each tick would
            // queue another rollback of the same app.
            .idempotent(format!("auto_rollback:{deployment_id}"))
            .attempts(1)
            .params(
                serde_json::to_value(params)
                    .map_err(|e| AppError::internal(format!("rollback params: {e}")))?,
            );
            let job = store.submit_job(new_job).await?;
            info!(
                app = %app_id,
                job = %job.id,
                from = %deployment_id,
                to = %target.id,
                "auto-rollback submitted as a durable job"
            );
        }
        None => {
            warn!(
                app = %app_id,
                "no job store wired: running the auto-rollback in-process, where it cannot resume if this dies"
            );
            // Reuse the F5 rollback use case to create a rollback marker +
            // transition the current to RolledBack. This is the same code
            // path the CLI uses for `sovereign rollback`.
            let req = crate::use_cases::rollback::RollbackRequest {
                app_id,
                to: Some(target.id),
                actor: "auto:health".to_string(),
                reason: Some(reason),
            };
            crate::use_cases::rollback::start_rollback(state, req).await?;
            info!(
                app = %app_id,
                from = %deployment_id,
                to = %target.id,
                "auto-rollback complete"
            );
        }
    }

    let _ = state
        .storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: "system:auto-rollback".into(),
            kind: AuditKind::Rollback,
            target: Some(format!("app:{app_id}")),
            payload: serde_json::json!({
                "reason": "health_failure",
                "deployment_id": deployment_id,
                "target": target.id,
                "last_probe": last_probe,
            }),
            policy_decision: None,
        })
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_stops_every_prober_the_supervisor_started() {
        // The teardown the daemon's drain depends on: a watcher is told to
        // stop, not merely forgotten from the registry.
        let supervisor = ProberSupervisor::new(ProberConfig::default());
        let app = AppId::generate();
        let cancel = CancellationToken::new();
        supervisor.running.lock().await.insert(app, cancel.clone());
        assert_eq!(supervisor.running_apps().await, vec![app]);

        supervisor.shutdown().await;

        assert!(
            cancel.is_cancelled(),
            "the prober is cancelled, not orphaned"
        );
        assert!(
            supervisor.running_apps().await.is_empty(),
            "and a later reconcile may start a fresh one"
        );
    }

    #[test]
    fn should_roll_back_threshold_logic() {
        let mut s = ProberState::new();
        s.consecutive_failures = 2;
        assert!(!s.should_roll_back(3));
        s.consecutive_failures = 3;
        assert!(s.should_roll_back(3));
        s.rolled_back = true;
        assert!(!s.should_roll_back(3), "one rollback per prober lifetime");
    }

    #[test]
    fn default_config_values() {
        let c = ProberConfig::default();
        assert_eq!(c.threshold, 3);
        assert_eq!(c.interval, Duration::from_secs(30));
        assert_eq!(c.timeout, Duration::from_secs(5));
        assert_eq!(c.port, 8080);
        assert_eq!(c.health_path, "/health");
    }
}
