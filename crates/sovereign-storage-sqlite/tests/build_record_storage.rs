use sovereign_core::domain::{BuildId, BuildState, NewApp, NewBuildRecord, Timestamp};
use sovereign_core::ports::build::{BuildEngineKind, BuildNetwork, ImageDigest};
use sovereign_core::ports::storage::StoragePort;
use sovereign_storage_sqlite::SqliteState;

#[tokio::test]
async fn build_record_lifecycle_persistence() {
    let state = SqliteState::open_in_memory().await.unwrap();

    let app = state
        .create_app(NewApp {
            name: "build-test-app".to_string(),
            owner: "test-user".to_string(),
            config_yaml: "name: build-test-app".to_string(),
            ..Default::default()
        }, "test")
        .await
        .unwrap();

    let build_id = BuildId::new();
    let new_record = NewBuildRecord {
        id: build_id,
        app_id: app.id,
        job_id: None,
        commit_sha: "abc1234567890".to_string(),
        repo_url: "https://github.com/org/repo.git".to_string(),
        subpath: Some("backend".to_string()),
        dockerfile: "Dockerfile".to_string(),
        engine_kind: BuildEngineKind::Docker,
        engine_version: "27.3.1".to_string(),
        rootless: false,
        network_policy: BuildNetwork::Registry,
        started_at: Timestamp(1700000000),
    };

    let inserted = state.insert_build_record(new_record).await.unwrap();
    assert_eq!(inserted.id, build_id);
    assert_eq!(inserted.state, BuildState::Running);

    let fetched = state.get_build_record(build_id).await.unwrap().unwrap();
    assert_eq!(fetched.commit_sha, "abc1234567890");
    assert_eq!(fetched.subpath.as_deref(), Some("backend"));

    let invalid_update = state
        .update_build_record_state(
            build_id,
            BuildState::Succeeded,
            Some("sha256:deadbeef"),
            None,
            Some("build-logs-invalid"),
            Some(Timestamp(1700000050)),
        )
        .await;
    assert!(invalid_update.is_err());
    let unchanged = state.get_build_record(build_id).await.unwrap().unwrap();
    assert_eq!(unchanged.state, BuildState::Running);
    assert_eq!(unchanged.image_digest, None);

    let updated = state
        .update_build_record_state(
            build_id,
            BuildState::Succeeded,
            Some("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            None,
            Some("build-logs-1"),
            Some(Timestamp(1700000100)),
        )
        .await
        .unwrap();
    assert!(updated);

    let final_record = state.get_build_record(build_id).await.unwrap().unwrap();
    assert_eq!(final_record.state, BuildState::Succeeded);
    assert_eq!(
        final_record.image_digest,
        Some(ImageDigest::new("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"))
    );
    assert_eq!(final_record.finished_at, Some(Timestamp(1700000100)));

    let list = state.list_build_records(app.id, 10).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, build_id);
}

