//! rqlite-aware backup and encrypted Sovereign DR bundle import/export.
//! Backups are requested through the supported HTTP API, never by opening
//! rqlite's private on-disk SQLite files.

use std::{fs, io::Write, path::Path, time::{SystemTime, UNIX_EPOCH}};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sovereign_dr::{open_bundle, write_bundle_from_files, Inventory, MemberKind, MemberSource, SecretString, SourceInfo};
use uuid::Uuid;

use crate::{
    lifecycle::{LifecycleJournal, LifecyclePhase},
    migration::{validate_single_node_target, first_row_value},
    HaError, ParameterizedStatement, RqliteConfig,
    transport::RqliteTransport,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupMetadata {
    schema: String,
    backup_sha256: String,
    backup_bytes: u64,
    schema_version: i64,
    data_epoch: i64,
    created_at_unix: i64,
    source_cluster: String,
}

pub struct RqliteBackupClient {
    transport: RqliteTransport,
}

/// Restore identity is intentionally separate from the backup reader. It has
/// `status`, `query`, `execute`, and `load` permissions, while the backup
/// identity is restricted to `status` and `backup`.
pub struct RqliteRestoreClient {
    transport: RqliteTransport,
}

impl RqliteBackupClient {
    pub fn from_env() -> Result<Self, HaError> {
        Ok(Self { transport: RqliteTransport::new(RqliteConfig::backup_from_env()?)? })
    }

    /// Export the cluster snapshot via GET /db/backup, then wrap it in an
    /// authenticated and encrypted .sovdr bundle. The output must not exist.
    pub async fn create_encrypted_backup(
        &self,
        destination: &Path,
        passphrase: &SecretString,
        source_cluster: &str,
        max_backup_bytes: u64,
    ) -> Result<Uuid, HaError> {
        validate_label(source_cluster, "source cluster")?;
        let stage = tempfile::Builder::new().prefix("sovereign-rqlite-backup-").tempdir()
            .map_err(|error| HaError::Io(error.to_string()))?;
        restrict_private_dir(stage.path())?;
        let backup_path = stage.path().join("rqlite-backup.sqlite");
        let bytes = self.transport.download_backup(&backup_path, max_backup_bytes).await?;
        // Read metadata from the exported snapshot itself. Reading it from the
        // live cluster before or after the backup would race concurrent writes
        // and could label a snapshot with the wrong data_epoch/schema version.
        let metadata_values = inspect_backup_sqlite(&backup_path).await?;
        let metadata = BackupMetadata {
            schema: "sovereign-ha-backup/1".into(),
            backup_sha256: sha256_file(&backup_path)?,
            backup_bytes: bytes,
            schema_version: metadata_values.0,
            data_epoch: metadata_values.1,
            created_at_unix: now_unix()?,
            source_cluster: source_cluster.to_owned(),
        };
        let metadata_path = stage.path().join("metadata.json");
        let metadata_bytes = serde_json::to_vec_pretty(&metadata).map_err(|error| HaError::Migration(error.to_string()))?;
        write_private_new(&metadata_path, &metadata_bytes)?;
        let manifest = write_bundle_from_files(
            destination,
            passphrase,
            SourceInfo { version: env!("CARGO_PKG_VERSION").into(), protocol: 1, target: source_cluster.to_owned() },
            metadata.schema_version,
            metadata.data_epoch,
            true,
            Inventory::default(),
            vec!["rqlite backup acquired via GET /db/backup?fmt=delete".into(), "restore only into a fresh isolated one-node cluster, then join two additional voters".into()],
            vec![
                MemberSource { path: "database/rqlite.sqlite".into(), kind: MemberKind::Backup, source: backup_path },
                MemberSource { path: "metadata/cluster.json".into(), kind: MemberKind::Config, source: metadata_path },
            ],
        ).map_err(|error| HaError::Migration(format!("create encrypted DR bundle: {error}")))?;
        let operation_id = Uuid::new_v4();
        tracing::info!(operation_id = %operation_id, backup_bytes = bytes, data_epoch = manifest.data_epoch, "encrypted rqlite backup created");
        Ok(operation_id)
    }

 }

impl RqliteRestoreClient {
    pub fn from_env() -> Result<Self, HaError> {
        Ok(Self { transport: RqliteTransport::new(RqliteConfig::load_from_env()?)? })
    }

    /// Restore a verified encrypted DR bundle into a new, isolated, empty
    /// single-voter cluster. It deliberately does not reconfigure or join
    /// additional voters; the node lifecycle workflow does that afterwards.
    pub async fn restore_to_isolated_node(
        &self,
        bundle_path: &Path,
        passphrase: &SecretString,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
    ) -> Result<Uuid, HaError> {
        if confirmation != "RESTORE ISOLATED HA NODE" {
            return Err(HaError::OperationRejected("restore confirmation must equal `RESTORE ISOLATED HA NODE`".into()));
        }
        let opened = open_bundle(bundle_path, passphrase)
            .map_err(|error| HaError::Migration(format!("verify encrypted DR bundle: {error}")))?;
        if opened.manifest.schema != sovereign_dr::FORMAT_SCHEMA || !opened.manifest.live || opened.manifest.data_epoch < 0 || opened.manifest.schema_version < 1 {
            return Err(HaError::Migration("DR bundle manifest is not a supported live cluster backup".into()));
        }
        let backup_member = opened.manifest.members.iter().find(|member| member.path == "database/rqlite.sqlite" && member.kind == MemberKind::Backup)
            .ok_or_else(|| HaError::Migration("DR bundle is missing the rqlite database backup member".into()))?;
        let metadata_member = opened.manifest.members.iter().find(|member| member.path == "metadata/cluster.json" && member.kind == MemberKind::Config)
            .ok_or_else(|| HaError::Migration("DR bundle is missing the rqlite backup metadata member".into()))?;
        let metadata_bytes = opened.read_member(&metadata_member.path)
            .map_err(|error| HaError::Migration(error.to_string()))?
            .ok_or_else(|| HaError::Migration("backup metadata member is absent".into()))?;
        let metadata: BackupMetadata = serde_json::from_slice(&metadata_bytes)
            .map_err(|error| HaError::Migration(format!("backup metadata JSON is invalid: {error}")))?;
        if metadata.schema != "sovereign-ha-backup/1"
            || metadata.backup_bytes != backup_member.size
            || metadata.schema_version != opened.manifest.schema_version
            || metadata.data_epoch != opened.manifest.data_epoch
        {
            return Err(HaError::Migration("backup metadata does not match the authenticated DR manifest".into()));
        }

        let topology = self.transport.get_json("nodes?ver=2").await?;
        validate_single_node_target(&topology)?;
        let empty = ParameterizedStatement::new("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' LIMIT 1", vec![])?;
        let existing = self.transport.query_strong(&[empty]).await?;
        let rows = existing.get("results").and_then(Value::as_array).and_then(|results| results.first()).and_then(|result| result.get("rows")).and_then(Value::as_array)
            .ok_or(HaError::InvalidResponse)?;
        if !rows.is_empty() {
            return Err(HaError::Migration("restore target database is not empty; refusing /boot".into()));
        }

        let stage = tempfile::Builder::new().prefix("sovereign-ha-restore-").tempdir()
            .map_err(|error| HaError::Io(error.to_string()))?;
        restrict_private_dir(stage.path())?;
        let snapshot_path = stage.path().join("restore.sqlite");
        opened.extract_member_to_file(&backup_member.path, &snapshot_path)
            .map_err(|error| HaError::Migration(format!("extract verified backup: {error}")))?;
        if sha256_file(&snapshot_path)? != metadata.backup_sha256 {
            return Err(HaError::Migration("restored backup file digest does not match authenticated metadata".into()));
        }
        let topology_hash = hex::encode(Sha256::digest(serde_json::to_vec(&topology).map_err(|error| HaError::Migration(error.to_string()))?));
        let mut journal = LifecycleJournal::new(journal_root)?.begin(actor, "dr-restore", "isolated-target", &topology_hash, "operator authorized restore from encrypted sovereign DR bundle")?;
        if let Err(error) = self.transport.boot_snapshot(&snapshot_path).await {
            let phase = if matches!(error, HaError::UncertainCommit { .. }) { LifecyclePhase::OutcomeUnknown } else { LifecyclePhase::Aborted };
            let _ = journal.append(phase, &error.to_string());
            return Err(error);
        }
        journal.append(LifecyclePhase::Applied, "rqlite /boot acknowledged; verifying backup metadata")?;
        let post_boot_check: Result<(), HaError> = async {
            let (schema_version, data_epoch) = self.read_database_metadata().await?;
            if schema_version != metadata.schema_version || data_epoch != metadata.data_epoch {
                return Err(HaError::Migration("restored database metadata mismatch; do not admit additional voters".into()));
            }
            let integrity = ParameterizedStatement::new("PRAGMA integrity_check", vec![])?;
            let foreign_keys = ParameterizedStatement::new("PRAGMA foreign_key_check", vec![])?;
            let result = self.transport.query_strong(&[integrity, foreign_keys]).await?;
            let results = result.get("results").and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
            let integrity = first_row_value(results.first().ok_or(HaError::InvalidResponse)?, "integrity_check")?.as_str().unwrap_or_default();
            if integrity != "ok" {
                return Err(HaError::Migration("restored rqlite database failed integrity_check".into()));
            }
            let foreign_key_rows = results.get(1).and_then(|item| item.get("rows")).and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
            if !foreign_key_rows.is_empty() {
                return Err(HaError::Migration(format!("restored rqlite database contains {} foreign-key violations", foreign_key_rows.len())));
            }
            let next_epoch = metadata.data_epoch.checked_add(1)
                .ok_or_else(|| HaError::Migration("DR restore data epoch is exhausted; refusing to wrap or lose monotonicity".into()))?;
            let now = now_unix()?;
            let advance = ParameterizedStatement::new(
                "UPDATE data_epoch SET epoch=?, updated_at=? WHERE id=1 AND epoch=? RETURNING epoch",
                vec![serde_json::json!(next_epoch), serde_json::json!(now), serde_json::json!(metadata.data_epoch)],
            )?;
            let advanced = self.transport.execute_atomic(&[advance], "advance DR restore data epoch").await?;
            let returned_epoch = first_result_value(&advanced, "epoch")?.as_i64().ok_or(HaError::InvalidResponse)?;
            if returned_epoch != next_epoch {
                return Err(HaError::Migration(format!("DR restore epoch compare-and-swap returned {returned_epoch}, expected {next_epoch}")));
            }
            Ok(())
        }.await;
        if let Err(error) = post_boot_check {
            let _ = journal.append(LifecyclePhase::OutcomeUnknown, &format!("post-boot restore verification/epoch advance failed: {error}"));
            return Err(error);
        }
        journal.append(LifecyclePhase::Verified, "encrypted bundle authenticated, member digest checked, database metadata/integrity verified, epoch advanced")?;
        Ok(journal.operation_id())
    }

    async fn read_database_metadata(&self) -> Result<(i64, i64), HaError> {
        let schema = ParameterizedStatement::new("SELECT COALESCE(MAX(version), 0) AS version FROM _sqlx_migrations WHERE success=1", vec![])?;
        let epoch = ParameterizedStatement::new("SELECT epoch FROM data_epoch WHERE id=1", vec![])?;
        let response = self.transport.query_strong(&[schema, epoch]).await?;
        let version = first_result_value_at(&response, 0, "version")?.as_i64().ok_or(HaError::InvalidResponse)?;
        let data_epoch = first_result_value_at(&response, 1, "epoch")?.as_i64().ok_or(HaError::InvalidResponse)?;
        if version < 1 || data_epoch < 0 {
            return Err(HaError::Migration("cluster schema version or data epoch is invalid".into()));
        }
        Ok((version, data_epoch))
    }
}

async fn inspect_backup_sqlite(path: &Path) -> Result<(i64, i64), HaError> {
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(false).read_only(true).foreign_keys(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await
        .map_err(|error| HaError::BackupStreamFailed(format!("open downloaded rqlite backup: {error}")))?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&pool).await
        .map_err(|error| HaError::BackupStreamFailed(format!("backup integrity_check: {error}")))?;
    if integrity != "ok" {
        pool.close().await;
        return Err(HaError::BackupStreamFailed(format!("downloaded backup integrity_check returned {integrity:?}")));
    }
    let fk = sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await
        .map_err(|error| HaError::BackupStreamFailed(format!("backup foreign_key_check: {error}")))?;
    if !fk.is_empty() {
        pool.close().await;
        return Err(HaError::BackupStreamFailed(format!("downloaded backup contains {} foreign-key violations", fk.len())));
    }
    let schema_version: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success=1").fetch_one(&pool).await
        .map_err(|error| HaError::BackupStreamFailed(format!("read backup migration version: {error}")))?;
    let data_epoch: i64 = sqlx::query_scalar("SELECT epoch FROM data_epoch WHERE id=1").fetch_one(&pool).await
        .map_err(|error| HaError::BackupStreamFailed(format!("read backup data_epoch: {error}")))?;
    pool.close().await;
    if schema_version < 1 || data_epoch < 0 {
        return Err(HaError::BackupStreamFailed("backup schema version or data_epoch is invalid".into()));
    }
    Ok((schema_version, data_epoch))
}

fn first_result_value<'a>(response: &'a Value, key: &str) -> Result<&'a Value, HaError> {
    first_result_value_at(response, 0, key)
}

