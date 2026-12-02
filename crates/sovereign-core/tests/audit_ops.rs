//! Integration tests for the ops audit trail: the rollback summary
//! event and the update apply/rollback events, against real sqlite
//! storage. Like `migrate_integration.rs`, these live here rather
//! than in `src/` unit tests because the sqlite dev-dependency forms
//! a cycle with the lib under test (two crate instances => the
//! `StoragePort` trait identity would not match).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sovereign_core::domain::{
    AppEnv, AppId, AuditKind, Deployment, DeploymentEvent, DeploymentStatus, NewApp, NewDeployment,
    Strategy,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{ContainerSpec, HealthResult, RuntimePort, ServiceState, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::rollback::{start_rollback, RollbackRequest};
use sovereign_core::use_cases::update::{apply_update, rollback_update};
use sovereign_storage_sqlite::SqliteState;
use tempfile::tempdir;

/// Unique in-memory database name (each name is its own database).
fn mem_name(prefix: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

/// Runtime mock: everything succeeds, healthcheck always passes.
struct MockRuntime;

#[async_trait]
impl RuntimePort for MockRuntime {
    async fn pull_image(&self, image: &str) -> Result<String, AppError> {
        Ok(image.to_owned())
    }
    async fn create_container(&self, _: ContainerSpec) -> Result<String, AppError> {
        Ok("mock-container".into())
    }
    async fn start_container(&self, _: &str) -> Result<(), AppError> {
        Ok(())
    }
    async fn stop_container(&self, _: &str, _: Duration) -> Result<(), AppError> {
        Ok(())
    }
    async fn remove_container(&self, _: &str) -> Result<(), AppError> {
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

/// `start_rollback` must leave ONE summary `rollback` audit event that
/// answers "from what, to what, by whom" — alongside the transactional
/// transition rows. Regression: the path previously wrote only
/// per-transition events, so `kind::ROLLBACK` summaries never existed.
#[tokio::test]
async fn start_rollback_writes_summary_audit_event() {
    let storage: Arc<dyn StoragePort> = Arc::new(
        SqliteState::open_in_memory_named(&mem_name("rb-audit"))
            .await
            .unwrap(),
    );

    let app = storage
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "user:alice".into(),
                env: AppEnv::Dev,
                git_repo: None,
                image_ref: Some("registry.local/app:v2".into()),
                config_yaml: "kind: app\nname: api\n".into(),
                health_path: Some("/health".into()),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");

    // v1 serving, then — after a distinct Unix second, because the
    // "previous healthy" lookup uses a STRICT `started_at <` — v2
    // becomes current.
    let v1 = drive_to_healthy(&*storage, app.id, "registry.local/app:v1").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let v2 = drive_to_healthy(&*storage, app.id, "registry.local/app:v2").await;

    let state = AppState {
        storage: storage.clone(),
        runtime: Arc::new(MockRuntime),
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: std::path::PathBuf::from("(test-no-db)"),
    };

    let result = start_rollback(
        &state,
        RollbackRequest {
            app_id: app.id,
            to: None,
            actor: "cli".to_string(),
            reason: None,
        },
    )
    .await
    .expect("rollback succeeds");

    // Rolled back TO v1 (now serving).
    assert_eq!(result.target_image, "registry.local/app:v1");
    assert_eq!(
        result.deployment.target_deployment_id,
        Some(v2.id),
        "marker must point at the replaced deployment"
    );
    let replaced = storage.get_deployment(v2.id).await.unwrap().unwrap();
    assert_eq!(replaced.status, DeploymentStatus::RolledBack);

    // Exactly the summary event an auditor needs.
    let events = storage.query_audit(Default::default()).await.unwrap();
    let rb = events
        .iter()
        .find(|e| {
            e.kind == AuditKind::Rollback
                && e.payload.get("action").and_then(|v| v.as_str()) == Some("rollback")
        })
        .unwrap_or_else(|| panic!("rollback summary audit event missing; got {events:?}"));
    assert_eq!(rb.actor, "user:cli");
    assert_eq!(
        rb.target.as_deref(),
        Some(format!("app:{}", app.id).as_str())
    );
    assert_eq!(
        rb.payload["from_deployment"],
        serde_json::to_value(v2.id).unwrap()
    );
    assert_eq!(
        rb.payload["to_deployment"],
        serde_json::to_value(v1.id).unwrap()
    );
    assert_eq!(rb.payload["from_image"], "registry.local/app:v2");
    assert_eq!(rb.payload["image"], "registry.local/app:v1");
}

/// Swapping the running executable must leave an audit trail, not just
/// an `update_history` row: apply and rollback each write a `system`
/// event with the acting principal, and the binary lands back where it
/// started.
#[tokio::test]
async fn update_apply_and_rollback_write_audit_events() {
    let storage: Arc<dyn StoragePort> = Arc::new(
        SqliteState::open_in_memory_named(&mem_name("upd-audit"))
            .await
            .unwrap(),
    );

    let dir = tempdir().unwrap();
    let current = dir.path().join("sovereign");
    let backup = dir.path().join("backups");
    tokio::fs::create_dir(&backup).await.unwrap();
    tokio::fs::write(&current, b"OLD-BINARY-BYTES")
        .await
        .unwrap();
    let new = dir.path().join("sovereign-new");
    tokio::fs::write(&new, b"NEW-BINARY-BYTES").await.unwrap();

    let record = apply_update(
        &new,
        &current,
        &backup,
        "0.2.0",
        "stable",
        "cli",
        storage.clone(),
    )
    .await
    .expect("apply");
    assert_eq!(
        tokio::fs::read(&current).await.unwrap(),
        b"NEW-BINARY-BYTES",
        "binary swapped"
    );

    let events = storage.query_audit(Default::default()).await.unwrap();
    let applied = events
        .iter()
        .find(|e| e.payload.get("action").and_then(|v| v.as_str()) == Some("apply"))
        .unwrap_or_else(|| panic!("apply audit event missing; got {events:?}"));
    assert_eq!(applied.kind, AuditKind::System);
    assert_eq!(applied.actor, "cli");
    assert_eq!(applied.payload["to_version"], "0.2.0");
    assert_eq!(applied.payload["sha256"], record.sha256);

    // The apply is a visible history row while it is active...
    let last = storage.last_update().await.unwrap().expect("history row");
    assert_eq!(last.sha256, record.sha256);

    let from_version = record.from_version.clone();

    // Roll back to the backup binary.
    rollback_update(&record, &current, "operator rollback", "cli", storage.clone())
        .await
        .expect("rollback");
    assert_eq!(
        tokio::fs::read(&current).await.unwrap(),
        b"OLD-BINARY-BYTES",
        "previous binary restored"
    );

    let events = storage.query_audit(Default::default()).await.unwrap();
    let rolled = events
        .iter()
        .find(|e| e.payload.get("action").and_then(|v| v.as_str()) == Some("rollback"))
        .unwrap_or_else(|| panic!("rollback audit event missing; got {events:?}"));
    assert_eq!(rolled.kind, AuditKind::System);
    assert_eq!(rolled.actor, "cli");
    assert_eq!(rolled.payload["from_version"], "0.2.0");
    assert_eq!(rolled.payload["to_version"], from_version);

    // ...and `rollback_update` stamps it: `last_update` only returns
    // rows with `rolled_back_at IS NULL`, so the row disappearing
    // proves the stamp landed (the port exposes no other reader).
    assert!(
        storage.last_update().await.unwrap().is_none(),
        "history row must be stamped rolled_back after rollback"
    );
}
