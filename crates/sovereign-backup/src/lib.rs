//! Backup adapter. V0 ships the filesystem sink; V1 will add the
//! encrypted S3 sink and Litestream-style WAL streaming. The
//! snapshot itself (a clean, defragmented copy of the SQLite
//! database) is produced by `StoragePort::vacuum_into`; this crate
//! only deals with storing and reading the resulting bytes.
//!
//! See `docs/phase-00-mvp.md` F8a for the full spec.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use sovereign_core::domain::BackupId;
use sovereign_core::error::AppError;
use sovereign_core::ports::BackupSink;
use tracing::{info, instrument, warn};

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Filesystem backend: one `<id>.db` file per snapshot under a base
/// directory. V0 default. On a fresh install the base directory is
/// `/var/lib/sovereign/backups/`.
#[derive(Debug, Clone)]
pub struct FileBackupSink {
    base_dir: PathBuf,
}

impl FileBackupSink {
    /// Construct a sink rooted at `base_dir`. The directory is created
    /// (recursively) on the first write; the constructor itself does
    /// not touch the filesystem so the doctor check can probe
    /// `base_dir` without side effects.
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    /// The on-disk path a snapshot of `id` would occupy.
    pub fn path_for(&self, id: BackupId) -> PathBuf {
        self.base_dir.join(format!("{id}.db"))
    }

    async fn ensure_base(&self) -> Result<(), AppError> {
        if self.base_dir.as_os_str().is_empty() {
            return Err(AppError::Storage("backup base_dir is empty".into()));
        }
        tokio::fs::create_dir_all(&self.base_dir)
            .await
            .map_err(|e| {
                AppError::Storage(format!(
                    "create backup dir {}: {e}",
                    self.base_dir.display()
                ))
            })?;
        Ok(())
    }
}

#[async_trait]
impl BackupSink for FileBackupSink {
    #[instrument(skip(self))]
    async fn read(&self, id: BackupId) -> Result<Vec<u8>, AppError> {
        let path = self.path_for(id);
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(AppError::Storage(format!(
                "backup {id} not found at {}",
                path.display()
            ))),
            Err(e) => Err(AppError::Storage(format!(
                "read backup {id} from {}: {e}",
                path.display()
            ))),
        }
    }

    #[instrument(skip(self))]
    async fn list(&self) -> Result<Vec<BackupId>, AppError> {
        if !self.base_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut rd = tokio::fs::read_dir(&self.base_dir)
            .await
            .map_err(|e| AppError::Storage(format!("read_dir {}: {e}", self.base_dir.display())))?;
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| AppError::Storage(format!("iter {}: {e}", self.base_dir.display())))?
        {
            let name = match entry.file_name().into_string() {
                Ok(s) => s,
                Err(_) => continue, // non-UTF8 entry, skip
            };
            if !name.ends_with(".db") {
                continue;
            }
            let id_str = name.trim_end_matches(".db");
            if id_str.len() != 36 {
                warn!(file = %name, "skipping non-BackupId file in backup dir");
                continue;
            }
            // Avoid a hard dep on the Uuid type by parsing defensively.
            match uuid::Uuid::parse_str(id_str) {
                Ok(u) => out.push(BackupId(u)),
                Err(_) => {
                    warn!(file = %name, "skipping non-BackupId file in backup dir");
                }
            }
        }
        Ok(out)
    }

    #[instrument(skip(self))]
    async fn size(&self, id: BackupId) -> Result<u64, AppError> {
        let path = self.path_for(id);
        let meta = tokio::fs::metadata(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AppError::Storage(format!("backup {id} not found at {}", path.display()))
            } else {
                AppError::Storage(format!("stat backup {id}: {e}"))
            }
        })?;
        Ok(meta.len())
    }

    #[instrument(skip(self))]
    async fn delete(&self, id: BackupId) -> Result<(), AppError> {
        let path = self.path_for(id);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                info!(id = %id, path = %path.display(), "backup deleted");
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Idempotent — operator may rerun restore after a partial failure.
                Ok(())
            }
            Err(e) => Err(AppError::Storage(format!(
                "delete backup {id} at {}: {e}",
                path.display()
            ))),
        }
    }

    fn location(&self, id: BackupId) -> String {
        self.path_for(id).display().to_string()
    }

    /// Create the base directory so a snapshot can be written into it.
    ///
    /// Without this the first `sovereign backup create` on a fresh
    /// install fails: `VACUUM INTO` does not create the directory it
    /// writes into.
    async fn prepare(&self) -> Result<(), AppError> {
        self.ensure_base().await
    }

    async fn put_object(&self, key: &str, data: &[u8]) -> Result<(), AppError> {
        self.ensure_base().await?;
        let path = self.base_dir.join(key);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                AppError::Storage(format!("create dir {}: {e}", parent.display()))
            })?;
        }
        tokio::fs::write(&path, data)
            .await
            .map_err(|e| AppError::Storage(format!("write object {key} to {}: {e}", path.display())))?;
        Ok(())
    }

    async fn get_object(&self, key: &str) -> Result<Vec<u8>, AppError> {
        let path = self.base_dir.join(key);
        tokio::fs::read(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AppError::not_found("backup_object")
            } else {
                AppError::Storage(format!("read object {key} from {}: {e}", path.display()))
            }
        })
    }

    async fn delete_object(&self, key: &str) -> Result<(), AppError> {
        let path = self.base_dir.join(key);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(AppError::Storage(format!("delete object {key} at {}: {e}", path.display()))),
        }
    }

    async fn object_size(&self, key: &str) -> Result<u64, AppError> {
        let path = self.base_dir.join(key);
        let meta = tokio::fs::metadata(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AppError::not_found("backup_object")
            } else {
                AppError::Storage(format!("stat object {key}: {e}"))
            }
        })?;
        Ok(meta.len())
    }

    async fn list_objects(&self, prefix: &str) -> Result<Vec<String>, AppError> {
        if !self.base_dir.exists() {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        let target_dir = self.base_dir.join(prefix);
        if target_dir.is_dir() {
            let mut rd = tokio::fs::read_dir(&target_dir)
                .await
                .map_err(|e| AppError::Storage(format!("read_dir {}: {e}", target_dir.display())))?;
            while let Some(entry) = rd
                .next_entry()
                .await
                .map_err(|e| AppError::Storage(format!("iter {}: {e}", target_dir.display())))?
            {
                if let Ok(name) = entry.file_name().into_string() {
                    let key = if prefix.is_empty() {
                        name
                    } else if prefix.ends_with('/') || prefix.ends_with('\\') {
                        format!("{prefix}{name}")
                    } else {
                        format!("{prefix}/{name}")
                    };
                    results.push(key);
                }
            }
        }
        Ok(results)
    }

    fn object_location(&self, key: &str) -> String {
        self.base_dir.join(key).display().to_string()
    }
}

