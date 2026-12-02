// Rollback as a durable job (doc 07 phase 07.2).
//
// `sovereign rollback` used to run the whole container swap inline in the
// CLI process: no job row, no checkpoint, nothing to resume from. If it
// died between stopping the current container and starting the target, the
// app was left down with no record of intent; if the *caller* retried, the
// second run stopped a container that was already gone, created a second
// one, and inserted a second "rolled back" marker — leaving the tables
// unable to say which container was live.
//
// These tests drive `execute_rollback` directly with a progress sink that
// stands in for the engine's job row, because the swap-and-resume contract
// is what has to hold, and it must hold without needing a running engine.
//
// This file lives in `sovereign-storage-sqlite/tests/` because it needs a
// real `StoragePort`: `sovereign-core` is deliberately adapter-free.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sovereign_core::domain::{
    AppEnv, AuditKind, AuditQuery, Deployment, DeploymentEvent, DeploymentStatus, NewApp,
    NewDeployment, Strategy, Timestamp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{ContainerSpec, HealthResult, RuntimePort, ServiceState, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::rollback::{
    execute_rollback, plan_rollback, rollback_step, RollbackProgress, RollbackRequest,
    RollbackResume,
};
use sovereign_storage_sqlite::SqliteState;

/// A runtime that records every call, so "did the resumed attempt repeat
/// the swap?" is a fact the test can read rather than infer.
struct SwapRuntime {
    created: Mutex<Vec<String>>,
    started: Mutex<Vec<String>>,
    stopped: Mutex<Vec<String>>,
    probes: Mutex<Vec<(u16, String)>>,
    published: u16,
}

impl SwapRuntime {
    fn new(published: u16) -> Self {
        Self {
            created: Mutex::new(Vec::new()),
            started: Mutex::new(Vec::new()),
            stopped: Mutex::new(Vec::new()),
            probes: Mutex::new(Vec::new()),
            published,
        }
    }
    fn created(&self) -> Vec<String> {
        self.created.lock().unwrap().clone()
    }
    fn stopped(&self) -> Vec<String> {
        self.stopped.lock().unwrap().clone()
    }
    fn probes(&self) -> Vec<(u16, String)> {
        self.probes.lock().unwrap().clone()
    }
}

#[async_trait]
impl RuntimePort for SwapRuntime {
    async fn pull_image(&self, image: &str) -> Result<String, AppError> {
        Ok(image.to_owned())
    }
    async fn create_container(&self, spec: ContainerSpec) -> Result<String, AppError> {
        self.created.lock().unwrap().push(spec.name.clone());
        Ok(spec.name)
    }
    async fn start_container(&self, id: &str) -> Result<(), AppError> {
        self.started.lock().unwrap().push(id.to_string());
        Ok(())
    }
    async fn stop_container(&self, id: &str, _: Duration) -> Result<(), AppError> {
        self.stopped.lock().unwrap().push(id.to_string());
        Ok(())
    }
    async fn remove_container(&self, _: &str) -> Result<(), AppError> {
        Ok(())
    }
    async fn healthcheck(
        &self,
        _: &str,
        port: u16,
        path: &str,
        _: Duration,
    ) -> Result<HealthResult, AppError> {
        self.probes.lock().unwrap().push((port, path.to_string()));
        Ok(HealthResult {
            ok: true,
            latency_ms: 1,
            error: None,
        })
    }
    async fn describe_service(&self, _: &str) -> Result<ServiceState, AppError> {
        Ok(ServiceState {
            running: true,
            ..Default::default()
        })
    }
    async fn container_host_port(&self, _: &str, _: u16) -> Result<u16, AppError> {
        Ok(self.published)
    }
}

/// The progress sink: keeps every checkpoint, and can fail on the Nth one
/// to stand in for the two ways an attempt loses its right to continue —
/// the process dies, or the engine takes the row back.
struct Recorder {
    checkpoints: Mutex<Vec<RollbackResume>>,
    abort_at: Option<usize>,
}

impl Recorder {
    fn capturing() -> Self {
        Self {
            checkpoints: Mutex::new(Vec::new()),
            abort_at: None,
        }
    }
    /// Fail the `n`th checkpoint write, after the first `n - 1` landed.
    fn aborting_at(n: usize) -> Self {
        Self {
            checkpoints: Mutex::new(Vec::new()),
            abort_at: Some(n),
        }
    }
    fn last(&self) -> RollbackResume {
        self.checkpoints
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl RollbackProgress for Recorder {
    async fn checkpoint(&self, at: &RollbackResume) -> Result<(), AppError> {
        let mut g = self.checkpoints.lock().unwrap();
        g.push(at.clone());
        if self.abort_at == Some(g.len()) {
            return Err(AppError::internal("simulated loss of the job row"));
        }
        Ok(())
    }
}

async fn fresh(name: &str) -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SqliteState::open_in_memory_named(&format!("rbjob-{}-{n}-{name}", std::process::id()))
        .await
        .expect("open in-memory")
}

async fn registered_app(storage: &SqliteState, name: &str) -> sovereign_core::domain::App {
    storage
        .create_app(
            NewApp {
                name: name.to_string(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                config_yaml: format!("name: {name}\nport: 8000\nhealth_path: /healthz\n"),
                health_path: Some("/healthz".into()),
                port: 8000,
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app")
}

async fn drive_to_healthy(
    storage: &SqliteState,
    app_id: sovereign_core::domain::AppId,
    image: &str,
) -> Deployment {
    let dep = storage
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: image.to_string(),
                strategy: Strategy::BlueGreen,
                triggered_by: "user:alice".into(),
                risk_score: None,
                job_id: None,
            },
            "user:alice",
        )
        .await
        .expect("begin");
    for to in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        storage
            .transition_deployment(
                dep.id,
                DeploymentEvent {
                    to,
                    error: None,
                    failure: None,
                    actor: "user:alice".into(),
                },
                "user:alice",
            )
            .await
            .expect("transition");
    }
    storage
        .get_deployment(dep.id)
        .await
        .expect("get")
        .expect("row")
}

/// Every `Healthy` row the app has that was created as a rollback marker.
/// Two of them for one rollback is the failure this phase exists to
/// prevent, so the count is the assertion.
async fn markers(storage: &SqliteState, app_id: sovereign_core::domain::AppId) -> Vec<Deployment> {
    let all = storage
        .list_healthy_deployments_before(app_id, Timestamp(i64::MAX), 50)
        .await
        .expect("list");
    all.into_iter()
        .filter(|d| d.target_deployment_id.is_some() || d.triggered_by.ends_with(":rollback"))
        .collect()
}

fn request(app_id: sovereign_core::domain::AppId) -> RollbackRequest {
    RollbackRequest {
        app_id,
        to: None,
        actor: "cli".into(),
        reason: Some("the v2 image is serving 500s".into()),
    }
}

/// The swap-and-die case: the attempt loses the job row immediately after
/// it has created and started the target, and the retry must not create a
/// second container or stop the current one twice.
#[tokio::test]
async fn an_attempt_that_dies_after_the_swap_resumes_without_repeating_it() {
    let storage = fresh("resume").await;
    let app = registered_app(&storage, "api").await;
    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v1").await;
    let current = drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v2").await;

    let runtime = Arc::new(SwapRuntime::new(49152));
    let state = AppState {
        storage: Arc::new(storage.clone()) as Arc<dyn StoragePort>,
        runtime: runtime.clone() as Arc<dyn RuntimePort>,
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };

    let plan = plan_rollback(&state, &request(app.id)).await.expect("plan");

    // Die at the third checkpoint — after `started`, before any of the
    // records are written. This is the worst moment to lose the process.
    let dead = Recorder::aborting_at(3);
    let first = execute_rollback(&state, &plan, &RollbackResume::fresh(), &dead).await;
    assert!(
        first.is_err(),
        "a lost job row must stop the attempt, not be ignored"
    );
    assert_eq!(runtime.created().len(), 1, "one container made");
    assert_eq!(runtime.stopped().len(), 1, "one container stopped");
    assert!(runtime.probes().is_empty(), "it died before probing");

    let resume = dead.last();
    assert_eq!(
        resume.step.as_deref(),
        Some(rollback_step::STARTED),
        "the checkpoint says where it got to"
    );
    assert!(resume.container_id.is_some());
    assert_eq!(resume.host_port, Some(49152));

    // The retry, starting from that checkpoint.
    let recorder = Recorder::capturing();
    let out = execute_rollback(&state, &plan, &resume, &recorder)
        .await
        .expect("the rollback resumes and completes");

    assert_eq!(
        runtime.created().len(),
        1,
        "the resumed attempt must reuse the recorded container, not make a second one"
    );
    assert_eq!(
        runtime.stopped().len(),
        1,
        "and must not stop an already-stopped current"
    );
    assert_eq!(runtime.probes().len(), 1, "it does probe, once");
    assert_eq!(
        markers(&storage, app.id).await.len(),
        1,
        "one rollback, one marker row"
    );
    assert_eq!(out.deployment.image_ref, "ghcr.io/me/api:v1");
    assert_eq!(
        storage
            .get_deployment(current.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        DeploymentStatus::RolledBack,
        "the version it replaced is recorded as rolled back"
    );
}

/// A rollback that ran to completion and is run again from its own final
/// checkpoint is observed, not repeated: no new container, no second
/// marker.
#[tokio::test]
async fn a_completed_rollback_run_again_creates_no_second_marker() {
    let storage = fresh("twice").await;
    let app = registered_app(&storage, "api").await;
    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v1").await;
    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v2").await;

    let runtime = Arc::new(SwapRuntime::new(49160));
    let state = AppState {
        storage: Arc::new(storage.clone()) as Arc<dyn StoragePort>,
        runtime: runtime.clone() as Arc<dyn RuntimePort>,
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };

    let plan = plan_rollback(&state, &request(app.id)).await.expect("plan");
    let recorder = Recorder::capturing();
    execute_rollback(&state, &plan, &RollbackResume::fresh(), &recorder)
        .await
        .expect("first run");
    let finished = recorder.last();
    assert_eq!(finished.step.as_deref(), Some(rollback_step::RECORDED));

    // Run the same attempt again from where it finished.
    let again = Recorder::capturing();
    execute_rollback(&state, &plan, &finished, &again)
        .await
        .expect("a finished rollback re-run is a no-op, not a second swap");

    assert_eq!(runtime.created().len(), 1, "still one container");
    assert_eq!(runtime.stopped().len(), 1, "still one stop");
    assert_eq!(
        runtime.probes().len(),
        1,
        "the one probe was the first run's; a finished rollback re-probes nothing"
    );
    assert_eq!(
        markers(&storage, app.id).await.len(),
        1,
        "one marker row for one rollback"
    );
    let audits = storage
        .query_audit(AuditQuery {
            kind: Some(AuditKind::Rollback),
            target: Some(format!("app:{}", app.id)),
            ..Default::default()
        })
        .await
        .expect("query audit");
    assert_eq!(
        audits.len(),
        1,
        "one rollback, one summary audit event — a re-run is not evidence twice over"
    );
    assert_eq!(
        again.last().marker_id,
        finished.marker_id,
        "and it names the same marker"
    );
}

/// A failed plan releases the lease it took, so a rollback that cannot
/// resolve a target does not lock the app out of its next deploy.
#[tokio::test]
async fn a_plan_that_fails_leaves_the_lease_behind_it() {
    let storage = fresh("lease").await;
    let app = registered_app(&storage, "api").await;

    let runtime = Arc::new(SwapRuntime::new(49170));
    let state = AppState {
        storage: Arc::new(storage.clone()) as Arc<dyn StoragePort>,
        runtime: runtime.clone() as Arc<dyn RuntimePort>,
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };

    // No deployments at all: the plan cannot find a current revision.
    let err = plan_rollback(&state, &request(app.id))
        .await
        .expect_err("nothing to roll back from");
    assert!(
        err.to_string().contains("no current deployment"),
        "and it says so: {err}"
    );

    // The lease is free again, so a deploy of the same app proceeds.
    storage
        .acquire_deploy_lease(app.id, "user:alice")
        .await
        .unwrap_or_else(|e| panic!("the failed plan left the app's lease held: {e}"));
}
