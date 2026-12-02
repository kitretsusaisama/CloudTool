use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use sqlx::{sqlite::SqliteConnectOptions, sqlite::SqlitePoolOptions};
use std::str::FromStr;
use tempfile::tempdir;

#[tokio::test]
async fn open_existing_does_not_run_migrations_or_create_missing_files() {
    let directory = tempdir().expect("temporary directory");
    let path = directory.path().join("preexisting.db");
    let options = SqliteConnectOptions::from_str(&format!("sqlite:{}", path.display()))
        .expect("SQLite options")
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("create fixture database");
    sqlx::query("CREATE TABLE p13_sentinel (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .expect("create sentinel table");
    drop(pool);

    let state = SqliteState::open_existing(&path)
        .await
        .expect("open without migration");
    let sentinel: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='p13_sentinel'")
        .fetch_one(state.pool())
        .await
        .expect("read sentinel table");
    assert_eq!(sentinel.0, 1);
    assert_eq!(state.schema_version().await.expect("schema version"), None);
    drop(state);

    let missing = directory.path().join("must-not-be-created.db");
    assert!(SqliteState::open_existing(&missing).await.is_err());
    assert!(!missing.exists());
}
