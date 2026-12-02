//! Cross-process guard that prevents SQLite from reopening during an HA
//! migration freeze. Every file-backed SqliteState holds a shared flock for
//! its full lifetime. The migration tool takes the matching exclusive flock
//! and publishes a durable marker before releasing it.

use std::{
    fs::{self, File, OpenOptions},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const LOCK_SUFFIX: &str = ".sovereign-ha-migration.lock";
const FREEZE_SUFFIX: &str = ".sovereign-ha-migration.freeze.json";

#[derive(Debug)]
pub(crate) struct SqliteMigrationLease {
    _file: File,
}

fn paths(database: &Path) -> Result<(PathBuf, PathBuf), String> {
    let file_name = database.file_name().ok_or_else(|| "SQLite database path has no filename".to_owned())?;
    let parent = database.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|e| format!("canonicalize SQLite database directory: {e}"))?;
    let base = parent.join(file_name);
    let base = base.to_str().ok_or_else(|| "SQLite database path must be UTF-8 for HA migration guard naming".to_owned())?;
    let lock = PathBuf::from(format!("{base}{LOCK_SUFFIX}"));
    let freeze = PathBuf::from(format!("{base}{FREEZE_SUFFIX}"));
    Ok((lock, freeze))
}

fn open_lock(path: &Path) -> Result<File, String> {
    let parent = path.parent().ok_or_else(|| "SQLite migration lock has no parent directory".to_owned())?;
    let parent_meta = fs::metadata(parent).map_err(|e| format!("inspect SQLite data directory: {e}"))?;
    if !parent_meta.is_dir() || parent_meta.permissions().mode() & 0o022 != 0
        || (parent_meta.uid() != nix::unistd::geteuid().as_raw() && parent_meta.uid() != 0)
    {
        return Err("SQLite data directory must be non-group/world-writable and owned by root or the current service user".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open SQLite migration lock {}: {e}", path.display()))?;
    let metadata = file.metadata().map_err(|e| format!("inspect SQLite migration lock: {e}"))?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.permissions().mode() & 0o7777 != 0o600
    {
        return Err("SQLite migration lock must be a current-user-owned 0600 regular file with one link".into());
    }
    Ok(file)
}

pub(crate) fn acquire_shared_migration_lease(database: &Path) -> Result<SqliteMigrationLease, String> {
    if let Ok(metadata) = fs::symlink_metadata(database) {
        if metadata.file_type().is_symlink() {
            return Err("SQLite database symlinks are refused while acquiring the HA migration lease".into());
        }
    }
    let (lock_path, freeze_path) = paths(database)?;
    let file = open_lock(&lock_path)?;
    nix::fcntl::flock(file.as_raw_fd(), nix::fcntl::FlockArg::LockSharedNonblock)
        .map_err(|_| "SQLite migration lock is held exclusively; refusing to open the database".to_owned())?;
    match fs::symlink_metadata(&freeze_path) {
        Ok(_) => Err(format!(
            "SQLite database is frozen for HA migration by {}; use the explicit audited thaw procedure only after aborting migration",
            freeze_path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SqliteMigrationLease { _file: file }),
        Err(error) => Err(format!("inspect SQLite migration freeze marker: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn shared_leases_coexist_and_freeze_marker_blocks_reopen() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("state.sqlite");
        fs::write(&db, b"fixture").unwrap();
        let first = acquire_shared_migration_lease(&db).unwrap();
        let second = acquire_shared_migration_lease(&db).unwrap();
        drop(first);
        drop(second);
        let (_, freeze) = paths(&db).unwrap();
        fs::write(freeze, br#"{"schema":"test"}"#).unwrap();
        let error = acquire_shared_migration_lease(&db).unwrap_err();
        assert!(error.contains("frozen for HA migration"));
    }

    #[test]
    fn active_exclusive_migration_lock_blocks_new_sqlite_state() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("state.sqlite");
        fs::write(&db, b"fixture").unwrap();
        let (lock_path, _) = paths(&db).unwrap();
        let file = open_lock(&lock_path).unwrap();
        nix::fcntl::flock(file.as_raw_fd(), nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap();
        let error = acquire_shared_migration_lease(&db).unwrap_err();
        assert!(error.contains("held exclusively"));
    }
}
