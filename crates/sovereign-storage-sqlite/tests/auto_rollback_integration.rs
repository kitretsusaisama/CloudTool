// F8b end-to-end test: the prober fires on N consecutive health
// failures and triggers an auto-rollback to the previous Healthy
// deployment. Uses an in-memory SQLite + a `MockRuntime` (no Docker
// required). The real-Docker end-to-end test is queued for Step 9
// (Hetzner CX22).
//
// We put this test in `sovereign-storage-sqlite/tests/` rather than
// in `sovereign-core/src/use_cases/auto_rollback.rs` because:
//   1. The test needs a real `StoragePort` impl; sovereign-core is
//      intentionally adapter-free.
//   2. Sovereign-storage-sqlite already depends on sovereign-core AND
//      sovereign-core's test target has trouble resolving the impl
//      when a dev-dep is used (Rust trait coherence + the storage
//      crate being a dev-dep of core is a known sharp edge).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sovereign_core::domain::{
    AppEnv, AppId, AuditKind, AuditQuery, DeploymentEvent, DeploymentStatus, NewApp, NewDeployment,
    Strategy,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{ContainerSpec, HealthResult, JobPort, RuntimePort, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::auto_rollback::{
    trigger_auto_rollback, Prober, ProberConfig, ProberSupervisor,
};
use sovereign_storage_sqlite::SqliteState;

/// A `RuntimePort` that returns `HealthResult { ok: false }` for
/// the first `n_failures_for(id)` calls per container id, then
/// `ok: true`. The test seeds the map.
///
/// Also answers `describe_service`: a service id seeded with
/// [`MockRuntime::mark_dead`] reports as **not running**, and any other
/// id reports that the runtime cannot tell, which is what every
/// pre-existing test in this file assumed.
struct MockRuntime {
    failures_for: std::sync::Mutex<std::collections::HashMap<String, u32>>,
    dead: std::sync::Mutex<std::collections::HashSet<String>>,
    calls: AtomicU32,
}

impl MockRuntime {
    fn new() -> Self {
        Self {
            failures_for: std::sync::Mutex::new(std::collections::HashMap::new()),
            dead: std::sync::Mutex::new(std::collections::HashSet::new()),
            calls: AtomicU32::new(0),
        }
    }
    fn fail_n_times(&self, container_id: &str, n: u32) {
        self.failures_for
            .lock()
            .unwrap()
            .insert(container_id.to_string(), n);
    }
    /// Report the service as not running, as a runtime would for a
    /// container that exited or a unit that is `inactive`.
    fn mark_dead(&self, container_id: &str) {
        self.dead.lock().unwrap().insert(container_id.to_string());
    }
    /// How many health probes were actually issued.
    fn probes(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RuntimePort for MockRuntime {
    async fn pull_image(&self, _image: &str) -> Result<String, AppError> {
        Ok(_image.to_owned())
    }
    async fn create_container(&self, _spec: ContainerSpec) -> Result<String, AppError> {
        Ok("mock-container".into())
    }
    async fn start_container(&self, _id: &str) -> Result<(), AppError> {
        Ok(())
    }
    async fn stop_container(&self, _id: &str, _t: Duration) -> Result<(), AppError> {
        Ok(())
    }
    async fn remove_container(&self, _id: &str) -> Result<(), AppError> {
        Ok(())
    }
    async fn describe_service(
        &self,
        id: &str,
    ) -> Result<sovereign_core::ports::ServiceState, AppError> {
        if self.dead.lock().unwrap().contains(id) {
            return Ok(sovereign_core::ports::ServiceState {
                running: false,
                ..Default::default()
            });
        }
        Err(AppError::internal("this mock does not inspect services"))
    }
    async fn healthcheck(
        &self,
        id: &str,
        _port: u16,
        _path: &str,
        _t: Duration,
    ) -> Result<HealthResult, AppError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut g = self.failures_for.lock().unwrap();
        let remaining = g.entry(id.to_string()).or_insert(0);
        if *remaining > 0 {
            *remaining -= 1;
            Ok(HealthResult {
                ok: false,
                latency_ms: 1,
                error: Some("mock 5xx".into()),
            })
        } else {
            Ok(HealthResult {
                ok: true,
                latency_ms: 1,
                error: None,
            })
        }
    }
    async fn container_host_port(&self, _id: &str, container_port: u16) -> Result<u16, AppError> {
        // The mock publishes on the container port — close enough for
        // the rollback flow, which only needs *a* stable number.
        Ok(container_port)
    }
}

async fn fresh_state() -> (Arc<dyn StoragePort>, Arc<MockRuntime>, AppState) {
    let storage: Arc<dyn StoragePort> = Arc::new(
        SqliteState::open_in_memory_named(&format!("f8b-{}", uuid::Uuid::new_v4()))
            .await
            .expect("open mem"),
    );
    let runtime = Arc::new(MockRuntime::new());
    let state = AppState {
        storage: storage.clone(),
        runtime: runtime.clone(),
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };
    (storage, runtime, state)
}

async fn drive_to_healthy(
    s: &dyn StoragePort,
    app_id: AppId,
    image: &str,
) -> sovereign_core::domain::Deployment {
    let mut d = s
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: image.to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system".into(),
                risk_score: None,
                job_id: None,
            },
            "system",
        )
        .await
        .unwrap();
    for next in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        d = s
            .transition_deployment(
                d.id,
                DeploymentEvent {
                    to: next,
                    error: None,
                    failure: None,
                    actor: "system".into(),
                },
                "system",
            )
            .await
            .unwrap();
    }
    d
}