fn first_result_value_at<'a>(response: &'a Value, index: usize, key: &str) -> Result<&'a Value, HaError> {
    let result = response.get("results").and_then(Value::as_array).and_then(|results| results.get(index)).ok_or(HaError::InvalidResponse)?;
    first_row_value(result, key)
}

fn sha256_file(path: &Path) -> Result<String, HaError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| HaError::Io(error.to_string()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() { return Err(HaError::Migration("backup input must be a regular file".into())); }
    let mut file = fs::File::open(path).map_err(|error| HaError::Io(error.to_string()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = std::io::Read::read(&mut file, &mut buffer).map_err(|error| HaError::Io(error.to_string()))?;
        if count == 0 { break; }
        hash.update(&buffer[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn write_private_new(path: &Path, bytes: &[u8]) -> Result<(), HaError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| HaError::Io(error.to_string()))?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|error| HaError::Io(error.to_string()))
}

fn restrict_private_dir(path: &Path) -> Result<(), HaError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| HaError::Io(error.to_string()))?;
    }
    Ok(())
}

fn validate_label(value: &str, label: &str) -> Result<(), HaError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(HaError::Configuration(format!("{label} must be 1..=256 printable bytes".into())));
    }
    Ok(())
}

fn now_unix() -> Result<i64, HaError> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|_| HaError::Configuration("system clock is before Unix epoch".into()))?.as_secs();
    i64::try_from(seconds).map_err(|_| HaError::Configuration("system timestamp overflow".into()))
}
