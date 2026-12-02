// Regression test for the rollback health-probe bug.
//
// Before the fix, `sovereign-core/src/use_cases/rollback.rs` passed
// the *image reference* as the HTTP request path:
//
//     runtime.healthcheck(&id, 8080, target.image_ref.as_str(), …)
//
// With `image_ref = "nginx:alpine"` the probe sent
// `GET nginx:alpine HTTP/1.1`, never got a 2xx, and so **every**
// rollback failed and restored the original container. The rollback
// feature was unreachable.
//
// The fix resolves the app's registered `health_path` (and port) and
// probes that instead.
//
// This test lives in `sovereign-storage-sqlite/tests/` because it
// needs a real `StoragePort` implementation — `sovereign-core` is
// deliberately adapter-free, so the rollback use case cannot be
// exercised from inside the core crate.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sovereign_core::domain::{
    AppEnv, DeploymentEvent, DeploymentStatus, NewApp, NewDeployment, Strategy,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{ContainerSpec, HealthResult, RuntimePort, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::rollback::{start_rollback, RollbackRequest};
use sovereign_storage_sqlite::SqliteState;

/// Records what the runtime was asked to probe, so the test can assert
/// on the path and the port the use case chose.
#[derive(Debug, Default)]
struct RecordingRuntime {
    probes: std::sync::Mutex<Vec<(u16, String)>>,
    /// The port the runtime reports the container was published on.
    published_port: std::sync::atomic::AtomicU16,
}

impl RecordingRuntime {
    fn new(published_port: u16) -> Self {
        Self {
            probes: std::sync::Mutex::new(Vec::new()),
            published_port: std::sync::atomic::AtomicU16::new(published_port),
        }
    }
}

#[async_trait]
impl RuntimePort for RecordingRuntime {
    async fn pull_image(&self, image: &str) -> Result<String, AppError> {
        Ok(image.to_owned())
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
    async fn healthcheck(
        &self,
        _id: &str,
        port: u16,
        path: &str,
        _t: Duration,
    ) -> Result<HealthResult, AppError> {
        self.probes.lock().unwrap().push((port, path.to_string()));
        Ok(HealthResult {
            ok: true,
            latency_ms: 1,
            error: None,
        })
    }
    async fn container_host_port(&self, _id: &str, _container_port: u16) -> Result<u16, AppError> {
        Ok(self
            .published_port
            .load(std::sync::atomic::Ordering::SeqCst))
    }
    async fn describe_service(
        &self,
        _id: &str,
    ) -> Result<sovereign_core::ports::ServiceState, AppError> {
        Ok(sovereign_core::ports::ServiceState {
            running: true,
            ..Default::default()
        })
    }
}

/// A uniquely-named in-memory database, so the tests can run in
/// parallel without contending on a SQLite file lock.
async fn fresh(name: &str) -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    SqliteState::open_in_memory_named(&format!("rb-{pid}-{n}-{name}"))
        .await
        .expect("open in-memory")
}

/// A registered app with a non-default port and health path — the
/// shape `sovereign init` writes for a FastAPI app.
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

/// Walk a deployment to `Healthy` the way the deploy use case does.
async fn drive_to_healthy(
    storage: &SqliteState,
    app_id: sovereign_core::domain::AppId,
    image: &str,
) -> sovereign_core::domain::Deployment {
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

/// The rollback must probe the app's **health path**, not the image
/// reference. This is the regression that made every rollback fail.
#[tokio::test]
async fn rollback_probes_the_apps_health_path_not_the_image_ref() {
    let storage = fresh("probe").await;
    let app = registered_app(&storage, "rb").await;

    // Two healthy versions: v1, then v2. v2 is the current one.
    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v1").await;
    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v2").await;

    let runtime = Arc::new(RecordingRuntime::new(49152));
    let state = AppState {
        storage: Arc::new(storage.clone()) as Arc<dyn StoragePort>,
        runtime: runtime.clone() as Arc<dyn RuntimePort>,
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from(":memory:"),
    };

    let result = start_rollback(
        &state,
        RollbackRequest {
            app_id: app.id,
            to: None,
            // The local operator, which is what `sovereign rollback` runs
            // as. A bare username would resolve to `Anonymous`, and
            // anonymous is denied by default (W2).
            actor: "cli".into(),
            reason: None,
        },
    )
    .await
    .expect("rollback must succeed");

    // The rolled-back-to version is v1.
    assert_eq!(result.target_image, "ghcr.io/me/api:v1");

    let probes = runtime.probes.lock().unwrap();
    assert_eq!(probes.len(), 1, "exactly one health probe per rollback");
    let (port, path) = &probes[0];
    assert_eq!(
        path, "/healthz",
        "the probe must use the app's health_path, not the image ref"
    );
    assert_eq!(
        *port, 49152,
        "the probe must target the port the container was published on"
    );
    assert_ne!(
        path, "ghcr.io/me/api:v1",
        "the image ref must never be used as an HTTP path"
    );
}

/// The rollback marker row — the one `get_current_deployment` returns
/// next — must carry the host port the restored version is serving
/// on, so the next route refresh points at a live port.
#[tokio::test]
async fn rollback_marker_records_the_host_port() {
    let storage = fresh("marker").await;
    let app = registered_app(&storage, "rb-marker").await;

    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v1").await;
    drive_to_healthy(&storage, app.id, "ghcr.io/me/api:v2").await;

    let runtime = Arc::new(RecordingRuntime::new(49160));
    let state = AppState {
        storage: Arc::new(storage.clone()) as Arc<dyn StoragePort>,
        runtime: runtime.clone() as Arc<dyn RuntimePort>,
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from(":memory:"),
    };

    let result = start_rollback(
        &state,
        RollbackRequest {
            app_id: app.id,
            to: None,
            // The local operator, which is what `sovereign rollback` runs
            // as. A bare username would resolve to `Anonymous`, and
            // anonymous is denied by default (W2).
            actor: "cli".into(),
            reason: None,
        },
    )
    .await
    .expect("rollback must succeed");

    assert_eq!(
        result.deployment.host_port,
        Some(49160),
        "the rollback marker must record the host port of the version now serving"
    );
}