/// REGRESSION: the auto-rollback prober is now actually started by the
/// daemon.
///
/// The `Prober` existed and was unit-tested, but nothing in the
/// binary ever created one — the "continuous health check with
/// automatic rollback" feature (F8b) did not run in production at
/// all. The `ProberSupervisor` is what starts them.
#[tokio::test]
async fn supervisor_starts_a_prober_for_an_app_with_a_healthy_deployment() {
    let (storage, _runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    drive_to_healthy(&*storage, app.id, "nginx:alpine").await;

    let supervisor = ProberSupervisor::new(ProberConfig {
        interval: Duration::from_millis(5),
        ..ProberConfig::default()
    });
    supervisor.reconcile(&state).await.expect("reconcile");

    let running = supervisor.running_apps().await;
    assert_eq!(
        running,
        vec![app.id],
        "an app with a healthy deployment must get a prober"
    );

    // Reconciling again must not start a second prober for the same
    // app — the "one rollback per prober lifetime" rule depends on
    // one prober per app.
    supervisor.reconcile(&state).await.expect("reconcile again");
    assert_eq!(supervisor.running_apps().await.len(), 1);
}

/// An app with no healthy deployment has nothing to probe, so it must
/// not get a prober.
#[tokio::test]
async fn supervisor_skips_apps_without_a_healthy_deployment() {
    let (storage, _runtime, state) = fresh_state().await;
    storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                config_yaml: "kind: app\nname: api\n".into(),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");

    let supervisor = ProberSupervisor::new(ProberConfig::default());
    supervisor.reconcile(&state).await.expect("reconcile");
    assert!(
        supervisor.running_apps().await.is_empty(),
        "an app that was never deployed must not get a prober"
    );
}

/// When an app loses its healthy deployment, its prober must be
/// stopped — a prober left running would keep probing a container
/// that is gone and count the failures towards a rollback.
#[tokio::test]
async fn supervisor_stops_the_prober_when_the_deployment_disappears() {
    let (storage, _runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                config_yaml: "kind: app\nname: api\n".into(),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    drive_to_healthy(&*storage, app.id, "nginx:alpine").await;

    let supervisor = ProberSupervisor::new(ProberConfig::default());
    supervisor.reconcile(&state).await.expect("reconcile");
    assert_eq!(supervisor.running_apps().await.len(), 1);

    // Archive the app: it no longer has a current deployment. The
    // app's version was bumped by the transition above, so re-read it
    // before the archive (optimistic concurrency).
    let current = storage
        .get_current_deployment(app.id)
        .await
        .expect("query")
        .expect("row");
    storage
        .transition_deployment(
            current.id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some("gone".into()),
                failure: None,
                actor: "system".into(),
            },
            "system",
        )
        .await
        .expect("transition");
    let fresh = storage.get_app(app.id).await.expect("query").expect("row");
    storage
        .archive_app(app.id, fresh.version, "system")
        .await
        .expect("archive");

    supervisor.reconcile(&state).await.expect("reconcile");
    assert!(
        supervisor.running_apps().await.is_empty(),
        "the prober must be stopped when the app is archived"
    );
}

#[tokio::test]
async fn prober_does_not_fire_below_threshold() {
    let (storage, runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let dep = drive_to_healthy(&*storage, app.id, "nginx:alpine").await;
    let cid = sovereign_core::ports::container_name(app.id, dep.id);
    runtime.fail_n_times(&cid, 2); // < threshold of 3

    let prober = Prober::new(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
    );
    for _ in 0..2 {
        assert!(!prober.step(&state).await.expect("step"));
    }
    let s = prober.state.lock().await;
    assert_eq!(s.consecutive_failures, 2);
    assert!(!s.rolled_back);
}

/// REGRESSION (doc 07 phase 07.1): a service the runtime reports as not
/// running is never probed.
///
/// The prober used to ask exactly one question — `healthcheck` — of a
/// container that had already exited. The resulting timeout counted the
/// same as a live app returning 500s, so "the process is gone" and "the
/// process is up and serving badly" drove the same rollback decision from
/// the same counter. Liveness is now read from the runtime first, and
/// settles the failure without a probe against a port nobody holds.
#[tokio::test]
async fn a_service_the_runtime_says_is_dead_is_never_probed() {
    let (storage, runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let dep = drive_to_healthy(&*storage, app.id, "nginx:alpine").await;
    let cid = sovereign_core::ports::container_name(app.id, dep.id);
    runtime.mark_dead(&cid);

    let prober = Prober::new(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
    );
    for _ in 0..2 {
        assert!(!prober.step(&state).await.expect("step"));
    }
    assert_eq!(
        runtime.probes(),
        0,
        "a service the runtime says is not running must not be probed"
    );
    let s = prober.state.lock().await;
    assert_eq!(
        s.consecutive_failures, 2,
        "a dead service still counts as failing — it is worse than a bad one"
    );
}

/// REGRESSION (doc 07 phase 07.1): an app that declares no health
/// endpoint is skipped, not failed.
///
/// `ProberConfig::health_path` is the fallback when the app row declares
/// none, so an empty fallback means the prober genuinely has no question
/// to ask. That arrived as `ok: false` before the split, and three ticks
/// later a serving app was rolled back for a missing line in `app.yaml`.
#[tokio::test]
async fn an_app_with_no_health_path_is_skipped_not_failed() {
    let (storage, runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "quiet".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: quiet\n".into(),
                health_path: None,
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    drive_to_healthy(&*storage, app.id, "nginx:alpine").await;

    let prober = Prober::new(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            health_path: String::new(),
            ..ProberConfig::default()
        },
    );
    // More steps than the threshold: a skipped probe must never reach it.
    for _ in 0..(prober.config.threshold + 2) {
        assert!(
            !prober.step(&state).await.expect("step"),
            "an unaskable question must not fire a rollback"
        );
    }
    assert_eq!(runtime.probes(), 0, "nothing was probed");
    let s = prober.state.lock().await;
    assert_eq!(s.consecutive_failures, 0, "and nothing was counted");
}

#[tokio::test]
async fn prober_fires_on_threshold_and_records_audit() {
    let (storage, runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let dep = drive_to_healthy(&*storage, app.id, "nginx:alpine").await;
    let cid = sovereign_core::ports::container_name(app.id, dep.id);
    runtime.fail_n_times(&cid, 3);

    let prober = Prober::new(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
    );
    let mut fired = false;
    for _ in 0..3 {
        if prober.step(&state).await.expect("step") {
            fired = true;
        }
    }
    assert!(fired, "rollback should have fired on the 3rd failure");

    // Audit event recorded.
    let audit = state
        .storage
        .query_audit(AuditQuery {
            kind: Some(AuditKind::Rollback),
            limit: 100,
            ..Default::default()
        })
        .await
        .expect("query");
    assert!(
        audit
            .iter()
            .any(
                |e| e.payload.get("reason").and_then(|v| v.as_str()) == Some("health_failure")
                    && e.payload.get("deployment_id").is_some()
            ),
        "expected an auto-rollback audit event, got {audit:?}"
    );

    // `state.rolled_back == true` after the fire.
    let s = prober.state.lock().await;
    assert!(s.rolled_back);
}

#[tokio::test]
async fn prober_resets_streak_on_success() {
    let (storage, runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let dep = drive_to_healthy(&*storage, app.id, "nginx:alpine").await;
    let cid = sovereign_core::ports::container_name(app.id, dep.id);
    runtime.fail_n_times(&cid, 2);
    let prober = Prober::new(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
    );
    for _ in 0..2 {
        let _ = prober.step(&state).await;
    }
    // third probe succeeds -> streak resets
    let _ = prober.step(&state).await;
    let s = prober.state.lock().await;
    assert_eq!(s.consecutive_failures, 0);
    assert!(!s.rolled_back);
}

#[tokio::test]
async fn auto_rollback_with_no_previous_healthy_marks_failed() {
    // Edge case: a single deployment, no previous. The prober
    // should mark the current as Failed (no rollback target
    // available).
    let (storage, _runtime, state) = fresh_state().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let dep = drive_to_healthy(&*storage, app.id, "nginx:alpine").await;

    // No job store: this is the fallback path, where the prober still
    // drives the rollback itself because nothing else is going to.
    trigger_auto_rollback(
        &state,
        None,
        app.id,
        dep.id,
        &HealthResult {
            ok: false,
            latency_ms: 1,
            error: Some("simulated 5xx".into()),
        },
    )
    .await
    .expect("auto-rollback");

    let now = state
        .storage
        .get_deployment(dep.id)
        .await
        .unwrap()
        .expect("deployment still there");
    assert_eq!(now.status, DeploymentStatus::Failed);
}

/// The same fixture as [`fresh_state`], plus a handle on the job store —
/// which is the *same* `SqliteState`, because the queue and the inventory
/// live in one database.
async fn fresh_state_with_jobs() -> (
    Arc<dyn StoragePort>,
    Arc<MockRuntime>,
    AppState,
    Arc<dyn JobPort>,
) {
    let db = Arc::new(
        SqliteState::open_in_memory_named(&format!("f8b-jobs-{}", uuid::Uuid::new_v4()))
            .await
            .expect("open mem"),
    );
    let storage: Arc<dyn StoragePort> = db.clone();
    let jobs: Arc<dyn JobPort> = db;
    let runtime = Arc::new(MockRuntime::new());
    let state = AppState {
        storage: storage.clone(),
        runtime: runtime.clone(),
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };
    (storage, runtime, state, jobs)
}

/// REGRESSION (doc 07 phase 07.2): a reached threshold submits a durable
/// `rollback` job — the prober's own task never touches a container.
///
/// The prober used to call `start_rollback` inline. The swap therefore had
/// no job row, no checkpoint and nothing to resume from, so a daemon that
/// died halfway left an app with its current container stopped and no
/// record of who meant to do what.
#[tokio::test]
async fn a_reached_threshold_submits_a_rollback_job() {
    let (storage, runtime, state, jobs) = fresh_state_with_jobs().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let previous = drive_to_healthy(&*storage, app.id, "api:v1").await;
    let current = drive_to_healthy(&*storage, app.id, "api:v2").await;
    let cid = sovereign_core::ports::container_name(app.id, current.id);
    runtime.fail_n_times(&cid, 3);

    let prober = Prober::with_jobs(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
        jobs.clone(),
    );
    let mut fired = false;
    for _ in 0..3 {
        if prober.step(&state).await.expect("step") {
            fired = true;
        }
    }
    assert!(fired, "the threshold must still fire at 3 failures");

    let queued = jobs
        .list_jobs(None, Some(sovereign_core::domain::job_kind::ROLLBACK), 10)
        .await
        .expect("list jobs");
    assert_eq!(
        queued.len(),
        1,
        "one durable rollback job, not a swap in a background task"
    );
    let job = &queued[0];
    assert_eq!(
        job.target_scope.as_deref(),
        Some(format!("app:{}", app.id).as_str()),
        "a rollback must serialize against a deploy of the same app"
    );
    assert_eq!(job.max_attempts, 1, "a rollback is not re-issued blindly");
    assert_eq!(
        runtime.probes(),
        3,
        "the prober did the probing — that is how it reached the threshold"
    );
    let still = state
        .storage
        .get_current_deployment(app.id)
        .await
        .expect("read")
        .expect("a current deployment");
    assert_eq!(
        still.status,
        DeploymentStatus::Healthy,
        "but it stopped at the decision: the swap is the job's, not the prober's"
    );

    // The job row is the evidence: target, reason and actor are all
    // recorded, so an operator can answer "why did this roll back?"
    // without reading the daemon's log.
    let params = job
        .checkpoint_json
        .as_ref()
        .and_then(|c| c.get(sovereign_core::domain::NewJob::PARAMS_KEY))
        .cloned()
        .expect("the rollback job carries params");
    assert_eq!(
        params["target_deployment_id"].as_str(),
        Some(previous.id.to_string().as_str()),
        "the job names the version to put back"
    );
    assert_eq!(
        params["triggered_by"].as_str(),
        Some("auto:health"),
        "and who asked for it"
    );
    let reason = params["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("readiness failures") && reason.contains("mock 5xx"),
        "the job must record the probe that decided it, got {reason:?}"
    );
}

/// Two thresholds for the same broken revision queue one rollback, not
/// two: the idempotency key is the deployment being replaced.
#[tokio::test]
async fn a_second_threshold_for_the_same_revision_does_not_queue_twice() {
    let (storage, runtime, state, jobs) = fresh_state_with_jobs().await;
    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("nginx:alpine".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    drive_to_healthy(&*storage, app.id, "api:v1").await;
    let current = drive_to_healthy(&*storage, app.id, "api:v2").await;
    let cid = sovereign_core::ports::container_name(app.id, current.id);
    runtime.fail_n_times(&cid, 100);

    let prober = Prober::with_jobs(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
        jobs.clone(),
    );
    // Fire the threshold, then keep stepping: the prober only rolls back
    // once per lifetime, but a fresh prober for the same revision must not
    // queue a second job either.
    for _ in 0..3 {
        prober.step(&state).await.expect("step");
    }
    let second = Prober::with_jobs(
        app.id,
        ProberConfig {
            interval: Duration::from_millis(1),
            ..ProberConfig::default()
        },
        jobs.clone(),
    );
    for _ in 0..3 {
        second.step(&state).await.expect("step");
    }

    let queued = jobs
        .list_jobs(None, Some(sovereign_core::domain::job_kind::ROLLBACK), 10)
        .await
        .expect("list jobs");
    assert_eq!(
        queued.len(),
        1,
        "one failing revision is one rollback intent, however often the threshold is crossed"
    );
}