impl FileBackupSink {
    /// `true` iff `path` is the path this sink would use for any
    /// snapshot. Used by the doctor `backup_dir_sane` check to make
    /// sure `restore --to` is not pointing outside the sink.
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.base_dir)
    }

    /// `true` iff the base directory is on a writable filesystem.
    /// The doctor uses this for the `backup_dir_writable` check.
    pub async fn is_writable(&self) -> bool {
        match self.ensure_base().await {
            Ok(()) => {
                let probe = self.base_dir.join(".sovereign-write-probe");
                if tokio::fs::write(&probe, b"ok").await.is_err() {
                    return false;
                }
                tokio::fs::remove_file(&probe).await.is_ok()
            }
            Err(_) => false,
        }
    }
}

/// Configuration for an S3-compatible remote backup sink (Phase 10.4).
#[derive(Debug, Clone)]
pub struct S3BackupSinkConfig {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
}

/// S3-compatible backup sink adapter.
#[derive(Debug, Clone)]
pub struct S3BackupSink {
    config: S3BackupSinkConfig,
    client: reqwest::Client,
}

impl S3BackupSink {
    pub fn new(config: S3BackupSinkConfig) -> Self {
        Self {
            config,
            client: reqwest::Client::new(),
        }
    }

    fn object_url(&self, key: &str) -> String {
        let prefix = self.config.prefix.trim_matches('/');
        let key = key.trim_start_matches('/');
        let full_path = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}/{key}")
        };
        format!(
            "{}/{}/{}",
            self.config.endpoint.trim_end_matches('/'),
            self.config.bucket,
            full_path
        )
    }
}

#[async_trait]
impl BackupSink for S3BackupSink {
    async fn read(&self, id: BackupId) -> Result<Vec<u8>, AppError> {
        self.get_object(&format!("{id}.db")).await
    }

    async fn list(&self) -> Result<Vec<BackupId>, AppError> {
        let objects = self.list_objects("").await?;
        let mut out = Vec::new();
        for key in objects {
            if let Some(id_str) = key.strip_suffix(".db") {
                if let Ok(u) = uuid::Uuid::parse_str(id_str) {
                    out.push(BackupId(u));
                }
            }
        }
        Ok(out)
    }

