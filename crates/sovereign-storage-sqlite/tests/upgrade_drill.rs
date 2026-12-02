//! T4 — migration drill (W5).
//!
//! Populated databases at the 0014 / 0020 / head schema levels are
//! migrated forward by the real `sqlx::migrate!` runner, then checked
//! for data preservation and referential integrity. A database that
//! carries a migration the binary does not know (a downgrade) must be
//! refused loudly instead of being opened.
//!
//! Fixtures are built by replaying the checked-in migration SQL up to
//! the requested version and seeding one row per core table. They are
//! not checked-in `.db` blobs: a binary fixture goes stale silently,
//! while a replayed one is regenerated from the exact SQL the runner
//! will apply.

use std::path::PathBuf;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::Row;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

const FIXTURE_VERSIONS: &[i64] = &[14, 20, 27, 29, 60];

async fn open_plain(path: &std::path::Path, foreign_keys: bool) -> sqlx::SqlitePool {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(foreign_keys);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .expect("open fixture connection")
}

/// Build a database at `version`, seeded with one user, app,
/// deployment and audit event.
async fn build_fixture(version: i64) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(format!("drill-{version}.db"));
    let pool = open_plain(&path, false).await;

    let migrator = sqlx::migrate!("./migrations");
    for m in migrator.migrations.iter().filter(|m| m.version <= version) {
        sqlx::raw_sql(m.sql.as_ref())
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("replaying migration {} failed: {e}", m.version));
    }

    let user_id = uuid::Uuid::new_v4();
    let app_id = uuid::Uuid::new_v4();
    let deployment_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO user (id, email, role, created_at) VALUES (?, ?, 'owner', ?)")
        .bind(&user_id.as_bytes()[..])
        .bind("kept@example.com")
        .bind(1_700_000_000i64)
        .execute(&pool)
        .await
        .expect("seed user");
    sqlx::query(
        "INSERT INTO app (id, name, owner, env, config_yaml, status, created_at, updated_at, version) \
         VALUES (?, 'kept-app', ?, 'prod', 'name: kept-app', 'active', ?, ?, 1)",
    )
    .bind(&app_id.as_bytes()[..])
    .bind(format!("user:{user_id}"))
    .bind(1_700_000_000i64)
    .bind(1_700_000_000i64)
    .execute(&pool)
    .await
    .expect("seed app");
    sqlx::query(
        "INSERT INTO deployment \
         (id, app_id, image_ref, strategy, status, started_at, triggered_by) \
         VALUES (?, ?, 'registry.example/kept:1', 'recreate', 'healthy', ?, 'system')",
    )
    .bind(&deployment_id.as_bytes()[..])
    .bind(&app_id.as_bytes()[..])
    .bind(1_700_000_000i64)
    .execute(&pool)
    .await
    .expect("seed deployment");
    sqlx::query(
        "INSERT INTO audit_event (ts, actor, kind, target, payload) \
         VALUES (?, 'system', 'app.create', 'app:kept-app', '{}')",
    )
    .bind(1_700_000_000i64)
    .execute(&pool)
    .await
    .expect("seed audit");

    // Mark the replayed migrations as applied so the real runner
    // starts at `version` instead of re-creating existing tables.
    sqlx::raw_sql(
        r#"CREATE TABLE IF NOT EXISTS _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        );"#,
    )
    .execute(&pool)
    .await
    .expect("create _sqlx_migrations");
    for m in migrator.migrations.iter().filter(|m| m.version <= version) {
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) VALUES (?, ?, 1, ?, 0)",
        )
        .bind(m.version)
        .bind(m.description.as_ref())
        .bind(m.checksum.as_ref())
        .execute(&pool)
        .await
        .expect("seed _sqlx_migrations");
    }

    pool.close().await;
    (dir, path)
}

async fn assert_fk_integrity(path: &std::path::Path) {
    let pool = open_plain(path, true).await;
    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("foreign_key_check");
    assert!(
        violations.is_empty(),
        "migration left {} foreign-key violation(s) behind",
        violations.len()
    );
    let count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .expect("migration count")
        .get("n");
    let expected = sqlx::migrate!("./migrations").migrations.len() as i64;
    assert_eq!(count, expected, "every checked-in migration must be applied");
    pool.close().await;
}

#[tokio::test]
async fn populated_fixtures_migrate_forward_without_data_loss() {
    for version in FIXTURE_VERSIONS {
        let (_dir, path) = build_fixture(*version).await;

        let store = SqliteState::open(&path)
            .await
            .unwrap_or_else(|e| panic!("migrating a 00{version} fixture failed: {e}"));

        let schema = store.schema_version().await.expect("schema version");
        let head = sqlx::migrate!("./migrations")
            .migrations
            .iter()
            .map(|m| m.version)
            .max()
            .expect("at least one migration");
        assert_eq!(
            schema,
            Some(head),
            "fixture at {version} did not reach the head schema"
        );

        let apps = store.list_apps(None).await.expect("list apps");
        assert_eq!(apps.len(), 1, "fixture at {version}: app row lost");
        assert_eq!(apps[0].name, "kept-app");
        let deployments = store
            .list_deployments(apps[0].id, 10)
            .await
            .expect("list deployments");
        assert_eq!(
            deployments.len(),
            1,
            "fixture at {version}: deployment row lost"
        );
        let user = store
            .get_user_by_email("kept@example.com")
            .await
            .expect("get user");
        assert!(user.is_some(), "fixture at {version}: user row lost");
        assert_eq!(
            store.count_audit().await.expect("audit count"),
            1,
            "fixture at {version}: audit row lost"
        );

        drop(store);
        assert_fk_integrity(&path).await;
    }
}


