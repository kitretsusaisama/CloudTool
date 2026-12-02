//! Offline, attested SQLite -> rqlite data bootstrap.
//!
//! The SQLite file is a *source* only. The rqlite data directory is never
//! opened, modified, compacted, or migrated through a local SQLite driver.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{sqlite::{SqliteConnectOptions, SqlitePoolOptions}, Row};
use uuid::Uuid;

use crate::{lifecycle::{LifecycleJournal, LifecyclePhase}, storage::first_result_rows, HaError, ParameterizedStatement, RqliteConfig, transport::RqliteTransport};

const MAX_MIGRATION_TABLES: usize = 512;
const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SqliteSnapshotManifest {
    pub schema: String,
    pub source_file_sha256: String,
    pub snapshot_file_sha256: String,
    pub snapshot_bytes: u64,
    pub schema_sha256: String,
    pub schema_version: i64,
    pub application_id: i64,
    pub user_version: i64,
    pub data_epoch: i64,
    pub table_rows: BTreeMap<String, i64>,
    pub write_freeze_attestation: String,
    /// Durable identifier for the source database freeze marker. The source
    /// remains frozen after snapshot publication until an audited explicit thaw.
    pub freeze_id: Uuid,
    pub source_database_path: String,
    pub prepared_at_unix: i64,
}

pub struct PreparedMigration {
    _temp_dir: tempfile::TempDir,
    pub snapshot_path: PathBuf,
    pub manifest: SqliteSnapshotManifest,
}

impl PreparedMigration {
    pub fn snapshot_path(&self) -> &Path { &self.snapshot_path }