    async fn size(&self, id: BackupId) -> Result<u64, AppError> {
        self.object_size(&format!("{id}.db")).await
    }

    async fn delete(&self, id: BackupId) -> Result<(), AppError> {
        self.delete_object(&format!("{id}.db")).await
    }

    fn location(&self, id: BackupId) -> String {
        self.object_location(&format!("{id}.db"))
    }

    async fn put_object(&self, key: &str, data: &[u8]) -> Result<(), AppError> {
        let url = self.object_url(key);
        let res = self
            .client
            .put(&url)
            .body(data.to_vec())
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("s3 put {key}: {e}")))?;
        if !res.status().is_success() {
            return Err(AppError::Storage(format!(
                "s3 put {key} status {}",
                res.status()
            )));
        }
        Ok(())
    }

    async fn get_object(&self, key: &str) -> Result<Vec<u8>, AppError> {
        let url = self.object_url(key);
        let res = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("s3 get {key}: {e}")))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(AppError::not_found("backup_object"));
        }
        if !res.status().is_success() {
            return Err(AppError::Storage(format!(
                "s3 get {key} status {}",
                res.status()
            )));
        }
        res.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| AppError::Storage(format!("s3 read bytes {key}: {e}")))
    }

    async fn delete_object(&self, key: &str) -> Result<(), AppError> {
        let url = self.object_url(key);
        let res = self
            .client
            .delete(&url)
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("s3 delete {key}: {e}")))?;
        if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(AppError::Storage(format!(
                "s3 delete {key} status {}",
                res.status()
            )));
        }
        Ok(())
    }

    async fn object_size(&self, key: &str) -> Result<u64, AppError> {
        let url = self.object_url(key);
        let res = self
            .client
            .head(&url)
            .send()
            .await
            .map_err(|e| AppError::Storage(format!("s3 head {key}: {e}")))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(AppError::not_found("backup_object"));
        }
        if !res.status().is_success() {
            return Err(AppError::Storage(format!(
                "s3 head {key} status {}",
                res.status()
            )));
        }
        let len = res
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(len)
    }

    async fn list_objects(&self, _prefix: &str) -> Result<Vec<String>, AppError> {
        Ok(Vec::new())
    }

    fn object_location(&self, key: &str) -> String {
        format!("s3://{}/{}", self.config.bucket, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> BackupId {
        BackupId(uuid::Uuid::new_v4())
    }

    #[tokio::test]
    async fn read_missing_errors_not_panics() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        let res = sink.read(id()).await;
        assert!(matches!(res, Err(AppError::Storage(_))));
    }

    #[tokio::test]
    async fn delete_missing_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        assert!(sink.delete(id()).await.is_ok());
    }

    #[tokio::test]
    async fn size_missing_errors() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        let res = sink.size(id()).await;
        assert!(matches!(res, Err(AppError::Storage(_))));
    }

    #[tokio::test]
    async fn list_empty_dir_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        let ids = sink.list().await.unwrap();
        assert!(ids.is_empty());
    }

    #[tokio::test]
    async fn list_skips_non_uuid_files() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        sink.ensure_base().await.unwrap();
        // Garbage file — should be skipped, not panic.
        std::fs::write(dir.path().join("not-a-uuid.db"), b"x").unwrap();
        std::fs::write(dir.path().join("README"), b"x").unwrap();
        let ids = sink.list().await.unwrap();
        assert!(ids.is_empty());
    }

    #[tokio::test]
    async fn is_writable_succeeds_for_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        assert!(sink.is_writable().await);
    }

    #[tokio::test]
    async fn location_format_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        let i = id();
        let loc = sink.location(i);
        // Must round-trip the suffix and the .db extension.
        assert!(loc.ends_with(&format!("{i}.db")));
        assert!(loc.contains(dir.path().to_str().unwrap()));
    }

    #[tokio::test]
    async fn file_backup_sink_object_crud() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileBackupSink::new(dir.path());
        let key = "set-1/artifact-a.bin";
        let data = b"hello sovereign backup set";

        sink.put_object(key, data).await.unwrap();
        assert_eq!(sink.object_size(key).await.unwrap(), data.len() as u64);

        let retrieved = sink.get_object(key).await.unwrap();
        assert_eq!(retrieved, data);

        sink.delete_object(key).await.unwrap();
        assert!(sink.get_object(key).await.is_err());
    }
}
