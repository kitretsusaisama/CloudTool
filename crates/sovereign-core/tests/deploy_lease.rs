//! Integration tests for the Apps & Deploy durable-deployment
//! contracts, against real sqlite storage (like `audit_ops.rs`, these
//! live here rather than in `src/` unit tests because the sqlite
//! dev-dependency forms a cycle with the lib under test).
//!
//! Covered:
//! * per-app deploy serialization (`DeploymentInProgress` conflict,
//!   no side effects for the loser);
//! * digest pinning (the row records what the runtime actually
//!   pulled, and the container is built from THAT ref);
//! * pull failure ordering (no row exists yet — audit instead);
//! * the lease is released on every exit path (success AND failure);
//! * startup reconciliation closes interrupted rows, cleans the
//!   candidate container, and frees stale-but-not-fresh leases.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sovereign_core::domain::{
    AppEnv, AppId, AuditKind, AuditQuery, Deployment, DeploymentEvent, DeploymentStatus, NewApp,
    NewDeployment, Strategy,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{
    container_name, ContainerSpec, HealthResult, RuntimePort, ServiceState, StoragePort,
};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::deploy::{self, DeployRequest};
use sovereign_core::use_cases::recover::reconcile_on_start;
use sovereign_core::use_cases::rollback::{start_rollback, RollbackRequest};
use sovereign_storage_sqlite::SqliteState;

/// Unique in-memory database name (each name is its own database).
fn mem_name(prefix: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

const PINNED: &str = "registry.example/acme/api@sha256:382a1f9f36b74cbbb1c1b9b7a5a5c6f6";

/// Runtime mock that records what the use case did, with a
/// configurable pull outcome:
///   * `pull_err: None` — pull succeeds and returns `pin` (the
///     digest-pinned ref a registry would produce);
///   * `pull_err: Some(msg)` — the pull fails with that message.
struct RecordingRuntime {
    pin: String,
    pull_err: Option<String>,
    local_digest: Option<String>,
    pulled: Mutex<Vec<String>>,
    specs: Mutex<Vec<ContainerSpec>>,
    stopped: Mutex<Vec<String>>,
    removed: Mutex<Vec<String>>,
}

impl RecordingRuntime {
    fn pinned() -> Self {
        Self {
            pin: PINNED.to_string(),
            pull_err: None,
            local_digest: None,
            pulled: Mutex::new(Vec::new()),
            specs: Mutex::new(Vec::new()),
            stopped: Mutex::new(Vec::new()),
            removed: Mutex::new(Vec::new()),
        }
    }

    /// Use when the failure mode under test is a broken registry.
    fn pull_fails(msg: &str) -> Self {
        Self {
            pull_err: Some(msg.to_string()),
            ..Self::pinned()
        }
    }
}

#[async_trait]
impl RuntimePort for RecordingRuntime {
    async fn pull_image(&self, image: &str) -> Result<String, AppError> {
        self.pulled.lock().unwrap().push(image.to_string());
        if let Some(e) = &self.pull_err {
            return Err(AppError::Upstream(e.clone()));
        }
        Ok(self.pin.clone())
    }
    async fn image_digest(&self, _image: &str) -> Result<Option<String>, AppError> {
        Ok(self.local_digest.clone())
    }
    async fn create_container(&self, spec: ContainerSpec) -> Result<String, AppError> {
        self.specs.lock().unwrap().push(spec);
        Ok("mock-container".into())
    }
    async fn start_container(&self, _: &str) -> Result<(), AppError> {
        Ok(())
    }
    async fn stop_container(&self, id: &str, _: Duration) -> Result<(), AppError> {
        self.stopped.lock().unwrap().push(id.to_string());
        Ok(())
    }
    async fn remove_container(&self, id: &str) -> Result<(), AppError> {
        self.removed.lock().unwrap().push(id.to_string());
        Ok(())
    }
    async fn healthcheck(
        &self,
        _: &str,
        _: u16,
        _: &str,
        _: Duration,
    ) -> Result<HealthResult, AppError> {
        Ok(HealthResult {
            ok: true,
            latency_ms: 1,
            error: None,
        })
    }
    async fn container_host_port(&self, _: &str, container_port: u16) -> Result<u16, AppError> {
        Ok(container_port)
    }
    async fn describe_service(&self, _: &str) -> Result<ServiceState, AppError> {
        Ok(ServiceState {
            running: true,
            ..Default::default()
        })
    }
}

/// Concrete builder the tests use: a per-test in-memory database, the
/// recording runtime shared via an Arc, and an AppState with no
/// proxy/secrets/backup (the deploy use case treats those as "not
/// configured").
async fn build(
    runtime: RecordingRuntime,
) -> (
    Arc<SqliteState>,
    Arc<dyn StoragePort>,
    Arc<RecordingRuntime>,
    AppState,
) {
    let sqlite = Arc::new(
        SqliteState::open_in_memory_named(&mem_name("deploy-lease"))
            .await
            .expect("open mem"),
    );
    let storage: Arc<dyn StoragePort> = sqlite.clone();
    let rt = Arc::new(runtime);
    let state = AppState {
        storage: storage.clone(),
        runtime: rt.clone(),
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };
    (sqlite, storage, rt, state)
}

async fn create_app(s: &dyn StoragePort, name: &str) -> AppId {
    s.create_app(
        NewApp {
            name: name.to_string(),
            owner: "user:alice".into(),
            env: AppEnv::Dev,
            config_yaml: "name: api\nframework: generic\nport: 8080\nhealth_path: /health\n".into(),
            health_path: Some("/health".into()),
            ..Default::default()
        },
        "user:alice",
    )
    .await
    .expect("create app")
    .id
}

async fn drive_to_healthy(s: &dyn StoragePort, app_id: AppId, image: &str) -> Deployment {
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
        .expect("begin_deployment");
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
            .expect("transition");
    }
    d
}

