//! P20 SQLite concurrency qualification.
//!
//! The production pool remains one connection until this test is run in Rust
//! CI. The candidate reader pool deliberately uses four connections; one
//! independent writer pool exercises WAL's reader/writer coexistence.

use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Executor, SqlitePool};
use tempfile::tempdir;
use tokio::time::Instant;

fn connect_options(path: &std::path::Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10))
        .pragma("cache_size", "-16000")
        .pragma("temp_store", "MEMORY")
        .pragma("wal_autocheckpoint", "4000")
}

async fn pool(path: &std::path::Path, max_connections: u32) -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(connect_options(path))
        .await
        .expect("open qualified pool")
}

#[tokio::test]
async fn eight_readers_and_one_writer_run_for_five_seconds_without_lock_or_pool_timeouts() {
    let dir = tempdir().expect("temp dir");
    let path = dir.path().join("concurrency.db");
    // Run migrations and put the file in WAL mode before opening candidate pools.
    let initialized = sovereign_storage_sqlite::SqliteState::open(&path)
        .await
        .expect("initialize database");
    initialized.optimize_and_close().await;
    drop(initialized);

    let readers = pool(&path, 4).await;
    let writer = pool(&path, 1).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut tasks = Vec::new();

    for _ in 0..8 {
        let pool = readers.clone();
        tasks.push(tokio::spawn(async move {
            let mut operations = 0_u64;
            while Instant::now() < deadline {
                let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app")
                    .fetch_one(&pool)
                    .await
                    .map_err(|error| format!("reader app query: {error}"))?;
                let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_event")
                    .fetch_one(&pool)
                    .await
                    .map_err(|error| format!("reader audit query: {error}"))?;
                let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deployment")
                    .fetch_one(&pool)
                    .await
                    .map_err(|error| format!("reader deployment query: {error}"))?;
                operations += 3;
            }
            Ok::<u64, String>(operations)
        }));
    }

    let writer_task = tokio::spawn(async move {
        let mut operations = 0_u64;
        while Instant::now() < deadline {
            sqlx::query(
                "INSERT INTO audit_event (ts, actor, kind, target, payload, policy_decision) \
                 VALUES (unixepoch(), 'system:p20-concurrency', 'system', 'test:writer', '{}', NULL)",
            )
            .execute(&writer)
            .await
            .map_err(|error| format!("writer insert: {error}"))?;
            operations += 1;
        }
        Ok::<u64, String>(operations)
    });

    let mut reader_operations = 0_u64;
    for task in tasks {
        reader_operations += task
            .await
            .expect("reader task join")
            .expect("reader query must not lock or time out");
    }
    let writer_operations = writer_task
        .await
        .expect("writer task join")
        .expect("writer must not lock or time out");

    assert!(reader_operations > 0, "readers must perform work");
    assert!(writer_operations > 0, "writer must perform work");
    readers.close().await;
}

#[tokio::test]
async fn wal_reader_completes_while_another_connection_holds_an_uncommitted_writer() {
    let dir = tempdir().expect("temp dir");
    let path = dir.path().join("wal-reader.db");
    let initialized = sovereign_storage_sqlite::SqliteState::open(&path)
        .await
        .expect("initialize database");
    initialized.optimize_and_close().await;
    drop(initialized);

    let writer = pool(&path, 1).await;
    let reader = pool(&path, 1).await;
    let mut transaction = writer.begin().await.expect("begin write transaction");
    sqlx::query(
        "INSERT INTO audit_event (ts, actor, kind, target, payload, policy_decision) \
         VALUES (unixepoch(), 'system:p20-wal', 'system', 'test:uncommitted', '{}', NULL)",
    )
    .execute(&mut *transaction)
    .await
    .expect("write uncommitted audit event");

    let count = tokio::time::timeout(Duration::from_secs(1), async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM audit_event")
            .fetch_one(&reader)
            .await
    })
    .await
    .expect("WAL reader must not wait behind an uncommitted writer")
    .expect("reader query must succeed");
    assert_eq!(count, 0, "reader must see a consistent committed snapshot");

    transaction.commit().await.expect("commit writer");
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_event")
        .fetch_one(&reader)
        .await
        .expect("read after commit");
    assert_eq!(after, 1);
    writer.close().await;
    reader.close().await;
}
