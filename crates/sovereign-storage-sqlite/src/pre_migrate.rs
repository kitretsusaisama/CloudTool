//! Verified SQLite snapshots taken before forward-only schema migrations.
//!
//! The snapshot sits beside the live database so a package upgrade has a
//! rollback artifact even when the operator did not use `update apply`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Pool, Row, Sqlite};

use sovereign_core::error::AppError;

/// Updated only with a migration and guarded by `migration_lint`.
pub(crate) const MIGRATION_HEAD: i64 = 62;
const SNAPSHOT_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

static SNAPSHOT_ENABLED: OnceLock<bool> = OnceLock::new();

fn snapshot_enabled() -> bool {
    *SNAPSHOT_ENABLED.get_or_init(|| {
        let disabled = std::env::var("SOVEREIGN_MIGRATE_SNAPSHOT")
            .map(|value| value.eq_ignore_ascii_case("off"))
            .unwrap_or(false);
        if disabled {
            tracing::warn!("pre-migration database snapshots disabled by SOVEREIGN_MIGRATE_SNAPSHOT=off");
        }
        !disabled
    })
}

/// Create and verify a pre-migration snapshot when the file is behind head.
/// Fresh, in-memory, and already-current databases are not copied.
pub(crate) async fn snapshot_if_needed(
    pool: &Pool<Sqlite>,
    db_path: &Path,
) -> Result<Option<PathBuf>, AppError> {
    snapshot_if_needed_with(pool, db_path, snapshot_enabled()).await
}

async fn snapshot_if_needed_with(
    pool: &Pool<Sqlite>,
    db_path: &Path,
    enabled: bool,
) -> Result<Option<PathBuf>, AppError> {
    if !db_path.is_file() {
        return Ok(None);
    }

    let table_exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| AppError::Storage(format!("inspect migration ledger: {error}")))?;
    let current: i64 = if table_exists == 0 {
        // A pre-ledger database can still contain operator data. Snapshot it
        // as schema version zero rather than assuming the absence of SQLx's
        // bookkeeping table means the file is fresh.
        let user_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_one(pool)
        .await
        .map_err(|error| AppError::Storage(format!("inspect pre-ledger tables: {error}")))?;
        if user_tables == 0 {
            return Ok(None);
        }
        0
    } else {
        sqlx::query_scalar(
            "SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations",
        )
        .fetch_one(pool)
        .await
        .map_err(|error| AppError::Storage(format!("read migration version: {error}")))?
    };

    // The opt-out disables only the disk snapshot. It must never disable
    // the forward-compatibility guard: an older binary must refuse a newer
    // database even when an operator explicitly opts out of snapshots.
    if current > MIGRATION_HEAD {
        return Err(AppError::SchemaTooNew {
            found: current,
            supported: MIGRATION_HEAD,
        });
    }
    if !enabled || current >= MIGRATION_HEAD {
        return Ok(None);
    }

    let absolute_db_path = db_path.canonicalize().map_err(|error| {
        AppError::Storage(format!("resolve database path {}: {error}", db_path.display()))
    })?;
    let db_bytes = std::fs::metadata(&absolute_db_path)
        .map_err(|error| AppError::Storage(format!("stat database {}: {error}", absolute_db_path.display())))?
        .len();
    let required = db_bytes
        .checked_mul(2)
        .and_then(|value| value.checked_add(SNAPSHOT_RESERVE_BYTES))
        .ok_or_else(|| AppError::Storage("pre-migration snapshot space requirement overflow".into()))?;
    let parent = absolute_db_path.parent().filter(|value| !value.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let available = free_bytes(parent).map_err(|error| {
        AppError::Storage(format!(
            "cannot verify free space for pre-migration snapshot in {}: {error}; free disk space or set SOVEREIGN_MIGRATE_SNAPSHOT=off for a diskless host",
            parent.display()
        ))
    })?;
    if available < required {
        return Err(AppError::Storage(format!(
            "pre-migration snapshot requires {required} free bytes but only {available} are available in {}; free disk space or set SOVEREIGN_MIGRATE_SNAPSHOT=off",
            parent.display()
        )));
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let filename = absolute_db_path.file_name().unwrap_or_default().to_string_lossy();
    let snapshot = absolute_db_path.with_file_name(format!(
        "{filename}.pre-migrate-v{current}-{timestamp}.db"
    ));

    vacuum_into_pool(pool, &snapshot).await.map_err(|error| {
        AppError::Storage(format!(
            "pre-migration snapshot {} failed; database was not migrated: {error}",
            snapshot.display()
        ))
    })?;

    if let Err(error) = harden_and_sync_snapshot(&snapshot) {
        let _ = std::fs::remove_file(&snapshot);
        return Err(AppError::Storage(format!(
            "pre-migration snapshot {} could not be made durable and private; migration refused: {error}",
            snapshot.display()
        )));
    }
    if let Err(error) = verify_snapshot(&snapshot).await {
        let _ = std::fs::remove_file(&snapshot);
        return Err(AppError::Storage(format!(
            "pre-migration snapshot {} failed integrity verification; migration refused: {error}",
            snapshot.display()
        )));
    }

    tracing::info!(
        version = current,
        snapshot = %snapshot.display(),
        "verified pre-migration database snapshot"
    );
    Ok(Some(snapshot))
}

/// Shared VACUUM INTO primitive. The destination must be absolute, must not
/// traverse parents, and must not overwrite an existing file.
pub(crate) async fn vacuum_into_pool(
    pool: &Pool<Sqlite>,
    target_path: &Path,
) -> Result<u64, AppError> {
    if !target_path.is_absolute()
        || target_path.components().any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(AppError::Validation(format!(
            "VACUUM INTO target must be absolute and traversal-free: {}",
            target_path.display()
        )));
    }
    let raw = target_path.to_string_lossy();
    if raw.chars().any(|value| value.is_control()) {
        return Err(AppError::Validation("VACUUM INTO target contains control characters".into()));
    }
    if target_path.exists() {
        return Err(AppError::ConflictMessage {
            resource: "snapshot",
            reason: format!("target already exists: {}", target_path.display()),
        });
    }
    sqlx::query(&format!("VACUUM INTO '{}'", raw.replace('\'', "''")))
        .execute(pool)
        .await
        .map_err(|error| AppError::Storage(format!("VACUUM INTO {}: {error}", target_path.display())))?;
    let metadata = std::fs::metadata(target_path).map_err(|error| {
        AppError::Storage(format!("stat VACUUM INTO output {}: {error}", target_path.display()))
    })?;
    Ok(metadata.len())
}