/// The core Apps & Deploy invariant: only one deploy per app at a
/// time. The loser gets a 409-class error and — this is the part the
/// audit cares about — zero side effects: no deployment row, no pull.
#[tokio::test]
async fn second_deploy_conflicts_and_creates_no_side_effects() {
    let (_, storage, runtime, state) = build(RecordingRuntime::pinned()).await;
    let app_id = create_app(&*storage, "api").await;

    // Another operator already holds the app's lease.
    storage
        .acquire_deploy_lease(app_id, "user:someone-else")
        .await
        .expect("pre-acquire");

    let req = DeployRequest {
        app_id,
        image_ref: Some("registry.example/acme/api:v1".into()),
        strategy: Strategy::BlueGreen,
        wait: false,
        job_id: None,
        progress: None,
        actor: "cli".into(),
    };
    let err = deploy::start_deploy(&state, req)
        .await
        .expect_err("a held lease must reject a second deploy");
    assert!(
        matches!(err, AppError::DeploymentInProgress(ref m) if m.contains("api")),
        "expected DeploymentInProgress naming the app, got: {err:?}"
    );

    // Zero side effects: no pull, no deployment row.
    assert!(runtime.pulled.lock().unwrap().is_empty(), "no pull");
    let rows = storage.list_deployments(app_id, 10).await.unwrap();
    assert!(rows.is_empty(), "no deployment row may be created");

    // The original holder still owns it.
    let leases = storage.list_deploy_leases().await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].holder, "user:someone-else");

    // Releasing frees it for the next deploy.
    storage
        .release_deploy_lease(app_id, "operator finished", "system")
        .await
        .unwrap();
    assert!(storage.list_deploy_leases().await.unwrap().is_empty());
}

/// A successful deploy must record the *pinned* ref (what the runtime
/// actually pulled) on the row AND release the lease — either of those
/// missing is the failure mode the serialization contract exists to
/// exclude.
#[tokio::test]
async fn deploy_pins_image_ref_and_releases_the_lease() {
    let (_, storage, runtime, state) = build(RecordingRuntime::pinned()).await;
    let app_id = create_app(&*storage, "api").await;

    let req = DeployRequest {
        app_id,
        image_ref: Some("registry.example/acme/api:v1".into()),
        strategy: Strategy::BlueGreen,
        wait: false, // stop at Starting; no real HTTP probe in the test
        job_id: None,
        progress: None,
        actor: "cli".into(),
    };
    let out = deploy::start_deploy(&state, req).await.expect("deploy");
    assert_eq!(out.deployment.status, DeploymentStatus::Starting);

    // The row records the pinned ref, not the mutable tag.
    assert_eq!(out.deployment.image_ref, PINNED);

    // The container was created from the pinned ref too.
    {
        let specs = runtime.specs.lock().unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].image, PINNED);
    } // guard dropped — no mutex across the await below

    // And the lease is gone again.
    assert!(
        storage.list_deploy_leases().await.unwrap().is_empty(),
        "a finished deploy must not keep the lease"
    );
}

