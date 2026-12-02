use sovereign_core::domain::{AuditKind, AuditQuery, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use sqlx::Executor;

#[tokio::test]
async fn sqlite_performance_pragmas_are_applied_to_every_connection() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("p20-pragmas.db");
    let state = SqliteState::open(&path).await.expect("open sqlite");

    let mut first = state.pool().acquire().await.expect("first connection");
    let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
        .fetch_one(&mut *first)
        .await
        .expect("cache_size");
    let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(&mut *first)
        .await
        .expect("temp_store");
    let wal_autocheckpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
        .fetch_one(&mut *first)
        .await
        .expect("wal_autocheckpoint");
    assert_eq!(cache_size, -16_000, "negative cache_size is a KiB budget");
    assert_eq!(temp_store, 2, "MEMORY is SQLite temp_store value 2");
    assert_eq!(wal_autocheckpoint, 4_000);
    // The production pool intentionally remains max_connections(1) until
    // the contention suite is executed. Open a second independent pool to
    // prove the same per-connection pragmas are applied on every open path.
    let second_state = SqliteState::open_existing(&path).await.expect("second pool");
    let mut second = second_state.pool().acquire().await.expect("second connection");
    let cache_size_2: i64 = sqlx::query_scalar("PRAGMA cache_size")
        .fetch_one(&mut *second)
        .await
        .expect("cache_size second");
    let temp_store_2: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(&mut *second)
        .await
        .expect("temp_store second");
    let wal_autocheckpoint_2: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
        .fetch_one(&mut *second)
        .await
        .expect("wal_autocheckpoint second");
    assert_eq!(cache_size_2, -16_000);
    assert_eq!(temp_store_2, 2);
    assert_eq!(wal_autocheckpoint_2, 4_000);
}

#[tokio::test]
async fn audit_export_pages_are_complete_when_many_rows_share_a_timestamp() {
    let state = SqliteState::open_in_memory_named("p20-audit-page-test")
        .await
        .expect("open sqlite");
    let pool = state.pool();
    let mut tx = pool.begin().await.expect("begin seed");

    const ROWS: i64 = 2_053;
    for index in 0..ROWS {
        sqlx::query(
            "INSERT INTO audit_event (ts, actor, kind, target, payload, policy_decision) \
             VALUES (1730000000, 'system:test', 'system', 'test:same-second', ?, NULL)",
        )
        .bind(serde_json::json!({ "ordinal": index }).to_string())
        .execute(&mut *tx)
        .await
        .expect("seed audit row");
    }
    tx.commit().await.expect("commit seed");

    let query = AuditQuery {
        since: Some(Timestamp(1_730_000_000)),
        until: Some(Timestamp(1_730_000_001)),
        actor: None,
        kind: Some(AuditKind::System),
        target: Some("test:same-second".to_string()),
        limit: 1_000,
    };
    let upper = state.query_audit(query.clone()).await.expect("read upper bound");
    let through_id = upper.first().and_then(|event| event.id).expect("upper row id");
    let mut cursor = 0_i64;
    let mut ids = Vec::new();
    loop {
        let page = state
            .query_audit_page(query.clone(), cursor, through_id)
            .await
            .expect("read page");
        if page.is_empty() {
            break;
        }
        for event in page {
            let id = event.id.expect("persisted audit id");
            assert!(id > cursor, "IDs must be strictly ascending");
            cursor = id;
            ids.push(id);
        }
    }

    assert_eq!(ids.len(), ROWS as usize);
    assert_eq!(ids.first().copied(), Some(1));
    assert_eq!(ids.last().copied(), Some(ROWS));
    assert!(ids.windows(2).all(|pair| pair[1] == pair[0] + 1));
    let after = state.count_audit().await.expect("count audit");
    assert_eq!(after, ROWS, "export pagination must not mutate the audit ledger");
}

#[tokio::test]
async fn vacuum_into_compaction_returns_free_pages_and_preserves_every_table_count() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("p20-compact-source.db");
    let candidate_path = dir.path().join("p20-compact-candidate.db");
    let state = SqliteState::open(&path).await.expect("open source database");

    sqlx::query(
        "CREATE TABLE p20_compact_fixture (id INTEGER PRIMARY KEY, payload TEXT NOT NULL)",
    )
    .execute(state.pool())
    .await
    .expect("create compaction fixture table");
    let payload = "x".repeat(1_024);
    let mut tx = state.pool().begin().await.expect("begin fixture seed");
    for id in 0_i64..6_000 {
        sqlx::query("INSERT INTO p20_compact_fixture (id, payload) VALUES (?, ?)")
            .bind(id)
            .bind(&payload)
            .execute(&mut *tx)
            .await
            .expect("seed compaction fixture");
    }
    tx.commit().await.expect("commit fixture seed");
    sqlx::query("DELETE FROM p20_compact_fixture WHERE id >= 100")
        .execute(state.pool())
        .await
        .expect("delete fixture rows to create free pages");
    state.optimize_and_close().await;

    // Reopen after a truncate checkpoint so source and candidate sizes are
    // compared on disk, not against pages still resident in the WAL file.
    let source = SqliteState::open_existing(&path)
        .await
        .expect("reopen source database");
    let before_size = std::fs::metadata(&path).expect("source metadata").len();
    let before_counts = source.table_row_counts().await.expect("source table counts");
    let before_freelist: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(source.pool())
        .await
        .expect("source freelist count");
    assert!(before_freelist > 0, "delete should leave reusable pages before compaction");

    source
        .vacuum_into(&candidate_path)
        .await
        .expect("create compacted candidate");
    source.pool().close().await;

    let candidate = SqliteState::open_existing(&candidate_path)
        .await
        .expect("open compacted candidate");
    assert_eq!(candidate.integrity_check().await.expect("candidate integrity"), "ok");
    assert_eq!(candidate.foreign_key_violation_count().await.expect("candidate foreign keys"), 0);
    assert_eq!(candidate.table_row_counts().await.expect("candidate table counts"), before_counts);
    let after_size = std::fs::metadata(&candidate_path).expect("candidate metadata").len();
    assert!(after_size < before_size, "compacted database should return free pages to the filesystem");
    let after_freelist: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(candidate.pool())
        .await
        .expect("candidate freelist count");
    assert_eq!(after_freelist, 0, "VACUUM INTO candidate should have no free pages");
    candidate.pool().close().await;
}
