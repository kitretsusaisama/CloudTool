use sovereign_core::domain::{GitSource, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

#[tokio::test]
async fn git_source_roundtrip_and_cas() {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let store = SqliteState::open_in_memory_named(&format!("git-source-{n}"))
        .await
        .expect("open db");

    let app = store
        .create_app(
            sovereign_core::domain::NewApp {
                name: "git-test-app".into(),
                owner: "user:alice".into(),
                config_yaml: "name: git-test-app".into(),
                ..Default::default()
            },
            "user:alice",
        )
        .await
        .expect("create app");
    let app_id = app.id;

    let source = GitSource {
        app_id,
        repo_url: "git@github.com:org/repo.git".into(),
        git_ref: "refs/heads/main".into(),
        key_secret_ref: Some("deploy_key".into()),
        subpath: Some("services/api".into()),
        auto_pull: true,
        poll_interval_secs: Some(60),
        last_observed_commit: None,
        last_deployed_commit: None,
        force_push_redeploys: false,
        created_at: Timestamp(1000),
        updated_at: Timestamp(1000),
    };

    // Upsert and get
    store.upsert_git_source(source.clone()).await.unwrap();
    let read = store.get_git_source(app_id).await.unwrap().expect("found");
    assert_eq!(read.repo_url, source.repo_url);
    assert_eq!(read.subpath.as_deref(), Some("services/api"));
    assert!(read.auto_pull);

    // List pollable
    let pollable = store.list_pollable_sources().await.unwrap();
    assert_eq!(pollable.len(), 1);
    assert_eq!(pollable[0].app_id, app_id);

    // Record observed commit CAS
    // Initially None -> "commit-1"
    let ok1 = store
        .record_observed_commit(app_id, None, "commit-1", Timestamp(1010))
        .await
        .unwrap();
    assert!(ok1, "first observed commit landed");

    // Conflict: expected None but it is now "commit-1"
    let ok_conflict = store
        .record_observed_commit(app_id, None, "commit-2", Timestamp(1020))
        .await
        .unwrap();
    assert!(!ok_conflict, "stale CAS write must be refused");

    // Success CAS: "commit-1" -> "commit-2"
    let ok2 = store
        .record_observed_commit(app_id, Some("commit-1"), "commit-2", Timestamp(1020))
        .await
        .unwrap();
    assert!(ok2, "CAS with correct prev succeeded");

    // Deployed commit CAS
    let dep_ok = store
        .record_deployed_commit(app_id, None, "commit-2", Timestamp(1030))
        .await
        .unwrap();
    assert!(dep_ok);

    let final_read = store.get_git_source(app_id).await.unwrap().unwrap();
    assert_eq!(final_read.last_observed_commit.as_deref(), Some("commit-2"));
    assert_eq!(final_read.last_deployed_commit.as_deref(), Some("commit-2"));

    // Delete
    let deleted = store.delete_git_source(app_id).await.unwrap();
    assert!(deleted);
    assert!(store.get_git_source(app_id).await.unwrap().is_none());
}

