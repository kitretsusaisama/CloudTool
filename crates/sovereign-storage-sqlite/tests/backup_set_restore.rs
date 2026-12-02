use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

use async_trait::async_trait;
use sovereign_backup::FileBackupSink;
use sovereign_core::domain::{
    AppEnv, BackupManifest, BackupRetentionPolicy, BackupScope, BackupSetState, NewApp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{BackupSink, ContainerSpec, HealthResult, RuntimePort, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::backup::{
    create_backup_set, prune_backup_sets, verify_backup_set,
};
use sovereign_core::use_cases::restore::{execute_restore, RestoreRequest};
use sovereign_storage_sqlite::SqliteState;

struct MockRuntime;

#[async_trait]
impl RuntimePort for MockRuntime {
    async fn pull_image(&self, img: &str) -> Result<String, AppError> {
        Ok(img.to_string())
    }
    async fn create_container(&self, _spec: ContainerSpec) -> Result<String, AppError> {
        Ok("mock".into())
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
        _port: u16,
        _path: &str,
        _t: Duration,
    ) -> Result<HealthResult, AppError> {
        Ok(HealthResult {
            ok: true,
            latency_ms: 1,
            error: None,
        })
    }
    async fn container_host_port(&self, _id: &str, port: u16) -> Result<u16, AppError> {
        Ok(port)
    }
    async fn describe_service(&self, _id: &str) -> Result<sovereign_core::ports::ServiceState, AppError> {
        Ok(sovereign_core::ports::ServiceState::default())
    }
}

async fn setup_env() -> (tempfile::TempDir, AppState, std::path::PathBuf) {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("sovereign_live.db");
    let sink_dir = dir.path().join("sink");

    let storage: Arc<dyn StoragePort> = Arc::new(
        SqliteState::open(&db_path)
            .await
            .expect("open sqlite state"),
    );
    let sink: Arc<dyn BackupSink> = Arc::new(FileBackupSink::new(sink_dir));

    let state = AppState {
        storage,
        runtime: Arc::new(MockRuntime),
        proxy: None,
        secrets: None,
        backup: Some(sink),
        native: None,
        wake: Default::default(),
        db_path: db_path.clone(),
    };

    (dir, state, db_path)
}

#[tokio::test]
async fn test_state_scoped_backup_set_creation() {
    let (_dir, state, _db_path) = setup_env().await;

    // Seed an app
    let app = state
        .storage
        .create_app(
            NewApp {
                name: "api-service".into(),
                owner: "user:alice".into(),
                env: AppEnv::Prod,
                config_yaml: "name: api-service\n".into(),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    assert_eq!(app.name, "api-service");

    let set = create_backup_set(
        &state,
        BackupScope::State,
        None,
        "operator",
    )
    .await
    .expect("create state-scoped backup set");

    assert_eq!(set.scope, BackupScope::State);
    assert_eq!(set.state, BackupSetState::Complete);
    assert_eq!(set.data_epoch, 0);

    let artifacts = state
        .storage
        .list_backup_artifacts(set.id)
        .await
        .expect("list artifacts");

    // Must have at least state SQLite artifact and config artifact
    assert!(artifacts.len() >= 2);
    assert!(artifacts.iter().any(|a| a.target == "state"));
    assert!(artifacts.iter().any(|a| a.target == "config"));

    // Verify manifest contents
    let manifest: BackupManifest =
        serde_json::from_str(&set.manifest_json).expect("deserialize manifest");
    assert_eq!(manifest.set_id, set.id);
    assert_eq!(manifest.data_epoch, 0);
    assert_eq!(manifest.scope, BackupScope::State);
    assert_eq!(manifest.artifacts.len(), artifacts.len());
}

#[tokio::test]
async fn test_app_scoped_backup_set_scratch_filter() {
    let (_dir, state, _db_path) = setup_env().await;

    let app_a = state
        .storage
        .create_app(
            NewApp {
                name: "app-a".into(),
                owner: "user:alice".into(),
                env: AppEnv::Prod,
                config_yaml: "name: app-a\n".into(),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app_a");

    let app_b = state
        .storage
        .create_app(
            NewApp {
                name: "app-b".into(),
                owner: "user:bob".into(),
                env: AppEnv::Prod,
                config_yaml: "name: app-b\n".into(),
                ..Default::default()
            },
            "user:bob",
        )
        .await
        .expect("create app_b");

    let set = create_backup_set(
        &state,
        BackupScope::App,
        Some("app-a"),
        "operator",
    )
    .await
    .expect("create app-scoped backup set");

    assert_eq!(set.scope, BackupScope::App);
    assert_eq!(set.app_id, Some(app_a.id));

    let artifacts = state
        .storage
        .list_backup_artifacts(set.id)
        .await
        .expect("list artifacts");
    let state_art = artifacts
        .iter()
        .find(|a| a.kind == sovereign_core::domain::ArtifactKind::Sqlite)
        .expect("app state artifact");

    // Fetch the artifact bytes from the sink and inspect with SQLite
    let sink = state.backup.as_ref().unwrap();
    let bytes = sink.get_object(&state_art.sink_key).await.expect("get object");

    let scratch_file = tempfile::NamedTempFile::new().expect("temp file");
    tokio::fs::write(scratch_file.path(), bytes)
        .await
        .expect("write scratch");

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let connect = SqliteConnectOptions::new()
        .filename(scratch_file.path())
        .read_only(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(connect)
        .await
        .expect("connect to scratch");

    let app_names: Vec<(String,)> = sqlx::query_as("SELECT name FROM app")
        .fetch_all(&pool)
        .await
        .expect("query apps");

    let names: Vec<String> = app_names.into_iter().map(|(n,)| n).collect();
    assert!(names.contains(&"app-a".to_string()));
    assert!(
        !names.contains(&"app-b".to_string()),
        "scratch DB for app-a MUST filter out app-b!"
    );
    let _ = app_b;
}

#[tokio::test]
async fn test_epoch_guard_refusal_and_force_restore() {
    let (_dir, state, _db_path) = setup_env().await;

    let set = create_backup_set(
        &state,
        BackupScope::State,
        None,
        "operator",
    )
    .await
    .expect("create backup set");
    assert_eq!(set.data_epoch, 0);

    // Bump epoch on live
    let new_epoch = state.storage.increment_data_epoch().await.expect("bump epoch");
    assert_eq!(new_epoch, 1);
    assert_eq!(state.storage.get_data_epoch().await.unwrap(), 1);

    // Normal restore should be refused by epoch guard
    let err = execute_restore(
        &state,
        RestoreRequest {
            set_id: set.id,
            to: None,
            force: false,
            reason: None,
        },
        "operator",
    )
    .await
    .expect_err("must be refused by epoch guard");

    match err {
        AppError::Validation(msg) => {
            assert!(msg.contains("refuse"), "message must mention refuse: {msg}");
            assert!(msg.contains("0"), "message must contain set epoch 0: {msg}");
            assert!(msg.contains("1"), "message must contain current epoch 1: {msg}");
        }
        other => panic!("expected Validation error, got {other:?}"),
    }

    // Force without reason must also be refused
    let err_no_reason = execute_restore(
        &state,
        RestoreRequest {
            set_id: set.id,
            to: None,
            force: true,
            reason: Some("   ".into()),
        },
        "operator",
    )
    .await
    .expect_err("force without reason must be refused");
    assert!(matches!(err_no_reason, AppError::Validation(_)));

    // Force with non-empty reason succeeds and increments data epoch
    let restored = execute_restore(
        &state,
        RestoreRequest {
            set_id: set.id,
            to: None,
            force: true,
            reason: Some("Disaster recovery override".into()),
        },
        "operator",
    )
    .await
    .expect("force restore with reason must succeed");

    assert_eq!(restored.id, set.id);
    let final_epoch = state.storage.get_data_epoch().await.expect("final epoch");
    assert_eq!(final_epoch, 2, "post-restore live epoch must increment");
}

#[tokio::test]
async fn test_corrupted_artifact_precheck_rejection() {
    let (_dir, state, _db_path) = setup_env().await;

    let set = create_backup_set(
        &state,
        BackupScope::State,
        None,
        "operator",
    )
    .await
    .expect("create backup set");

    let artifacts = state
        .storage
        .list_backup_artifacts(set.id)
        .await
        .expect("artifacts");
    let first = &artifacts[0];

    // Corrupt the object in the sink
    let sink = state.backup.as_ref().unwrap();
    sink.put_object(&first.sink_key, b"corrupted bytes")
        .await
        .expect("put corrupted object");

    // Attempting restore must fail at precheck before any mutation
    let err = execute_restore(
        &state,
        RestoreRequest {
            set_id: set.id,
            to: None,
            force: false,
            reason: None,
        },
        "operator",
    )
    .await
    .expect_err("restore must reject corrupted artifact");

    match err {
        AppError::Validation(msg) => {
            assert!(
                msg.contains("digest mismatch"),
                "error must state digest mismatch: {msg}"
            );
        }
        other => panic!("expected Validation error, got {other:?}"),
    }
}

#[tokio::test]
async fn test_verify_drill_and_integrity_check() {
    let (_dir, state, _db_path) = setup_env().await;

    let set = create_backup_set(
        &state,
        BackupScope::State,
        None,
        "operator",
    )
    .await
    .expect("create backup set");

    // Drill on good set marks it Verified
    let verified_set = verify_backup_set(&state, set.id, "operator")
        .await
        .expect("verify backup set");
    assert_eq!(verified_set.state, BackupSetState::Verified);
    assert!(verified_set.verified_at.is_some());

    // Single flipped byte fails at digest verification
    let artifacts = state
        .storage
        .list_backup_artifacts(set.id)
        .await
        .expect("artifacts");
    let sqlite_art = artifacts
        .iter()
        .find(|a| a.target == "state")
        .expect("state artifact");

    let sink = state.backup.as_ref().unwrap();
    let mut bytes = sink.get_object(&sqlite_art.sink_key).await.expect("bytes");
    // Flip one byte
    bytes[50] ^= 0xFF;
    sink.put_object(&sqlite_art.sink_key, &bytes)
        .await
        .expect("write modified artifact");

    let drill_err = verify_backup_set(&state, set.id, "operator")
        .await
        .expect_err("tampered artifact must fail verify drill");

    match drill_err {
        AppError::Validation(msg) => {
            assert!(
                msg.contains("digest mismatch"),
                "verify drill must detect digest mismatch: {msg}"
            );
        }
        other => panic!("expected Validation error, got {other:?}"),
    }
}

#[tokio::test]
async fn test_retention_pruning_never_deletes_only_verified_set() {
    let (_dir, state, _db_path) = setup_env().await;

    // Create 3 sets
    let set1 = create_backup_set(&state, BackupScope::State, None, "operator")
        .await
        .expect("set 1");
    let set2 = create_backup_set(&state, BackupScope::State, None, "operator")
        .await
        .expect("set 2");
    let set3 = create_backup_set(&state, BackupScope::State, None, "operator")
        .await
        .expect("set 3");

    // Verify only set2
    let verified_set2 = verify_backup_set(&state, set2.id, "operator")
        .await
        .expect("verify set 2");
    assert_eq!(verified_set2.state, BackupSetState::Verified);

    // Prune with keep_last = 1
    // Without the invariant, set3 (the newest) would be kept and set2 and set1 deleted.
    // With the invariant: set2 is the ONLY verified set, so it MUST NEVER be deleted!
    let deleted = prune_backup_sets(
        &state,
        BackupRetentionPolicy {
            keep_last: Some(1),
            older_than: None,
            scope: Some(BackupScope::State),
        },
        "operator",
    )
    .await
    .expect("prune");

    assert!(
        !deleted.contains(&set2.id),
        "set2 is the only verified set and MUST NOT be deleted! Deleted: {deleted:?}"
    );

    // Set 2 still exists in storage
    let fetched_set2 = state.storage.get_backup_set(set2.id).await.unwrap();
    assert!(fetched_set2.is_some());

    let _ = (set1, set3);
}