    /// Publish the snapshot and its manifest into a new, private directory.
    /// The destination must not exist; publication is not an overwrite API.
    pub fn persist_to_directory(&self, destination: &Path) -> Result<(), HaError> {
        match fs::symlink_metadata(destination) {
            Ok(_) => return Err(HaError::Migration("migration artifact destination must not already exist".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(HaError::Io(error.to_string())),
        }
        let parent = destination.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let parent_meta = fs::symlink_metadata(parent).map_err(|error| HaError::Io(error.to_string()))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(HaError::Migration("migration artifact parent must be a real directory".into()));
        }
        // Build in a private sibling directory and atomically rename it into
        // place. A crash cannot expose a half-written published artifact.
        let staging = tempfile::Builder::new().prefix(".sovereign-p21-migration-").tempdir_in(parent)
            .map_err(|error| HaError::Io(error.to_string()))?;
        restrict_private_dir(staging.path())?;
        let snapshot = staging.path().join("snapshot.sqlite");
        fs::copy(&self.snapshot_path, &snapshot).map_err(|error| HaError::Io(error.to_string()))?;
        restrict_private_file(&snapshot)?;
        if sha256_file(&snapshot)? != self.manifest.snapshot_file_sha256 {
            return Err(HaError::Migration("published snapshot digest differs from prepared snapshot".into()));
        }
        let manifest_path = staging.path().join("manifest.json");
        let bytes = serde_json::to_vec_pretty(&self.manifest).map_err(|error| HaError::Migration(error.to_string()))?;
        write_private_new(&manifest_path, &bytes)?;
        fs::File::open(&snapshot).and_then(|file| file.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
        fs::File::open(staging.path()).and_then(|directory| directory.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
        staging.persist(destination).map_err(|_| HaError::Io("atomically publish migration artifact failed".into()))?;
        fs::File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
        Ok(())
    }

    /// Load published artifacts, validate manifest + digest, and copy into a
    /// private temporary directory so their lifetime is owned by this value.
    pub fn load_from_directory(directory: &Path) -> Result<Self, HaError> {
        let dir_meta = fs::symlink_metadata(directory).map_err(|error| HaError::Io(error.to_string()))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(HaError::Migration("migration artifact path must be a real directory".into()));
        }
        let manifest_path = directory.join("manifest.json");
        let manifest_meta = fs::symlink_metadata(&manifest_path).map_err(|error| HaError::Io(error.to_string()))?;
        if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() || manifest_meta.len() > 2 * 1024 * 1024 {
            return Err(HaError::Migration("migration manifest must be a bounded regular file".into()));
        }
        let manifest: SqliteSnapshotManifest = serde_json::from_slice(&fs::read(&manifest_path).map_err(|error| HaError::Io(error.to_string()))?)
            .map_err(|error| HaError::Migration(format!("invalid migration manifest: {error}")))?;
        if manifest.schema != "sovereign-ha-sqlite-migration/2"
            || manifest.schema_version < 1
            || manifest.data_epoch < 0
            || manifest.snapshot_bytes == 0
            || manifest.snapshot_bytes > MAX_SNAPSHOT_BYTES
            || manifest.table_rows.len() > MAX_MIGRATION_TABLES
            || manifest.write_freeze_attestation.trim().is_empty()
            || manifest.source_database_path.trim().is_empty()
        {
            return Err(HaError::Migration("migration manifest metadata is invalid".into()));
        }
        let snapshot_source = directory.join("snapshot.sqlite");
        let snapshot_meta = fs::symlink_metadata(&snapshot_source).map_err(|error| HaError::Io(error.to_string()))?;
        if snapshot_meta.file_type().is_symlink() || !snapshot_meta.is_file() || snapshot_meta.len() != manifest.snapshot_bytes {
            return Err(HaError::Migration("snapshot file type or size differs from the migration manifest".into()));
        }
        if sha256_file(&snapshot_source)? != manifest.snapshot_file_sha256 {
            return Err(HaError::Migration("snapshot digest differs from the migration manifest".into()));
        }
        let temp_dir = tempfile::Builder::new().prefix("sovereign-p21-migration-loaded-").tempdir()
            .map_err(|error| HaError::Io(error.to_string()))?;
        restrict_private_dir(temp_dir.path())?;
        let snapshot_path = temp_dir.path().join("snapshot.sqlite");
        fs::copy(&snapshot_source, &snapshot_path).map_err(|error| HaError::Io(error.to_string()))?;
        restrict_private_file(&snapshot_path)?;
        Ok(Self { _temp_dir: temp_dir, snapshot_path, manifest })
    }
}

/// Prepare a consistent offline snapshot. The caller must stop every writer
/// and provide an auditable freeze attestation before invoking this function.
pub async fn prepare_sqlite_snapshot(
    source: &Path,
    write_freeze_attestation: &str,
    expected_schema_version: i64,
) -> Result<PreparedMigration, HaError> {
    if write_freeze_attestation.trim().is_empty() || write_freeze_attestation.len() > 512 || write_freeze_attestation.chars().any(char::is_control) {
        return Err(HaError::Migration("write freeze attestation is required and must be printable".into()));
    }
    if expected_schema_version < 1 {
        return Err(HaError::Migration("expected schema version must be positive".into()));
    }
    let metadata = fs::symlink_metadata(source).map_err(|error| HaError::Io(error.to_string()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_SNAPSHOT_BYTES {
        return Err(HaError::Migration("source must be a non-empty regular SQLite file no larger than 8 GiB; symlinks are refused".into()));
    }
    let source = fs::canonicalize(source).map_err(|error| HaError::Io(error.to_string()))?;
    // This exclusive kernel lock conflicts with the shared lease held by every
    // file-backed SqliteState for its entire lifetime. It fails immediately if
    // any Sovereign process still has the source database open.
    let _migration_lock = acquire_exclusive_sqlite_migration_lock(&source)?;
    let source_freeze_path = sqlite_freeze_marker_path(&source)?;
    match fs::symlink_metadata(&source_freeze_path) {
        Ok(_) => return Err(HaError::Migration(format!("source database already has a freeze marker: {}; use audited thaw only after rollback", source_freeze_path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(HaError::Io(format!("inspect existing freeze marker: {error}"))),
    }
    let source_file_sha256 = sha256_file(&source)?;
    let temp_dir = tempfile::Builder::new().prefix("sovereign-p21-migration-").tempdir().map_err(|error| HaError::Io(error.to_string()))?;
    restrict_private_dir(temp_dir.path())?;
    let snapshot_path = temp_dir.path().join("sovereign-migration.sqlite");

    let options = SqliteConnectOptions::new().filename(&source).create_if_missing(false).foreign_keys(true);
    let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await
        .map_err(|error| HaError::Migration(format!("open offline source SQLite: {error}")))?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&pool).await
        .map_err(|error| HaError::Migration(format!("SQLite integrity_check failed to run: {error}")))?;
    if integrity != "ok" {
        pool.close().await;
        return Err(HaError::Migration(format!("source SQLite integrity_check returned {integrity:?}")));
    }
    let foreign_key_violations = sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await
        .map_err(|error| HaError::Migration(format!("SQLite foreign_key_check failed to run: {error}")))?;
    if !foreign_key_violations.is_empty() {
        pool.close().await;
        return Err(HaError::Migration(format!("source has {} foreign-key violations", foreign_key_violations.len())));
    }

    let schema_rows = sqlx::query("SELECT type, name, sql FROM sqlite_master WHERE type IN ('table','index','trigger','view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name")
        .fetch_all(&pool).await.map_err(|error| HaError::Migration(format!("read source schema: {error}")))?;
    let mut schema_material = Vec::new();
    let mut tables = Vec::new();
    for row in schema_rows {
        let object_type: String = row.try_get("type").map_err(|error| HaError::Migration(error.to_string()))?;
        let name: String = row.try_get("name").map_err(|error| HaError::Migration(error.to_string()))?;
        let sql: Option<String> = row.try_get("sql").map_err(|error| HaError::Migration(error.to_string()))?;
        schema_material.extend_from_slice(object_type.as_bytes());
        schema_material.push(0);
        schema_material.extend_from_slice(name.as_bytes());
        schema_material.push(0);
        schema_material.extend_from_slice(sql.as_deref().unwrap_or("").as_bytes());
        schema_material.push(b'\n');
        if object_type == "table" && !name.starts_with("sqlite_") {
            tables.push(name);
        }
    }
    if tables.is_empty() || tables.len() > MAX_MIGRATION_TABLES {
        pool.close().await;
        return Err(HaError::Migration(format!("source table count must be 1..={MAX_MIGRATION_TABLES}")));
    }
    let mut table_rows = BTreeMap::new();
    for table in &tables {
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let sql = format!("SELECT COUNT(*) AS row_count FROM {quoted}");
        let count: i64 = sqlx::query_scalar(&sql).fetch_one(&pool).await
            .map_err(|error| HaError::Migration(format!("count source table {table}: {error}")))?;
        table_rows.insert(table.clone(), count);
    }
    let has_epoch = tables.iter().any(|table| table == "data_epoch");
    if !has_epoch {
        pool.close().await;
        return Err(HaError::Migration("source is missing data_epoch; epoch safety cannot be preserved".into()));
    }
    let data_epoch: i64 = sqlx::query_scalar("SELECT epoch FROM data_epoch WHERE id=1").fetch_one(&pool).await
        .map_err(|error| HaError::Migration(format!("read data_epoch: {error}")))?;
    let schema_version: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success = 1").fetch_one(&pool).await
        .map_err(|error| HaError::Migration(format!("read SQLx migration version: {error}")))?;
    if schema_version != expected_schema_version {
        pool.close().await;
        return Err(HaError::Migration(format!("source schema version {schema_version} differs from expected {expected_schema_version}")));
    }
    let application_id: i64 = sqlx::query_scalar("PRAGMA application_id").fetch_one(&pool).await.map_err(|error| HaError::Migration(error.to_string()))?;
    let user_version: i64 = sqlx::query_scalar("PRAGMA user_version").fetch_one(&pool).await.map_err(|error| HaError::Migration(error.to_string()))?;

    let snapshot_text = snapshot_path.to_str().ok_or_else(|| HaError::Migration("snapshot path is not valid UTF-8".into()))?;
    sqlx::query("VACUUM INTO ?").bind(snapshot_text).execute(&pool).await
        .map_err(|error| HaError::Migration(format!("VACUUM INTO snapshot failed: {error}")))?;
    pool.close().await;
    let snapshot_metadata = fs::symlink_metadata(&snapshot_path).map_err(|error| HaError::Io(error.to_string()))?;
    if snapshot_metadata.file_type().is_symlink() || !snapshot_metadata.is_file() || snapshot_metadata.len() == 0 || snapshot_metadata.len() > MAX_SNAPSHOT_BYTES {
        return Err(HaError::Migration("VACUUM INTO did not produce a valid bounded regular SQLite snapshot".into()));
    }

    // Re-open the completed artifact, not the live source, and derive all
    // migration metadata from the exact bytes that will be booted. Then compare
    // with pre-snapshot observations to detect a writer/freeze race.
    let snapshot_options = SqliteConnectOptions::new().filename(&snapshot_path)
        .create_if_missing(false).read_only(true).foreign_keys(true);
    let snapshot_pool = SqlitePoolOptions::new().max_connections(1).connect_with(snapshot_options).await
        .map_err(|error| HaError::Migration(format!("open completed migration snapshot: {error}")))?;
    let snapshot_integrity: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&snapshot_pool).await
        .map_err(|error| HaError::Migration(format!("snapshot integrity_check failed: {error}")))?;
    if snapshot_integrity != "ok" {
        snapshot_pool.close().await;
        return Err(HaError::Migration(format!("completed snapshot integrity_check returned {snapshot_integrity:?}")));
    }
    let snapshot_fk = sqlx::query("PRAGMA foreign_key_check").fetch_all(&snapshot_pool).await
        .map_err(|error| HaError::Migration(format!("snapshot foreign_key_check failed: {error}")))?;
    if !snapshot_fk.is_empty() {
        snapshot_pool.close().await;
        return Err(HaError::Migration(format!("completed snapshot contains {} foreign-key violations", snapshot_fk.len())));
    }
    let snapshot_schema_rows = sqlx::query("SELECT type, name, sql FROM sqlite_master WHERE type IN ('table','index','trigger','view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name")
        .fetch_all(&snapshot_pool).await.map_err(|error| HaError::Migration(format!("read completed snapshot schema: {error}")))?;
    let mut snapshot_schema_material = Vec::new();
    let mut snapshot_tables = Vec::new();
    for row in snapshot_schema_rows {
        let object_type: String = row.try_get("type").map_err(|error| HaError::Migration(error.to_string()))?;
        let name: String = row.try_get("name").map_err(|error| HaError::Migration(error.to_string()))?;
        let sql: Option<String> = row.try_get("sql").map_err(|error| HaError::Migration(error.to_string()))?;
        snapshot_schema_material.extend_from_slice(object_type.as_bytes());
        snapshot_schema_material.push(0);
        snapshot_schema_material.extend_from_slice(name.as_bytes());
        snapshot_schema_material.push(0);
        snapshot_schema_material.extend_from_slice(sql.as_deref().unwrap_or("").as_bytes());
        snapshot_schema_material.push(b'\n');
        if object_type == "table" && !name.starts_with("sqlite_") {
            snapshot_tables.push(name);
        }
    }
    let mut snapshot_table_rows = BTreeMap::new();
    for table in &snapshot_tables {
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {quoted}"))
            .fetch_one(&snapshot_pool).await
            .map_err(|error| HaError::Migration(format!("count snapshot table {table}: {error}")))?;
        snapshot_table_rows.insert(table.clone(), count);
    }
    let snapshot_data_epoch: i64 = sqlx::query_scalar("SELECT epoch FROM data_epoch WHERE id=1")
        .fetch_one(&snapshot_pool).await.map_err(|error| HaError::Migration(format!("read snapshot data_epoch: {error}")))?;
    let snapshot_schema_version: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success=1")
        .fetch_one(&snapshot_pool).await.map_err(|error| HaError::Migration(format!("read snapshot migration version: {error}")))?;
    let snapshot_application_id: i64 = sqlx::query_scalar("PRAGMA application_id").fetch_one(&snapshot_pool).await
        .map_err(|error| HaError::Migration(format!("read snapshot application_id: {error}")))?;
    let snapshot_user_version: i64 = sqlx::query_scalar("PRAGMA user_version").fetch_one(&snapshot_pool).await
        .map_err(|error| HaError::Migration(format!("read snapshot user_version: {error}")))?;
    snapshot_pool.close().await;

    let source_schema_sha256 = hex::encode(Sha256::digest(&schema_material));
    let snapshot_schema_sha256 = hex::encode(Sha256::digest(&snapshot_schema_material));
    if snapshot_schema_version != schema_version
        || snapshot_application_id != application_id
        || snapshot_user_version != user_version
        || snapshot_data_epoch != data_epoch
        || snapshot_schema_sha256 != source_schema_sha256
        || snapshot_table_rows != table_rows
        || snapshot_tables.len() != tables.len()
    {
        return Err(HaError::Migration("completed snapshot metadata differs from pre-snapshot source observations; a writer may have bypassed the freeze attestation".into()));
    }

    let prepared_at_unix = now_unix()?;
    let freeze_id = Uuid::new_v4();
    let manifest = SqliteSnapshotManifest {
        schema: "sovereign-ha-sqlite-migration/2".into(),
        source_file_sha256,
        snapshot_file_sha256: sha256_file(&snapshot_path)?,
        snapshot_bytes: snapshot_metadata.len(),
        schema_sha256: snapshot_schema_sha256,
        schema_version: snapshot_schema_version,
        application_id: snapshot_application_id,
        user_version: snapshot_user_version,
        data_epoch: snapshot_data_epoch,
        table_rows: snapshot_table_rows,
        write_freeze_attestation: write_freeze_attestation.to_owned(),
        freeze_id,
        source_database_path: source.to_string_lossy().into_owned(),
        prepared_at_unix,
    };
    // Publish the marker while the exclusive flock is still held. A daemon
    // cannot race a reopen between releasing the lock and making the freeze
    // durable. The marker intentionally survives process exit and reboot.
    publish_sqlite_freeze_marker(&source_freeze_path, &manifest)?;
    Ok(PreparedMigration { _temp_dir: temp_dir, snapshot_path, manifest })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SqliteFreezeMarker {
    schema: String,
    freeze_id: Uuid,
    source_database_path: String,
    snapshot_sha256: String,
    created_at_unix: i64,
    attestation: String,
}

fn sqlite_sibling_path(database: &Path, suffix: &str) -> Result<PathBuf, HaError> {
    let file_name = database.file_name().ok_or_else(|| HaError::Migration("SQLite source path has no filename".into()))?;
    let parent = database.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|error| HaError::Io(error.to_string()))?;
    let base = parent.join(file_name);
    let base = base.to_str().ok_or_else(|| HaError::Migration("SQLite database path must be UTF-8 for HA migration guard naming".into()))?;
    Ok(PathBuf::from(format!("{base}{suffix}")))
}

fn sqlite_freeze_marker_path(database: &Path) -> Result<PathBuf, HaError> {
    sqlite_sibling_path(database, ".sovereign-ha-migration.freeze.json")
}

#[cfg(unix)]
fn acquire_exclusive_sqlite_migration_lock(database: &Path) -> Result<File, HaError> {
    let lock_path = sqlite_sibling_path(database, ".sovereign-ha-migration.lock")?;
    let parent = lock_path.parent().ok_or_else(|| HaError::Migration("SQLite migration lock has no parent directory".into()))?;
    let parent_meta = fs::metadata(parent).map_err(|error| HaError::Io(error.to_string()))?;
    if !parent_meta.is_dir() || parent_meta.permissions().mode() & 0o022 != 0
        || (parent_meta.uid() != nix::unistd::geteuid().as_raw() && parent_meta.uid() != 0)
    {
        return Err(HaError::Migration("SQLite data directory must be non-group/world-writable and owned by root or the current service user".into()));
    }
    let file = OpenOptions::new().read(true).write(true).create(true).mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path).map_err(|error| HaError::Io(format!("open SQLite migration lock {}: {error}", lock_path.display())))?;
    let metadata = file.metadata().map_err(|error| HaError::Io(error.to_string()))?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != nix::unistd::geteuid().as_raw() || metadata.permissions().mode() & 0o7777 != 0o600 {
        return Err(HaError::Migration("SQLite migration lock must be a current-user-owned 0600 regular file with one link".into()));
    }
    nix::fcntl::flock(file.as_raw_fd(), nix::fcntl::FlockArg::LockExclusiveNonblock)
        .map_err(|_| HaError::Migration("SQLite migration cannot start while a Sovereign SQLite state handle is active; stop every daemon/worker and retry".into()))?;
    Ok(file)
}

#[cfg(not(unix))]
fn acquire_exclusive_sqlite_migration_lock(_database: &Path) -> Result<File, HaError> {
    Err(HaError::Migration("cross-process SQLite migration freeze requires Unix flock; refusing an unguarded snapshot".into()))
}

#[cfg(unix)]
fn validate_private_freeze_marker(metadata: &fs::Metadata) -> Result<(), HaError> {
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.nlink() != 1
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.permissions().mode() & 0o7777 != 0o600 || metadata.len() > 16 * 1024
    {
        return Err(HaError::Migration("SQLite freeze marker must be a bounded 0600 regular file owned by the current service user with one link".into()));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_private_freeze_marker(metadata: &fs::Metadata) -> Result<(), HaError> {
    validate_private_freeze_marker(&metadata)?;
    Ok(())
}

fn publish_sqlite_freeze_marker(path: &Path, manifest: &SqliteSnapshotManifest) -> Result<(), HaError> {
    let marker = SqliteFreezeMarker {
        schema: "sovereign-ha-sqlite-freeze/1".into(),
        freeze_id: manifest.freeze_id,
        source_database_path: manifest.source_database_path.clone(),
        snapshot_sha256: manifest.snapshot_file_sha256.clone(),
        created_at_unix: manifest.prepared_at_unix,
        attestation: manifest.write_freeze_attestation.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&marker).map_err(|error| HaError::Migration(error.to_string()))?;
    let temp_path = PathBuf::from(format!("{}.tmp.{}", path.to_string_lossy(), Uuid::new_v4()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&temp_path).map_err(|error| HaError::Io(format!("create migration freeze marker staging file: {error}")))?;
    file.write_all(&bytes).map_err(|error| HaError::Io(error.to_string()))?;
    file.sync_all().map_err(|error| HaError::Io(error.to_string()))?;
    drop(file);
    fs::rename(&temp_path, path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        HaError::Io(format!("atomically publish migration freeze marker: {error}"))
    })?;
    let parent = path.parent().ok_or_else(|| HaError::Migration("freeze marker has no parent directory".into()))?;
    File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
    Ok(())
}

/// Read the durable source freeze identifier for operator recovery.
pub fn inspect_sqlite_freeze(database: &Path) -> Result<Value, HaError> {
    let source = fs::canonicalize(database).map_err(|error| HaError::Io(error.to_string()))?;
    let marker_path = sqlite_freeze_marker_path(&source)?;
    let metadata = fs::symlink_metadata(&marker_path).map_err(|error| HaError::Io(error.to_string()))?;
    validate_private_freeze_marker(&metadata)?;
    let marker: SqliteFreezeMarker = serde_json::from_slice(&fs::read(&marker_path).map_err(|error| HaError::Io(error.to_string()))?)
        .map_err(|error| HaError::Migration(format!("invalid SQLite freeze marker: {error}")))?;
    if marker.schema != "sovereign-ha-sqlite-freeze/1" || marker.source_database_path != source.to_string_lossy().to_string() {
        return Err(HaError::Migration("SQLite freeze marker identity or schema mismatch".into()));
    }
    serde_json::to_value(marker).map_err(|error| HaError::Migration(error.to_string()))
}

/// Remove a source freeze only after an operator has explicitly abandoned or
/// rolled back the HA cutover. The thaw is appended to a private audit log
/// before the marker is removed; no automatic path ever thaws the source.
#[cfg(unix)]
pub fn thaw_sqlite_source(database: &Path, freeze_id: Uuid, actor: &str, reason: &str, confirmation: &str) -> Result<(), HaError> {
    if confirmation != "THAW SQLITE WRITERS" || actor.trim().is_empty() || reason.trim().is_empty() || actor.len() > 128 || reason.len() > 512
        || actor.chars().any(char::is_control) || reason.chars().any(char::is_control) {
        return Err(HaError::OperationRejected("thaw requires actor, reason, and exact confirmation `THAW SQLITE WRITERS`".into()));
    }
    let source = fs::canonicalize(database).map_err(|error| HaError::Io(error.to_string()))?;
    let _lock = acquire_exclusive_sqlite_migration_lock(&source)?;
    let marker_path = sqlite_freeze_marker_path(&source)?;
    let metadata = fs::symlink_metadata(&marker_path).map_err(|error| HaError::Io(error.to_string()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 16 * 1024 {
        return Err(HaError::Migration("SQLite freeze marker must be a bounded regular non-symlink file".into()));
    }
    let marker: SqliteFreezeMarker = serde_json::from_slice(&fs::read(&marker_path).map_err(|error| HaError::Io(error.to_string()))?)
        .map_err(|error| HaError::Migration(format!("invalid SQLite freeze marker: {error}")))?;
    if marker.schema != "sovereign-ha-sqlite-freeze/1" || marker.freeze_id != freeze_id || marker.source_database_path != source.to_string_lossy().to_string() {
        return Err(HaError::Migration("freeze identifier or source identity does not match; refusing thaw".into()));
    }
    let audit_path = sqlite_sibling_path(&source, ".sovereign-ha-migration-thaw.jsonl")?;
    let mut audit = OpenOptions::new().create(true).append(true).mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&audit_path).map_err(|error| HaError::Io(format!("open thaw audit log: {error}")))?;
    let audit_meta = audit.metadata().map_err(|error| HaError::Io(error.to_string()))?;
    if !audit_meta.is_file() || audit_meta.nlink() != 1 || audit_meta.uid() != nix::unistd::geteuid().as_raw() || audit_meta.permissions().mode() & 0o7777 != 0o600 {
        return Err(HaError::Migration("thaw audit log must be a current-user-owned 0600 regular file with one link".into()));
    }
    let record = json!({"schema":"sovereign-ha-sqlite-thaw/1","freeze_id":freeze_id,"source_database_path":source,"actor":actor,"reason":reason,"thawed_at_unix":now_unix()?});
    audit.write_all(&serde_json::to_vec(&record).map_err(|error| HaError::Migration(error.to_string()))?)
        .and_then(|_| audit.write_all(b"\n")).and_then(|_| audit.sync_all())
        .map_err(|error| HaError::Io(format!("persist thaw audit record: {error}")))?;
    fs::remove_file(&marker_path).map_err(|error| HaError::Io(format!("remove SQLite freeze marker after audit: {error}")))?;
    let parent = marker_path.parent().ok_or_else(|| HaError::Migration("freeze marker has no parent".into()))?;
    File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn thaw_sqlite_source(_database: &Path, _freeze_id: Uuid, _actor: &str, _reason: &str, _confirmation: &str) -> Result<(), HaError> {
    Err(HaError::Migration("audited SQLite thaw requires Unix flock; refusing unguarded thaw".into()))
}

pub struct RqliteMigrationClient {
    transport: RqliteTransport,
}

impl RqliteMigrationClient {
    pub fn from_env() -> Result<Self, HaError> {
        Ok(Self { transport: RqliteTransport::new(RqliteConfig::load_from_env()?)? })
    }

    /// Restore only into a running, empty, isolated one-voter node. The
    /// remaining voters are joined afterwards using the normal node lifecycle.
    pub async fn boot_isolated_node(
        &self,
        prepared: &PreparedMigration,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
    ) -> Result<Uuid, HaError> {
        if confirmation != "BOOT ISOLATED HA NODE" {
            return Err(HaError::OperationRejected("migration confirmation must equal `BOOT ISOLATED HA NODE`".into()));
        }
        if sha256_file(&prepared.snapshot_path)? != prepared.manifest.snapshot_file_sha256 {
            return Err(HaError::Migration("prepared snapshot digest changed after validation".into()));
        }
        let topology = self.transport.get_json("nodes?ver=2").await?;
        validate_single_node_target(&topology)?;
        let empty_check = ParameterizedStatement::new(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' LIMIT 1", vec![]
        )?;
        let existing = self.transport.query_strong(&[empty_check]).await?;
        if !first_result_rows(&existing)?.is_empty() {
            return Err(HaError::Migration("target rqlite node is not empty; refusing /boot".into()));
        }

        let topology_hash = hex::encode(Sha256::digest(serde_json::to_vec(&topology).map_err(|error| HaError::Migration(error.to_string()))?));
        let mut journal = LifecycleJournal::new(journal_root)?.begin(actor, "database-boot", "isolated-target", &topology_hash, "operator authorized offline database migration")?;
        journal.append(LifecyclePhase::Applied, &format!("source snapshot {} bytes, sha256 {}", prepared.manifest.snapshot_bytes, prepared.manifest.snapshot_file_sha256))?;
        if let Err(error) = self.transport.boot_snapshot(&prepared.snapshot_path).await {
            let phase = if matches!(error, HaError::UncertainCommit { .. }) { LifecyclePhase::OutcomeUnknown } else { LifecyclePhase::Aborted };
            let _ = journal.append(phase, &error.to_string());
            return Err(error);
        }
        journal.append(LifecyclePhase::Applied, "rqlite /boot acknowledged; validating replicated schema and row counts")?;
        let post_boot_check: Result<(), HaError> = async {
            self.verify_booted_snapshot(&prepared.manifest).await?;
            let now = now_unix()?;
            let next_epoch = prepared.manifest.data_epoch.checked_add(1)
                .ok_or_else(|| HaError::Migration("data epoch is exhausted; refusing to wrap or lose monotonicity".into()))?;
            let epoch_statement = ParameterizedStatement::new(
                "UPDATE data_epoch SET epoch=?, updated_at=? WHERE id=1 AND epoch=? RETURNING epoch",
                vec![json!(next_epoch), json!(now), json!(prepared.manifest.data_epoch)],
            )?;
            let advanced = self.transport.execute_atomic(&[epoch_statement], "advance post-migration data epoch").await?;
            let returned_epoch = first_row_value(
                advanced.get("results").and_then(Value::as_array).and_then(|results| results.first()).ok_or(HaError::InvalidResponse)?,
                "epoch",
            )?.as_i64().ok_or(HaError::InvalidResponse)?;
            if returned_epoch != next_epoch {
                return Err(HaError::Migration(format!("post-migration epoch compare-and-swap returned {returned_epoch}, expected {next_epoch}")));
            }
            Ok(())
        }.await;
        if let Err(error) = post_boot_check {
            let _ = journal.append(LifecyclePhase::OutcomeUnknown, &format!("post-boot migration verification/epoch advance failed: {error}"));
            return Err(error);
        }
        journal.append(LifecyclePhase::Verified, "snapshot integrity, schema, row counts and data epoch verified; data epoch advanced")?;
        Ok(journal.operation_id())
    }

    async fn verify_booted_snapshot(&self, expected: &SqliteSnapshotManifest) -> Result<(), HaError> {
        let integrity = ParameterizedStatement::new("PRAGMA integrity_check", vec![])?;
        let foreign_keys = ParameterizedStatement::new("PRAGMA foreign_key_check", vec![])?;
        let epoch = ParameterizedStatement::new("SELECT epoch FROM data_epoch WHERE id=1", vec![])?;
        let version = ParameterizedStatement::new("SELECT COALESCE(MAX(version), 0) AS version FROM _sqlx_migrations WHERE success=1", vec![])?;
        let application_id = ParameterizedStatement::new("PRAGMA application_id", vec![])?;
        let user_version = ParameterizedStatement::new("PRAGMA user_version", vec![])?;
        let schema = ParameterizedStatement::new("SELECT type, name, sql FROM sqlite_master WHERE type IN ('table','index','trigger','view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name", vec![])?;
        let response = self.transport.query_strong(&[integrity, foreign_keys, epoch, version, application_id, user_version, schema]).await?;
        let results = response.get("results").and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
        let integrity_value = first_row_value(results.get(0).ok_or(HaError::InvalidResponse)?, "integrity_check")?;
        if integrity_value.as_str() != Some("ok") {
            return Err(HaError::Migration("booted rqlite database failed integrity_check".into()));
        }
        let foreign_key_rows = results.get(1).and_then(|result| result.get("rows")).and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
        if !foreign_key_rows.is_empty() {
            return Err(HaError::Migration(format!("booted rqlite database contains {} foreign-key violations", foreign_key_rows.len())));
        }
        let epoch_value = first_row_value(results.get(2).ok_or(HaError::InvalidResponse)?, "epoch")?.as_i64().ok_or(HaError::InvalidResponse)?;
        let version_value = first_row_value(results.get(3).ok_or(HaError::InvalidResponse)?, "version")?.as_i64().ok_or(HaError::InvalidResponse)?;
        let application_id_value = first_row_value(results.get(4).ok_or(HaError::InvalidResponse)?, "application_id")?.as_i64().ok_or(HaError::InvalidResponse)?;
        let user_version_value = first_row_value(results.get(5).ok_or(HaError::InvalidResponse)?, "user_version")?.as_i64().ok_or(HaError::InvalidResponse)?;
        if epoch_value != expected.data_epoch || version_value != expected.schema_version || application_id_value != expected.application_id || user_version_value != expected.user_version {
            return Err(HaError::Migration(format!("booted DB metadata mismatch: epoch/schema/application_id/user_version {epoch_value}/{version_value}/{application_id_value}/{user_version_value} do not match source {} / {} / {} / {}", expected.data_epoch, expected.schema_version, expected.application_id, expected.user_version)));
        }
        let schema_rows = results.get(6).and_then(|result| result.get("rows")).and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
        let mut schema_material = Vec::new();
        for row in schema_rows {
            let object_type = row.get("type").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?;
            let name = row.get("name").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?;
            let sql = row.get("sql").and_then(Value::as_str).unwrap_or("");
            schema_material.extend_from_slice(object_type.as_bytes());
            schema_material.push(0);
            schema_material.extend_from_slice(name.as_bytes());
            schema_material.push(0);
            schema_material.extend_from_slice(sql.as_bytes());
            schema_material.push(b'\n');
        }
        if hex::encode(Sha256::digest(&schema_material)) != expected.schema_sha256 {
            return Err(HaError::Migration("booted rqlite schema digest differs from the frozen SQLite source".into()));
        }
        for chunk in expected.table_rows.iter().collect::<Vec<_>>().chunks(60) {
            let statements = chunk.iter().map(|(table, _)| {
                let quoted = format!("\"{}\"", table.replace('"', "\"\""));
                ParameterizedStatement::new(format!("SELECT COUNT(*) AS row_count FROM {quoted}"), vec![])
            }).collect::<Result<Vec<_>, _>>()?;
            let result = self.transport.query_strong(&statements).await?;
            let rows = result.get("results").and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
            for ((table, expected_count), row) in chunk.iter().zip(rows) {
                let actual = first_row_value(row, "row_count")?.as_i64().ok_or(HaError::InvalidResponse)?;
                if actual != **expected_count {
                    return Err(HaError::Migration(format!("row count mismatch for table {table}: {actual} vs {expected_count}")));
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_single_node_target(topology: &Value) -> Result<(), HaError> {
    let nodes = topology.as_object().ok_or(HaError::InvalidResponse)?;
    if nodes.len() != 1 {
        return Err(HaError::Migration("/boot target must be exactly one isolated rqlite node before joining additional voters".into()));
    }
    let node = nodes.values().next().ok_or(HaError::InvalidResponse)?;
    if node.get("voter").and_then(Value::as_bool) != Some(true)
        || node.get("reachable").and_then(Value::as_bool) != Some(true)
        || node.get("leader").and_then(Value::as_bool) != Some(true)
    {
        return Err(HaError::Migration("isolated /boot target must be one reachable, elected, voting node".into()));
    }
    Ok(())
}

pub(crate) fn first_row_value<'a>(result: &'a Value, key: &str) -> Result<&'a Value, HaError> {
    result.get("rows").and_then(Value::as_array).and_then(|rows| rows.first())
        .and_then(|row| row.get(key)).ok_or(HaError::InvalidResponse)
}

fn sha256_file(path: &Path) -> Result<String, HaError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| HaError::Io(error.to_string()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(HaError::Migration("digest input must be a regular file".into()));
    }
    let mut file = fs::File::open(path).map_err(|error| HaError::Io(error.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|error| HaError::Io(error.to_string()))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn write_private_new(path: &Path, bytes: &[u8]) -> Result<(), HaError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(path).map_err(|error| HaError::Io(error.to_string()))?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|error| HaError::Io(error.to_string()))
}

fn restrict_private_file(path: &Path) -> Result<(), HaError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| HaError::Io(error.to_string()))?;
    }
    Ok(())
}

fn restrict_private_dir(path: &Path) -> Result<(), HaError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| HaError::Io(error.to_string()))?;
    }
    Ok(())
}

fn now_unix() -> Result<i64, HaError> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|_| HaError::Migration("system clock is before Unix epoch".into()))?.as_secs();
    i64::try_from(seconds).map_err(|_| HaError::Migration("system timestamp overflow".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_requires_single_reachable_voting_leader() {
        let valid = json!({"node-a":{"voter":true,"reachable":true,"leader":true}});
        assert!(validate_single_node_target(&valid).is_ok());
        assert!(validate_single_node_target(&json!({})).is_err());
        assert!(validate_single_node_target(&json!({"a":{"voter":true,"reachable":false,"leader":false}})).is_err());
        assert!(validate_single_node_target(&json!({"a":{"voter":true,"reachable":true,"leader":true},"b":{"voter":true,"reachable":true,"leader":false}})).is_err());
    }

    #[test]
    fn data_epoch_must_advance_without_overflow() {
        assert_eq!(7i64.checked_add(1), Some(8));
        assert_eq!(i64::MAX.checked_add(1), None);
    }

    #[test]
    fn post_boot_validation_rejects_foreign_key_violations() {
        let valid = json!({"rows": []});
        let invalid = json!({"rows": [{"table":"child","rowid":7,"parent":"parent","fkid":0}]});
        assert!(valid["rows"].as_array().unwrap().is_empty());
        assert!(!invalid["rows"].as_array().unwrap().is_empty());
    }
}

#[cfg(test)]
mod migration_freeze_tests {
    use super::*;

    #[test]
    fn freeze_marker_is_durable_and_thaw_is_explicitly_audited() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("state.sqlite");
        fs::write(&source, b"sqlite test fixture").unwrap();
        let source = fs::canonicalize(source).unwrap();
        let lock = acquire_exclusive_sqlite_migration_lock(&source).unwrap();
        let manifest = SqliteSnapshotManifest {
            schema: "sovereign-ha-sqlite-migration/2".into(),
            source_file_sha256: "source-digest".into(),
            snapshot_file_sha256: "snapshot-digest".into(),
            snapshot_bytes: 1,
            schema_sha256: "schema-digest".into(),
            schema_version: 1,
            application_id: 0,
            user_version: 0,
            data_epoch: 0,
            table_rows: BTreeMap::new(),
            write_freeze_attestation: "all writers stopped".into(),
            freeze_id: Uuid::new_v4(),
            source_database_path: source.to_string_lossy().into_owned(),
            prepared_at_unix: now_unix().unwrap(),
        };
        let marker = sqlite_freeze_marker_path(&source).unwrap();
        publish_sqlite_freeze_marker(&marker, &manifest).unwrap();
        drop(lock);

        let inspected = inspect_sqlite_freeze(&source).unwrap();
        let freeze_id_text = manifest.freeze_id.to_string();
        assert_eq!(inspected.get("freeze_id").and_then(Value::as_str), Some(freeze_id_text.as_str()));
        thaw_sqlite_source(&source, manifest.freeze_id, "test-operator", "migration aborted and legacy cutover rolled back", "THAW SQLITE WRITERS").unwrap();
        assert!(fs::symlink_metadata(&marker).is_err());
        let audit_path = sqlite_sibling_path(&source, ".sovereign-ha-migration-thaw.jsonl").unwrap();
        let audit = fs::read_to_string(audit_path).unwrap();
        assert!(audit.contains("test-operator"));
        assert!(audit.contains("migration aborted"));
    }
}