/// A digest-pinned ref already present on the host must not make a
/// registry round-trip. The exact digest remains the deployment and
/// container image identity.
#[tokio::test]
async fn digest_pinned_redeploy_skips_pull_when_host_has_same_digest() {
    let mut runtime = RecordingRuntime::pinned();
    runtime.local_digest = Some("382a1f9f36b74cbbb1c1b9b7a5a5c6f6".into());
    let (_, storage, runtime, state) = build(runtime).await;
    let app_id = create_app(&*storage, "digest-local").await;

    let request = DeployRequest {
        app_id,
        image_ref: Some(PINNED.into()),
        strategy: Strategy::BlueGreen,
        wait: false,
        job_id: None,
        progress: None,
        actor: "cli".into(),
    };
    let result = deploy::start_deploy(&state, request).await.expect("deploy existing digest");
    assert_eq!(result.deployment.image_ref, PINNED);
    assert!(runtime.pulled.lock().unwrap().is_empty(), "matching local digest must skip pull");
    let specs = runtime.specs.lock().unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].image, PINNED);
}

/// A pull failure happens before the row exists — so nothing may be
/// written into `deployment` (no phantom Failed row for an image that
/// never arrived), but the audit log still says WHY, and the lease is
/// released so the app is not wedged.
#[tokio::test]
async fn pull_failure_leaves_no_row_and_audits_pull_failed() {
    let (_, storage, runtime, state) =
        build(RecordingRuntime::pull_fails("registry unreachable")).await;
    let app_id = create_app(&*storage, "api").await;

    let req = DeployRequest {
        app_id,
        image_ref: Some("registry.example/acme/api:v1".into()),
        strategy: Strategy::BlueGreen,
        wait: false,
        job_id: None,
        progress: None,
        actor: "cli".into(),
    };
    let err = deploy::start_deploy(&state, req)
        .await
        .expect_err("pull failure must fail the deploy");
    assert!(err.to_string().contains("pull_image"), "got: {err:?}");

    assert!(runtime.pulled.lock().unwrap().len() == 1);
    let rows = storage.list_deployments(app_id, 10).await.unwrap();
    assert!(
        rows.is_empty(),
        "a pull failure must not leave a phantom deployment row"
    );

    // The reason lives in the audit log.
    let events = storage
        .query_audit(AuditQuery {
            kind: Some(AuditKind::Deploy),
            target: Some(format!("app:{app_id}")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        events.iter().any(|ev| ev.payload["event"] == "pull_failed"),
        "expected a pull_failed audit event, got: {events:?}"
    );

    // And the app is immediately deployable again.
    assert!(
        storage.list_deploy_leases().await.unwrap().is_empty(),
        "a failed deploy must release the lease"
    );
}

/// Startup reconciliation: an interrupted (non-terminal) row is closed
/// as Failed with an honest message, the candidate container is
/// cleaned up, and a stale lease is released — and re-running is a
/// no-op.
#[tokio::test]
async fn reconcile_closes_incomplete_rows_and_frees_stale_leases() {
    let (sqlite, storage, runtime, state) = build(RecordingRuntime::pinned()).await;
    let app_id = create_app(&*storage, "api").await;

    // Simulate a crashed deploy: a row mid-flight + a held lease that
    // has been wedged for an hour (past the 15-minute grace).
    let mut dep = storage
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: "registry.example/acme/api:v1".into(),
                strategy: Strategy::BlueGreen,
                triggered_by: "user:crashed-operator".into(),
                risk_score: None,
                job_id: None,

            },
            "user:crashed-operator",
        )
        .await
        .unwrap();
    dep = storage
        .transition_deployment(
            dep.id,
            DeploymentEvent {
                to: DeploymentStatus::Building,
                error: None,
                failure: None,
                actor: "user:crashed-operator".into(),
            },
            "user:crashed-operator",
        )
        .await
        .unwrap();
    storage
        .acquire_deploy_lease(app_id, "user:crashed-operator")
        .await
        .unwrap();
    sqlx::query("UPDATE app SET deploy_lease_at = deploy_lease_at - 3600")
        .execute(sqlite.pool())
        .await
        .expect("backdate lease");

    let summary = reconcile_on_start(&state).await.expect("reconcile");
    assert_eq!(summary.deployments_failed, 1);
    assert_eq!(summary.leases_released, 1);

    // The row is closed honestly.
    let closed = storage.get_deployment(dep.id).await.unwrap().unwrap();
    assert_eq!(closed.status, DeploymentStatus::Failed);
    assert!(
        closed.error.as_deref().unwrap_or("").contains("recovered"),
        "the recovery message should say what happened: {:?}",
        closed.error
    );

    // The candidate container was cleaned up (stop + remove).
    let expected_name = container_name(app_id, dep.id);
    assert_eq!(
        runtime.stopped.lock().unwrap().as_slice(),
        [expected_name.as_str()]
    );
    assert_eq!(
        runtime.removed.lock().unwrap().as_slice(),
        [expected_name.as_str()]
    );

    // One explicit reconciliation audit event.
    let events = storage
        .query_audit(AuditQuery {
            kind: Some(AuditKind::Deploy),
            target: Some(format!("deployment:{}", dep.id)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|ev| ev.payload["event"] == "startup_reconciliation"),
        "expected a startup_reconciliation audit event: {events:?}"
    );

    // Idempotent: a second sweep has nothing to do.
    let summary = reconcile_on_start(&state).await.expect("reconcile again");
    assert_eq!(
        summary,
        sovereign_core::use_cases::recover::RecoverSummary::default()
    );
}

/// A lease that is younger than the grace period belongs to a
/// plausibly-live deploy and must NOT be stolen by a concurrent
/// daemon restart.
#[tokio::test]
async fn reconcile_leaves_a_fresh_lease_alone() {
    let (_, storage, _runtime, state) = build(RecordingRuntime::pinned()).await;
    let app_id = create_app(&*storage, "api").await;

    storage
        .acquire_deploy_lease(app_id, "user:live-operator")
        .await
        .unwrap();

    let summary = reconcile_on_start(&state).await.expect("reconcile");
    assert_eq!(summary.leases_released, 0, "no deployment rows either");
    assert_eq!(summary.deployments_failed, 0);

    let leases = storage.list_deploy_leases().await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].holder, "user:live-operator");
}