/// Snapshots contain the live database, including token hashes and encrypted
/// secrets. Enforce owner-only access and fsync both file content and its
/// directory entry before migration is permitted to proceed.
fn harden_and_sync_snapshot(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

async fn verify_snapshot(path: &Path) -> Result<(), AppError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| AppError::Storage(format!("open snapshot read-only: {error}")))?;
    let row = sqlx::query("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .map_err(|error| AppError::Storage(format!("snapshot integrity_check: {error}")))?;
    let result: String = row.try_get(0).map_err(AppError::from)?;
    pool.close().await;
    if result != "ok" {
        return Err(AppError::Storage(format!("SQLite integrity_check returned {result}")));
    }
    Ok(())
}

/// Remove only snapshots created by this module, retaining the newest `keep`.
pub(crate) fn prune_snapshots(db_path: &Path, keep: usize) -> Result<usize, std::io::Error> {
    let parent = db_path.parent().filter(|value| !value.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let filename = db_path.file_name().unwrap_or_default().to_string_lossy();
    let prefix = format!("{filename}.pre-migrate-v");
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let metadata = entry.file_type()?;
        if !metadata.is_file() || !name.starts_with(&prefix) || !name.ends_with(".db") {
            continue;
        }
        // The version and timestamp are numeric; reject anything outside the
        // exact name grammar so pruning can never delete an operator backup.
        let middle = &name[prefix.len()..name.len() - 3];
        let valid = middle.split_once('-').is_some_and(|(version, stamp)| {
            !version.is_empty() && !stamp.is_empty()
                && version.bytes().all(|byte| byte.is_ascii_digit())
                && stamp.bytes().all(|byte| byte.is_ascii_digit())
        });
        if valid {
            let modified = entry.metadata()?.modified().unwrap_or(UNIX_EPOCH);
            candidates.push((modified, entry.path()));
        }
    }
    candidates.sort_by(|left, right| right.0.cmp(&left.0));
    let mut removed = 0;
    for (_, path) in candidates.into_iter().skip(keep) {
        std::fs::remove_file(path)?;
        removed += 1;
    }
    Ok(removed)
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> Result<u64, std::io::Error> {
    let stat = nix::sys::statvfs::statvfs(path)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let bytes = (stat.blocks_available() as u128) * (stat.block_size() as u128);
    Ok(bytes.min(u64::MAX as u128) as u64)
}

#[cfg(not(unix))]
fn free_bytes(_path: &Path) -> Result<u64, std::io::Error> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "free-space preflight is not implemented on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;


    #[tokio::test]
    async fn snapshot_opt_out_does_not_bypass_newer_schema_refusal() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("newer.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        sqlx::query(
            r#"CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY NOT NULL,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum BLOB NOT NULL,
                execution_time BIGINT NOT NULL
            )"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (9999, 'future migration', 1, X'00', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let error = snapshot_if_needed_with(&pool, &db_path, false).await.unwrap_err();
        assert!(matches!(error, AppError::SchemaTooNew { found: 9999, supported: MIGRATION_HEAD }));
        pool.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn populated_database_without_sqlx_ledger_is_snapshotted_as_version_zero() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("legacy.db");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        sqlx::query("CREATE TABLE legacy_payload (id INTEGER PRIMARY KEY, value TEXT NOT NULL)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO legacy_payload (value) VALUES ('preserve-me')")
            .execute(&pool).await.unwrap();

        let snapshot = snapshot_if_needed_with(&pool, &db_path, true).await.unwrap().unwrap();
        assert!(snapshot.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777, 0o600);
        }
        verify_snapshot(&snapshot).await.unwrap();
        let restored = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&snapshot).read_only(true).create_if_missing(false))
            .await.unwrap();
        let value: String = sqlx::query_scalar("SELECT value FROM legacy_payload WHERE id = 1")
            .fetch_one(&restored).await.unwrap();
        assert_eq!(value, "preserve-me");
        restored.close().await;
        pool.close().await;
    }

    #[test]
    fn prune_ignores_unrelated_and_malformed_files() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("sovereign.db");
        for name in [
            "sovereign.db.pre-migrate-v29-100.db",
            "sovereign.db.pre-migrate-v30-200.db",
            "sovereign.db.pre-migrate-v31-300.db",
            "sovereign.db.pre-migrate-v-not-a-snapshot.db",
            "sovereign.db.bak",
        ] {
            std::fs::write(directory.path().join(name), b"test").unwrap();
        }
        assert_eq!(prune_snapshots(&db, 2).unwrap(), 1);
        assert!(!directory.path().join("sovereign.db.pre-migrate-v29-100.db").exists());
        assert!(directory.path().join("sovereign.db.pre-migrate-v-not-a-snapshot.db").exists());
        assert!(directory.path().join("sovereign.db.bak").exists());
    }
}