#[tokio::test]
async fn pre_migrate_snapshot_is_taken_before_schema_upgrade() {
    let (_dir, path) = build_fixture(29).await;
    let prefix = format!("{}.pre-migrate-v29-", path.file_name().unwrap().to_string_lossy());
    let before = std::fs::read_dir(path.parent().unwrap()).unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .count();
    assert_eq!(before, 0, "fixture should have no snapshot before open");

    let store = SqliteState::open(&path).await.expect("migrate fixture with snapshot");
    assert_eq!(store.schema_version().await.unwrap(), Some(62));
    drop(store);

    let snapshots: Vec<PathBuf> = std::fs::read_dir(path.parent().unwrap()).unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| candidate.file_name().is_some_and(|name| {
            name.to_string_lossy().starts_with(&prefix) && name.to_string_lossy().ends_with(".db")
        }))
        .collect();
    assert_eq!(snapshots.len(), 1, "one verified snapshot should precede migration");

    let snapshot_pool = open_plain(&snapshots[0], true).await;
    let app: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE name='kept-app'")
        .fetch_one(&snapshot_pool).await.unwrap();
    let deployment: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deployment")
        .fetch_one(&snapshot_pool).await.unwrap();
    let user: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user WHERE email='kept@example.com'")
        .fetch_one(&snapshot_pool).await.unwrap();
    assert_eq!((app, deployment, user), (1, 1, 1));
    snapshot_pool.close().await;
}

#[tokio::test]
async fn reopening_the_head_schema_is_idempotent() {
    let (_dir, path) = build_fixture(27).await;
    for _ in 0..2 {
        let store = SqliteState::open(&path).await.expect("idempotent open");
        assert_eq!(
            store.list_apps(None).await.expect("list apps").len(),
            1,
            "re-open must not lose rows"
        );
    }
}

/// A binary rolled back to an older release must refuse a database
/// that a newer release has already migrated: forward-only means the
/// old binary cannot understand the newer schema, and silently
/// running on it would corrupt data (mission §12: binary rollback is
/// not schema rollback).
#[tokio::test]
async fn a_newer_schema_is_refused_by_an_older_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("future.db");
    {
        let _store = SqliteState::open(&path).await.expect("create head db");
    }
    {
        let pool = open_plain(&path, false).await;
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (9999, 'from a newer binary', 1, X'00', 0)",
        )
        .execute(&pool)
        .await
        .expect("seed unknown migration");
        pool.close().await;
    }

    let err = match SqliteState::open(&path).await {
        Ok(_) => panic!("an unknown applied migration must be refused"),
        Err(e) => e,
    };
    assert!(
        matches!(&err, sovereign_core::error::AppError::SchemaTooNew { found: 9999, supported: 61 }),
        "newer schema must be refused with the typed version error"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("9999"),
        "the refusal must name the unknown migration version, got: {msg}"
    );
}

/// The update path snapshots the database *before* swapping the
/// binary (W5): the new binary migrates at startup, so the snapshot
/// is the only artifact that can restore the pre-update schema.
#[tokio::test]
async fn apply_update_writes_a_pre_update_snapshot() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("sovereign.db");
    let store: Arc<dyn StoragePort> = Arc::new(SqliteState::open(&db).await.expect("store"));

    let current = dir.path().join("sovereign");
    tokio::fs::write(&current, b"OLD-BINARY").await.unwrap();
    let new = dir.path().join("sovereign-new");
    tokio::fs::write(&new, b"NEW-BINARY").await.unwrap();

    let backups = dir.path().join("backups");
    tokio::fs::create_dir(&backups).await.unwrap();

    sovereign_core::use_cases::update::apply_update(
        &new,
        &current,
        &backups,
        "9.9.9",
        "stable",
        "test",
        store.clone(),
    )
    .await
    .expect("apply update");

    assert_eq!(
        tokio::fs::read(&current).await.unwrap(),
        b"NEW-BINARY",
        "the binary swap must have happened"
    );
    let snapshots: Vec<PathBuf> = std::fs::read_dir(&backups)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("pre-update-") && n.ends_with(".db"))
        })
        .collect();
    assert_eq!(snapshots.len(), 1, "exactly one pre-update snapshot");

    let pool = open_plain(&snapshots[0], false).await;
    let tables: i64 = sqlx::query(
        "SELECT COUNT(*) AS n FROM sqlite_master WHERE type = 'table' AND name = 'app'",
    )
    .fetch_one(&pool)
    .await
    .unwrap()
    .get("n");
    assert_eq!(tables, 1, "the snapshot must be a usable database");
    pool.close().await;

    let record = store.last_update().await.expect("last update");
    assert_eq!(record.expect("recorded").to_version, "9.9.9");
}