/// Rollbacks serialize against the same lease: a rollback while an
/// app's deploy lease is held must conflict — and a rollback itself
/// must release the lease when it lands.
#[tokio::test]
async fn rollback_conflicts_while_held_then_succeeds_and_releases() {
    let (_, storage, _runtime, state) = build(RecordingRuntime::pinned()).await;
    let app_id = create_app(&*storage, "api").await;
    drive_to_healthy(&*storage, app_id, "registry.example/acme/api:v1").await;
    drive_to_healthy(&*storage, app_id, "registry.example/acme/api:v2").await;

    // Held lease rejects the rollback.
    storage
        .acquire_deploy_lease(app_id, "user:someone-else")
        .await
        .unwrap();
    let req = RollbackRequest {
        app_id,
        to: None,
        actor: "cli".into(),
        reason: None,
    };
    let err = start_rollback(&state, req.clone())
        .await
        .expect_err("held lease must reject a rollback");
    assert!(
        matches!(err, AppError::DeploymentInProgress(_)),
        "got: {err:?}"
    );
    storage
        .release_deploy_lease(app_id, "operator finished", "system")
        .await
        .unwrap();

    // Free lease: the rollback lands and releases its own claim.
    let out = start_rollback(&state, req).await.expect("rollback");
    assert_eq!(out.deployment.status, DeploymentStatus::Healthy);
    assert!(
        storage.list_deploy_leases().await.unwrap().is_empty(),
        "rollback must release the lease"
    );
}
