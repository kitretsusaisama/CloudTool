// `sovereign dr` — authenticated whole-host disaster recovery.
//
// Recovery is deliberately offline and fail-closed: the importer validates
// the encrypted archive, manifest, DB schema/epoch, backup references, and all
// destinations before committing any restored files.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use age::secrecy::SecretString;
use secrecy::ExposeSecret;
use sha2::Digest;
use sovereign_backup::FileBackupSink;
use sovereign_core::domain::audit::kind;
use sovereign_core::domain::{
    ArtifactKind, AuditEvent, BackupArtifact, BackupArtifactId, BackupScope, BackupSet,
    BackupSetId, BackupSetState, Timestamp,
};
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_dr::{
    open_bundle, write_bundle_from_files, MemberKind, MemberSource, Manifest, SourceInfo,
};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::{Cmd, DrCmd};
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::Output;

/// Latest migration in this binary. The static verifier asserts that this
/// remains equal to the highest migration filename in the SQLite crate.
pub const CURRENT_SCHEMA_VERSION: i64 = 62;
const JOB_SCAN_LIMIT: i64 = 10_000;
const INVENTORY_SCAN_LIMIT: u32 = 10_000;
const DEFAULT_VOLUME_LIMIT_MB: u64 = 4096;
const MIN_DR_PASSPHRASE_CHARS: usize = 12;

fn read_dr_passphrase() -> Result<SecretString, String> {
    let value = match std::env::var("SOVEREIGN_DR_PASSPHRASE") {
        Ok(value) if !value.is_empty() => value,
        Ok(_) => return Err("SOVEREIGN_DR_PASSPHRASE is set but empty".into()),
        Err(_) => rpassword::prompt_password("DR bundle passphrase: ")
            .map_err(|e| format!("read DR passphrase: {e}"))?,
    };
    if value.chars().count() < MIN_DR_PASSPHRASE_CHARS {
        return Err(format!(
            "DR passphrase must contain at least {MIN_DR_PASSPHRASE_CHARS} characters"
        ));
    }
    Ok(SecretString::from(value))
}

fn read_local_passphrase() -> Result<SecretString, String> {
    let value = match std::env::var("SOVEREIGN_PASSPHRASE") {
        Ok(value) if !value.is_empty() => value,
        Ok(_) => return Err("SOVEREIGN_PASSPHRASE is set but empty".into()),
        Err(_) => rpassword::prompt_password("Local Sovereign master-key passphrase: ")
            .map_err(|e| format!("read local master-key passphrase: {e}"))?,
    };
    if value.is_empty() {
        return Err("local master-key passphrase cannot be empty".into());
    }
    Ok(SecretString::from(value))
}

fn ensure_fresh_db_target(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 0 => {
            Err(format!("target DB {} must not exist or must be an empty regular file", path.display()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect target DB {}: {error}", path.display())),
    }
}

/// Inspect a restore destination without following symlinks and without
/// treating permission/I/O errors as absence.
fn inspect_restore_destination(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("refusing symlink restore destination {}", path.display()))
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect restore destination {}: {error}", path.display())),
    }
}

fn ensure_restore_destination_absent(path: &Path) -> Result<(), String> {
    if inspect_restore_destination(path)?.is_some() {
        return Err(format!("restore destination {} already exists", path.display()));
    }
    Ok(())
}

fn report_error(out: &Output, code: &str, message: &str, exit: AppExit) -> Dispatch {
    let _ = out.err(&format!("error: {message} (code={code})"));
    Dispatch::Err(exit)
}

fn resolve_config_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(path) = std::env::var_os("SOVEREIGN_CONFIG") {
        return PathBuf::from(path);
    }
    PathBuf::from(crate::config::DEFAULT_CONFIG_PATH)
}

pub(crate) fn daemon_probe(config_path: Option<&Path>) -> Result<bool, String> {
    let config = crate::config::DaemonConfig::load(config_path)?;
    let listen = config
        .listen
        .as_deref()
        .unwrap_or(crate::config::DEFAULT_LISTEN);
    let addresses = listen
        .to_socket_addrs()
        .map_err(|e| format!("resolve daemon listen address {listen}: {e}"))?;
    let mut any_address = false;
    for address in addresses {
        any_address = true;
        if TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok() {
            return Ok(true);
        }
    }
    if !any_address {
        return Err(format!("daemon listen address {listen} resolved to no addresses"));
    }
    Ok(false)
}

fn estimate_and_check_free_space(output_path: &Path, member_paths: &[PathBuf]) -> Result<u64, String> {
    let mut total = 0_u64;
    for path in member_paths {
        let metadata = fs::metadata(path)
            .map_err(|e| format!("stat export member {}: {e}", path.display()))?;
        total = total
            .checked_add(metadata.len())
            .ok_or_else(|| "export size estimate overflow".to_string())?;
    }
    let required = total
        .checked_mul(2)
        .and_then(|n| n.checked_add(64 * 1024 * 1024))
        .ok_or_else(|| "free-space estimate overflow".to_string())?;
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("create output directory {}: {e}", parent.display()))?;

    let df = [Path::new("/usr/bin/df"), Path::new("/bin/df")]
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| "cannot verify output free space: df utility is unavailable".to_string())?;
    let output = Command::new(df)
        .arg("-Pk")
        .arg(parent)
        .output()
        .map_err(|e| format!("run df for {}: {e}", parent.display()))?;
    if !output.status.success() {
        return Err(format!(
            "df could not verify free space for {}: {}",
            parent.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let row = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "df returned no filesystem row".to_string())?;
    let columns: Vec<&str> = row.split_whitespace().collect();
    let available_kib: u64 = columns
        .get(3)
        .ok_or_else(|| "cannot parse available blocks from df output".to_string())?
        .parse()
        .map_err(|e| format!("invalid df available-block count: {e}"))?;
    let available = available_kib.saturating_mul(1024);
    if available < required {
        return Err(format!(
            "insufficient free space: estimated need {} bytes (2x members + 64 MiB), available {} bytes",
            required, available
        ));
    }
    Ok(required)
}

fn safe_component(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(format!("unsafe path component {value:?}"));
    }
    Ok(())
}

fn volume_source_path(app_name: &str, source: &str) -> PathBuf {
    let path = PathBuf::from(source);
    if path.is_absolute() {
        path
    } else {
        PathBuf::from("/opt/sovereign/apps")
            .join(app_name)
            .join(path)
    }
}

fn canonical_mount_root(app_name: &str, source: &str) -> Result<PathBuf, String> {
    let app_root = PathBuf::from("/opt/sovereign/apps").join(app_name);
    let allowed_roots = [
        app_root,
        PathBuf::from("/var/lib/sovereign/apps").join(app_name),
        PathBuf::from("/var/lib/sovereign/data").join(app_name),
    ];
    let requested = volume_source_path(app_name, source);
    let requested_metadata = fs::symlink_metadata(&requested)
        .map_err(|e| format!("stat volume source {}: {e}", requested.display()))?;
    if requested_metadata.file_type().is_symlink() || !requested_metadata.is_dir() {
        return Err(format!("volume source {} must be a real directory (symlink roots are not backed up)", requested.display()));
    }
    let resolved = fs::canonicalize(&requested)
        .map_err(|e| format!("resolve volume source {}: {e}", requested.display()))?;
    let mut allowed = false;
    for root in allowed_roots {
        if let Ok(root) = fs::canonicalize(root) {
            if resolved.starts_with(root) {
                allowed = true;
                break;
            }
        }
    }
    if !allowed {
        return Err(format!(
            "volume source {} resolves outside the app data roots",
            requested.display()
        ));
    }
    let metadata = fs::symlink_metadata(&resolved)
        .map_err(|e| format!("stat volume source {}: {e}", resolved.display()))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(format!(
            "volume source {} must be a real directory (symlinks are not backed up)",
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn archive_volume(source: &Path, destination: &Path, max_bytes: u64) -> Result<u64, String> {
    let file = File::create(destination)
        .map_err(|e| format!("create volume archive {}: {e}", destination.display()))?;
    let mut archive = tar::Builder::new(file);
    let mut total = 0_u64;
    let mut entry_count = 0_usize;
    append_volume_directory(&mut archive, source, source, &mut total, &mut entry_count, max_bytes)?;
    archive
        .finish()
        .map_err(|e| format!("finish volume archive {}: {e}", destination.display()))?;
    let file = archive
        .into_inner()
        .map_err(|e| format!("close volume archive {}: {e}", destination.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync volume archive {}: {e}", destination.display()))?;
    Ok(total)
}

fn append_volume_directory<W: Write>(
    archive: &mut tar::Builder<W>,
    root: &Path,
    current: &Path,
    total: &mut u64,
    entry_count: &mut usize,
    max_bytes: u64,
) -> Result<(), String> {
    let mut entries = fs::read_dir(current)
        .map_err(|e| format!("read volume directory {}: {e}", current.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("enumerate volume directory {}: {e}", current.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        *entry_count += 1;
        if *entry_count > 100_000 {
            return Err("volume tree exceeds 100000 entries".into());
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| format!("stat volume entry {}: {e}", path.display()))?;
        let relative = path
            .strip_prefix(root)
            .map_err(|e| format!("volume path escaped root: {e}"))?;
        let relative_text = relative
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 volume path {} is unsupported", relative.display()))?
            .replace('\\', "/");
        validate_archive_relative_path(&relative_text)?;
        if metadata.file_type().is_symlink() {
            return Err(format!("volume contains symlink {}; refusing export", path.display()));
        }
        if metadata.is_dir() {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o700);
            header.set_cksum();
            archive
                .append_data(&mut header, format!("{relative_text}/"), io::empty())
                .map_err(|e| format!("archive directory {}: {e}", path.display()))?;
            append_volume_directory(archive, root, &path, total, entry_count, max_bytes)?;
        } else if metadata.is_file() {
            *total = total
                .checked_add(metadata.len())
                .ok_or_else(|| "volume size overflow".to_string())?;
            if *total > max_bytes {
                return Err(format!(
                    "volume {} exceeds configured cap of {} bytes",
                    root.display(), max_bytes
                ));
            }
            let mut source_options = OpenOptions::new();
            source_options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                source_options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            let mut source_file = source_options.open(&path)
                .map_err(|e| format!("open volume file {} without following symlinks: {e}", path.display()))?;
            if source_file.metadata().map_err(|e| e.to_string())?.len() != metadata.len() {
                return Err(format!("volume file {} changed while being archived", path.display()));
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(metadata.len());
            header.set_mode(0o600);
            header.set_cksum();
            archive
                .append_data(&mut header, &relative_text, &mut source_file)
                .map_err(|e| format!("archive volume file {}: {e}", path.display()))?;
        } else {
            return Err(format!(
                "volume contains unsupported special file {}; refusing export",
                path.display()
            ));
        }
    }
    Ok(())
}

fn validate_archive_relative_path(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('/')
        || value.starts_with('\\')
        || value.contains('\\')
        || value.contains(':')
        || value.contains('\0')
    {
        return Err(format!("unsafe archive path {value:?}"));
    }
    for part in value.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("unsafe archive path {value:?}"));
        }
    }
    for component in Path::new(value).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(format!("unsafe archive path {value:?}"));
        }
    }
    Ok(())
}

fn extract_volume_archive(
    archive_path: &Path,
    destination: &Path,
    max_bytes: u64,
) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|e| format!("create volume restore target {}: {e}", destination.display()))?;
    let file = File::open(archive_path)
        .map_err(|e| format!("open volume archive {}: {e}", archive_path.display()))?;
    let mut archive = tar::Archive::new(file);
    let mut seen = BTreeSet::new();
    let mut total = 0_u64;
    let mut entry_count = 0_usize;
    let entries = archive
        .entries()
        .map_err(|e| format!("read volume archive {}: {e}", archive_path.display()))?;
    for entry in entries {
        entry_count += 1;
        if entry_count > 100_000 {
            return Err("volume archive contains more than 100000 entries".into());
        }
        let mut entry = entry.map_err(|e| format!("read volume member: {e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("read volume member path: {e}"))?
            .into_owned();
        let archive_text = path
            .to_str()
            .ok_or_else(|| "volume archive contains non-UTF-8 path".to_string())?;
        let kind = entry.header().entry_type();
        // tar conventionally represents directories with one trailing slash.
        // Canonicalize that marker before validation and duplicate detection;
        // otherwise our own exporter would create archives the importer rejects.
        let text = if kind.is_dir() {
            archive_text.strip_suffix('/').unwrap_or(archive_text)
        } else {
            archive_text
        };
        validate_archive_relative_path(text)?;
        if !seen.insert(text.to_string()) {
            return Err(format!("volume archive contains duplicate path {text}"));
        }
        let target = destination.join(text);
        if kind.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| format!("create volume directory {}: {e}", target.display()))?;
            continue;
        }
        if !kind.is_file() {
            return Err(format!("volume archive contains unsupported entry {archive_text}"));
        }
        let declared_size = entry
            .header()
            .size()
            .map_err(|e| format!("read volume size: {e}"))?;
        let archived_mode = entry.header().mode()
            .map_err(|e| format!("read volume mode: {e}"))? as u32 & 0o777;
        total = total
            .checked_add(declared_size)
            .ok_or_else(|| "volume restore size overflow".to_string())?;
        if total > max_bytes {
            return Err(format!("volume archive exceeds configured cap of {max_bytes} bytes"));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create volume parent {}: {e}", parent.display()))?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| format!("create volume file {}: {e}", target.display()))?;
        let copied = io::copy(&mut entry, &mut output)
            .map_err(|e| format!("extract volume file {}: {e}", target.display()))?;
        if copied != declared_size {
            return Err(format!("volume file {text} has a size mismatch"));
        }
        output
            .sync_all()
            .map_err(|e| format!("sync volume file {}: {e}", target.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(archived_mode))
                .map_err(|e| format!("restore volume file mode {}: {e}", target.display()))?;
        }
    }
    Ok(())
}

fn max_volume_bytes() -> Result<u64, String> {
    let megabytes = match std::env::var("SOVEREIGN_DR_MAX_VOLUME_MB") {
        Ok(raw) => raw
            .parse::<u64>()
            .map_err(|e| format!("invalid SOVEREIGN_DR_MAX_VOLUME_MB: {e}"))?,
        Err(_) => DEFAULT_VOLUME_LIMIT_MB,
    };
    if megabytes == 0 || megabytes > 16 * 1024 {
        return Err("SOVEREIGN_DR_MAX_VOLUME_MB must be between 1 and 16384".into());
    }
    megabytes
        .checked_mul(1024 * 1024)
        .ok_or_else(|| "volume limit overflow".into())
}

fn stage_bytes(destination: &Path, bytes: &[u8], private: bool) -> Result<PathBuf, String> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("create {}: {e}", parent.display()))?;
    let stage = parent.join(format!(".sovdr-stage-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&stage)
        .map_err(|e| format!("create stage file {}: {e}", stage.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("write stage file {}: {e}", stage.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync stage file {}: {e}", stage.display()))?;
    if private {
        set_file_mode_0600(&stage)?;
    }
    Ok(stage)
}

fn stage_copy(destination: &Path, source: &Path, private: bool) -> Result<PathBuf, String> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("create {}: {e}", parent.display()))?;
    let stage = parent.join(format!(".sovdr-stage-{}", uuid::Uuid::new_v4()));
    let input = fs::symlink_metadata(source)
        .map_err(|e| format!("stat source {}: {e}", source.display()))?;
    if !input.is_file() || input.file_type().is_symlink() {
        return Err(format!("source {} is not a regular file", source.display()));
    }
    fs::copy(source, &stage)
        .map_err(|e| format!("stage {} to {}: {e}", source.display(), stage.display()))?;
    File::open(&stage)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("sync stage {}: {e}", stage.display()))?;
    if private {
        set_file_mode_0600(&stage)?;
    }
    Ok(stage)
}

fn set_file_mode_0600(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("set mode 0600 on {}: {e}", path.display()))?;
    }
    Ok(())
}

fn make_stage_dir(destination: &Path) -> Result<PathBuf, String> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("create volume parent {}: {e}", parent.display()))?;
    let stage = parent.join(format!(".sovdr-volume-stage-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage).map_err(|e| format!("create staged volume {}: {e}", stage.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("restrict staged volume directory {}: {e}", stage.display()))?;
    }
    Ok(stage)
}

fn sync_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("sync directory {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn install_staged(
    stage: &Path,
    destination: &Path,
    allow_replace: bool,
) -> Result<Option<PathBuf>, String> {
    let stage_metadata = fs::symlink_metadata(stage)
        .map_err(|e| format!("stat staged path {}: {e}", stage.display()))?;
    let mut backup = None;
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!("refusing to replace symlink destination {}", destination.display()));
            }
            if !allow_replace {
                return Err(format!(
                    "destination {} already exists; refusing to overwrite",
                    destination.display()
                ));
            }
            if metadata.is_dir() != stage_metadata.is_dir() || metadata.is_file() != stage_metadata.is_file() {
                return Err(format!("destination {} has a different file type from staged content", destination.display()));
            }
            let old = destination.with_file_name(format!(
                ".sovdr-rollback-{}",
                uuid::Uuid::new_v4()
            ));
            fs::rename(destination, &old).map_err(|e| {
                format!(
                    "move existing destination {} aside: {e}",
                    destination.display()
                )
            })?;
            backup = Some(old);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("inspect destination {}: {error}", destination.display())),
    }
    if let Err(error) = fs::rename(stage, destination) {
        if let Some(old) = &backup {
            let _ = fs::rename(old, destination);
        }
        return Err(format!(
            "install {} to {}: {error}",
            stage.display(),
            destination.display()
        ));
    }
    if let Some(parent) = destination.parent() {
        if let Err(error) = sync_directory(parent) {
            if destination.is_dir() { let _ = fs::remove_dir_all(destination); } else { let _ = fs::remove_file(destination); }
            if let Some(old) = &backup { let _ = fs::rename(old, destination); }
            return Err(format!("sync destination directory {}: {error}", parent.display()));
        }
    }
    Ok(backup)
}

fn install_staged_empty_file(stage: &Path, destination: &Path) -> Result<(), String> {
    let backup = match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() != 0 {
                return Err(format!(
                    "target DB {} changed after preflight; only an absent or empty regular file is acceptable",
                    destination.display()
                ));
            }
            let old = destination.with_file_name(format!(".sovdr-empty-db-{}", uuid::Uuid::new_v4()));
            fs::rename(destination, &old)
                .map_err(|e| format!("move empty target DB aside: {e}"))?;
            Some(old)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("inspect target DB {}: {error}", destination.display())),
    };
    if let Err(error) = fs::hard_link(stage, destination) {
        if let Some(old) = &backup { let _ = fs::rename(old, destination); }
        return Err(format!("install restored DB without clobbering {}: {error}", destination.display()));
    }
    if let Err(error) = fs::remove_file(stage) {
        let _ = fs::remove_file(destination);
        if let Some(old) = &backup { let _ = fs::rename(old, destination); }
        return Err(format!("remove staged DB link {}: {error}", stage.display()));
    }
    if let Some(parent) = destination.parent() {
        if let Err(error) = sync_directory(parent) {
            let _ = fs::remove_file(destination);
            if let Some(old) = &backup { let _ = fs::rename(old, destination); }
            return Err(error);
        }
    }
    if let Some(old) = backup { let _ = fs::remove_file(old); }
    Ok(())
}

fn rollback_installs(installed: &mut Vec<(PathBuf, Option<PathBuf>)>) {
    while let Some((destination, backup)) = installed.pop() {
        if destination.is_dir() {
            let _ = fs::remove_dir_all(&destination);
        } else {
            let _ = fs::remove_file(&destination);
        }
        if let Some(backup) = backup {
            let _ = fs::rename(backup, destination);
        }
    }
}

fn remove_stage(path: &Path) {
    if path.is_dir() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn manifest_digest(manifest: &Manifest) -> Result<String, String> {
    let bytes = serde_json::to_vec(manifest).map_err(|e| format!("serialize manifest: {e}"))?;
    Ok(hex::encode(sha2::Sha256::digest(bytes)))
}

fn map_artifact_kind(kind: MemberKind) -> ArtifactKind {
    match kind {
        MemberKind::State => ArtifactKind::Sqlite,
        MemberKind::Config => ArtifactKind::Config,
        MemberKind::Volume => ArtifactKind::Volume,
        MemberKind::MasterKey | MemberKind::Backup => ArtifactKind::Sov,
    }
}

fn create_volume_members(
    staging: &Path,
    app: &sovereign_core::domain::App,
    mounts: &[sovereign_core::domain::MountSpec],
    max_bytes: u64,
) -> Result<Vec<MemberSource>, String> {
    safe_component(&app.name)?;
    let mut members = Vec::new();
    for (index, mount) in mounts.iter().enumerate() {
        mount
            .validate_source(&app.name)
            .map_err(|e| format!("invalid mount {} for app {}: {e}", index, app.name))?;
        let source = canonical_mount_root(&app.name, &mount.source)?;
        let archive_path = staging.join(format!("volume-{}-{index:04}.tar", app.id));
        archive_volume(&source, &archive_path, max_bytes)
            .map_err(|e| format!("archive volume {} for app {}: {e}", mount.source, app.name))?;
        members.push(MemberSource {
            path: format!("volumes/{}/{index:04}.tar", app.name),
            kind: MemberKind::Volume,
            source: archive_path,
        });
    }
    Ok(members)
}

fn estimate_volume_tree(root: &Path, max_bytes: u64) -> Result<u64, String> {
    fn walk(path: &Path, total: &mut u64, entries: &mut usize, max_bytes: u64) -> Result<(), String> {
        let iterator = fs::read_dir(path)
            .map_err(|e| format!("read volume directory {}: {e}", path.display()))?;
        for item in iterator {
            let item = item.map_err(|e| format!("enumerate volume {}: {e}", path.display()))?;
            *entries += 1;
            if *entries > 100_000 {
                return Err("volume tree exceeds 100000 entries".into());
            }
            let path = item.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat volume entry {}: {e}", path.display()))?;
            if metadata.file_type().is_symlink() {
                return Err(format!("volume contains symlink {}; refusing export", path.display()));
            }
            if metadata.is_dir() {
                walk(&path, total, entries, max_bytes)?;
            } else if metadata.is_file() {
                *total = total.checked_add(metadata.len().saturating_add(512))
                    .ok_or_else(|| "volume archive estimate overflow".to_string())?;
                if *total > max_bytes {
                    return Err(format!("volume {} exceeds configured archive cap of {} bytes", root.display(), max_bytes));
                }
            } else {
                return Err(format!("volume contains unsupported special file {}", path.display()));
            }
        }
        Ok(())
    }
    let mut total = 10 * 1024_u64; // tar end-of-archive blocks and headers
    let mut entries = 0_usize;
    walk(root, &mut total, &mut entries, max_bytes)?;
    if total > max_bytes {
        return Err(format!("volume {} exceeds configured archive cap of {} bytes", root.display(), max_bytes));
    }
    Ok(total)
}

/// Export preview performs all read-only discovery and quiescence checks but
/// never runs VACUUM INTO, creates a temporary file, or publishes an artifact.
pub async fn dry_run_export(cmd: &Cmd, out: &Output) -> Dispatch {
    let DrCmd::Export {
        out: output_path,
        db,
        master_key_path,
        config,
        backup_dir,
        include_config,
        include_backups,
        include_volumes,
        allow_live,
        no_key,
    } = (match cmd {
        Cmd::Dr { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    }) else {
        return Dispatch::Err(AppExit::Generic);
    };

    let db_path = db.clone().unwrap_or_else(connect::default_db_path);
    let key_path = master_key_path.clone().unwrap_or_else(connect::master_key_path);
    let backup_root = backup_dir.clone().unwrap_or_else(connect::default_backup_dir);
    let output_path = output_path.clone().unwrap_or_else(|| {
        let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        PathBuf::from(format!("sovereign-dr-{timestamp}.sovdr"))
    });
    match inspect_restore_destination(&output_path) {
        Ok(Some(_)) => return report_error(out, "dr_output_exists", &format!("refusing to overwrite {}", output_path.display()), AppExit::Usage),
        Err(error) => return report_error(out, "dr_output_unavailable", &error, AppExit::Usage),
        Ok(None) => {}
    }

    let sqlite = match SqliteState::open_existing(&db_path).await {
        Ok(state) => state,
        Err(error) => return report_error(out, "dr_database_unavailable", &error.to_string(), AppExit::Upstream),
    };
    let storage = Arc::new(sqlite.clone()) as Arc<dyn StoragePort>;
    let jobs_port = Arc::new(sqlite) as Arc<dyn JobPort>;
    let jobs = match jobs_port.list_jobs(None, None, JOB_SCAN_LIMIT).await {
        Ok(jobs) if (jobs.len() as i64) < JOB_SCAN_LIMIT => jobs,
        Ok(_) => return report_error(out, "dr_job_scan_truncated", "job scan reached its safety limit", AppExit::Upstream),
        Err(error) => return report_error(out, "dr_job_scan_failed", &error.to_string(), AppExit::Upstream),
    };
    let active_jobs: Vec<String> = jobs.iter()
        .filter(|job| matches!(job.state.as_str(), "queued" | "running" | "awaiting_approval"))
        .map(|job| job.id.to_string())
        .collect();
    let daemon_live = match daemon_probe(config.as_deref()) {
        Ok(live) => live,
        Err(error) => return report_error(out, "dr_live_probe_failed", &error, AppExit::Upstream),
    };
    if (daemon_live || !active_jobs.is_empty()) && !*allow_live {
        return report_error(out, "dr_host_live", &format!("daemon_probe_live={daemon_live}; active_jobs={active_jobs:?}; use --allow-live only after accepting consistency risk"), AppExit::Generic);
    }
    match storage.schema_version().await {
        Ok(Some(version)) if version <= CURRENT_SCHEMA_VERSION => {}
        Ok(Some(version)) => return report_error(out, "schema_too_new", &format!("database schema {version} exceeds supported schema {CURRENT_SCHEMA_VERSION}"), AppExit::Upstream),
        Ok(None) => return report_error(out, "dr_schema_unknown", "database has no migration ledger", AppExit::Upstream),
        Err(error) => return report_error(out, "dr_schema_read_failed", &error.to_string(), AppExit::Upstream),
    }
    let backup_inventory = match storage.list_backups(INVENTORY_SCAN_LIMIT).await {
        Ok(rows) if (rows.len() as u32) < INVENTORY_SCAN_LIMIT => rows,
        Ok(_) => return report_error(out, "dr_backup_scan_truncated", "backup inventory reached its safety limit", AppExit::Upstream),
        Err(error) => return report_error(out, "dr_backup_list_failed", &error.to_string(), AppExit::Upstream),
    };
    if !*include_backups && !backup_inventory.is_empty() {
        return report_error(out, "dr_backup_export_required", "database contains durable backup rows; use --include-backups so a restore does not contain dangling backup references", AppExit::Usage);
    }
    let db_size = match fs::metadata(&db_path) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => return report_error(out, "dr_database_unavailable", "database path is not a regular file", AppExit::Upstream),
        Err(error) => return report_error(out, "dr_database_unavailable", &error.to_string(), AppExit::Upstream),
    };

    let mut members: Vec<(String, u64)> = vec![("state.db (VACUUM estimate)".into(), db_size)];
    if !*no_key {
        let local_passphrase = match read_local_passphrase() {
            Ok(passphrase) => passphrase,
            Err(error) => return report_error(out, "dr_master_key_passphrase_required", &error, AppExit::Usage),
        };
        let secrets = sovereign_secrets_age::AgeSecrets::new(&key_path, local_passphrase);
        match secrets.try_load_existing().await {
            Ok(Some(_)) => members.push(("master.key".into(), 128)),
            Ok(None) => return report_error(out, "dr_master_key_missing", &format!("master key missing at {}; use --no-key only when encrypted secrets may become unrecoverable", key_path.display()), AppExit::Upstream),
            Err(error) => return report_error(out, "dr_master_key_unwrap_failed", &error.to_string(), AppExit::Upstream),
        }
    }
    if *include_config {
        let path = resolve_config_path(config.as_deref());
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() <= 4 * 1024 * 1024 => members.push(("config/sovereign.toml".into(), metadata.len())),
            Ok(_) => return report_error(out, "dr_config_invalid", &format!("config {} must be a regular file no larger than 4 MiB", path.display()), AppExit::Upstream),
            Err(error) => return report_error(out, "dr_config_missing", &error.to_string(), AppExit::Upstream),
        }
    }
    if *include_backups {
        for backup in &backup_inventory {
            let path = FileBackupSink::new(&backup_root).path_for(backup.id);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => members.push((format!("backups/{}.db", backup.id), metadata.len())),
                Ok(_) => return report_error(out, "dr_backup_member_invalid", &format!("backup {} is not a regular file", path.display()), AppExit::Upstream),
                Err(error) => return report_error(out, "dr_backup_member_missing", &format!("backup {} cannot be read: {error}", path.display()), AppExit::Upstream),
            }
        }
    }
    if *include_volumes {
        let max_bytes = match max_volume_bytes() {
            Ok(value) => value,
            Err(error) => return report_error(out, "dr_volume_limit_invalid", &error, AppExit::Usage),
        };
        let apps = match storage.list_apps(None).await {
            Ok(apps) => apps,
            Err(error) => return report_error(out, "dr_inventory_failed", &error.to_string(), AppExit::Upstream),
        };
        for app in apps {
            let config = match storage.get_app_runtime_config(app.id).await {
                Ok(config) => config,
                Err(error) => return report_error(out, "dr_volume_config_failed", &error.to_string(), AppExit::Upstream),
            };
            for (index, mount) in config.mounts.iter().enumerate() {
                if let Err(error) = mount.validate_source(&app.name) {
                    return report_error(out, "dr_volume_config_failed", &error.to_string(), AppExit::Upstream);
                }
                let source = match canonical_mount_root(&app.name, &mount.source) {
                    Ok(path) => path,
                    Err(error) => return report_error(out, "dr_volume_export_failed", &error, AppExit::Upstream),
                };
                let size = match estimate_volume_tree(&source, max_bytes) {
                    Ok(size) => size,
                    Err(error) => return report_error(out, "dr_volume_export_failed", &error, AppExit::Upstream),
                };
                members.push((format!("volumes/{}/{index:04}.tar (estimate)", app.name), size));
            }
        }
    }

    let total = members.iter().fold(0_u64, |sum, (_, size)| sum.saturating_add(*size));
    let mut report = String::from("DR export dry-run: no snapshot or output files created\n");
    use std::fmt::Write as _;
    let _ = writeln!(&mut report, "Output: {}", output_path.display());
    let _ = writeln!(&mut report, "Quiescence: daemon_live={daemon_live}; active_jobs={}", active_jobs.len());
    let _ = writeln!(&mut report, "Estimated uncompressed member bytes: {total}");
    let _ = writeln!(&mut report, "Members:");
    for (name, size) in members {
        let _ = writeln!(&mut report, "  {name:<52} {size:>14} bytes");
    }
    if daemon_live || !active_jobs.is_empty() {
        let _ = writeln!(&mut report, "WARNING: --allow-live requested; the export may not represent one consistent instant.");
        let _ = writeln!(&mut report, "Active jobs: {active_jobs:?}");
    }
    let _ = writeln!(&mut report, "Next: run `sovereign dr export` without --dry-run to create the authenticated bundle.");
    let _ = out.text(&report);
    Dispatch::Ok
}

/// Verify an import plan without creating destination directories or staging
/// files. The SQLite pool is opened only against the already verified bundle
/// member inside the format crate's private temporary directory.
pub async fn dry_run_import(cmd: &Cmd, out: &Output) -> Dispatch {
    let DrCmd::Import {
        file,
        db,
        master_key_path,
        config_root,
        backup_dir,
        volumes_root,
        force_config,
        force_volumes,
    } = (match cmd {
        Cmd::Dr { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    }) else {
        return Dispatch::Err(AppExit::Generic);
    };

    let target_db = db.clone().unwrap_or_else(connect::default_db_path);
    let target_key = master_key_path.clone().unwrap_or_else(connect::master_key_path);
    let target_cfg = config_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/etc/sovereign"))
        .join("sovereign.toml");
    let target_backups = backup_dir.clone().unwrap_or_else(connect::default_backup_dir);
    let target_volumes = volumes_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/opt/sovereign/apps"));

    if let Err(error) = ensure_fresh_db_target(&target_db) {
        return report_error(out, "dr_target_not_fresh", &error, AppExit::Usage);
    }
    if let Err(error) = ensure_restore_destination_absent(&target_key) {
        return report_error(out, "dr_target_key_exists", &error, AppExit::Usage);
    }

    let passphrase = match read_dr_passphrase() {
        Ok(passphrase) => passphrase,
        Err(error) => return report_error(out, "dr_passphrase_required", &error, AppExit::Usage),
    };
    let opened = match open_bundle(file, &passphrase) {
        Ok(opened) => opened,
        Err(error) => {
            let code = match error {
                sovereign_dr::DrError::WrongPassphrase => "dr_wrong_passphrase",
                sovereign_dr::DrError::UnknownSchema(_) => "dr_unknown_schema",
                sovereign_dr::DrError::Tampered(_) => "dr_tampered",
                _ => "dr_bundle_invalid",
            };
            return report_error(out, code, &error.to_string(), AppExit::Upstream);
        }
    };
    let manifest = &opened.manifest;
    if manifest.schema_version > CURRENT_SCHEMA_VERSION {
        return report_error(
            out,
            "schema_too_new",
            &format!("bundle requires schema {}; this binary supports through {}", manifest.schema_version, CURRENT_SCHEMA_VERSION),
            AppExit::Upstream,
        );
    }
    if manifest.schema_version <= 0 || manifest.data_epoch < 0 {
        return report_error(out, "dr_manifest_invalid", "schema_version and data_epoch are invalid", AppExit::Upstream);
    }
    if manifest.key_present != opened.member_path("master.key").is_some() {
        return report_error(out, "dr_manifest_invalid", "master-key presence does not match manifest", AppExit::Upstream);
    }

    let Some(state_path) = opened.member_path("state.db") else {
        return report_error(out, "dr_state_missing", "bundle does not contain state.db", AppExit::Upstream);
    };
    let staged_state = match SqliteState::open_existing(state_path).await {
        Ok(state) => state,
        Err(error) => return report_error(out, "dr_state_database_invalid", &error.to_string(), AppExit::Upstream),
    };
    let storage = Arc::new(staged_state.clone()) as Arc<dyn StoragePort>;
    let schema = match storage.schema_version().await {
        Ok(Some(schema)) => schema,
        Ok(None) => {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_state_database_invalid", "restored DB has no migration ledger", AppExit::Upstream);
        }
        Err(error) => {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_state_database_invalid", &error.to_string(), AppExit::Upstream);
        }
    };
    if schema != manifest.schema_version {
        staged_state.pool().close().await;
        drop(storage);
        return report_error(out, "dr_schema_mismatch", &format!("manifest schema {} does not match DB schema {schema}", manifest.schema_version), AppExit::Upstream);
    }
    let epoch = match storage.get_data_epoch().await {
        Ok(epoch) => epoch,
        Err(error) => {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_epoch_read_failed", &error.to_string(), AppExit::Upstream);
        }
    };
    if epoch != manifest.data_epoch {
        staged_state.pool().close().await;
        drop(storage);
        return report_error(out, "dr_epoch_mismatch", &format!("manifest epoch {} does not match DB epoch {epoch}", manifest.data_epoch), AppExit::Upstream);
    }
    let apps = match storage.list_apps(None).await {
        Ok(apps) => apps,
        Err(error) => {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_inventory_read_failed", &error.to_string(), AppExit::Upstream);
        }
    };
    if apps.len() != manifest.inventory.apps {
        staged_state.pool().close().await;
        drop(storage);
        return report_error(out, "dr_inventory_mismatch", &format!("manifest says {} apps but DB contains {}", manifest.inventory.apps, apps.len()), AppExit::Upstream);
    }
    let backups = match storage.list_backups(INVENTORY_SCAN_LIMIT).await {
        Ok(backups) => backups,
        Err(error) => {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_backup_list_failed", &error.to_string(), AppExit::Upstream);
        }
    };
    if backups.len() as u32 >= INVENTORY_SCAN_LIMIT {
        staged_state.pool().close().await;
        drop(storage);
        return report_error(out, "dr_backup_scan_truncated", "restored backup inventory exceeds safety limit", AppExit::Upstream);
    }
    let backup_members: BTreeSet<String> = manifest.members.iter()
        .filter(|member| matches!(member.kind, MemberKind::Backup))
        .map(|member| member.path.clone())
        .collect();
    let expected_backup_members: BTreeSet<String> = backups.iter()
        .map(|backup| format!("backups/{}.db", backup.id))
        .collect();
    if backup_members != expected_backup_members {
        staged_state.pool().close().await;
        drop(storage);
        return report_error(out, "dr_backup_member_missing", "bundle backup members do not exactly match the restored database backup rows", AppExit::Upstream);
    }
    for backup in &backups {
        let destination = FileBackupSink::new(&target_backups).path_for(backup.id);
        if let Err(error) = ensure_restore_destination_absent(&destination) {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_target_backup_exists", &error, AppExit::Usage);
        }
    }

    let has_volume_members = manifest.members.iter().any(|member| matches!(member.kind, MemberKind::Volume));
    let mut expected_volume_members = BTreeSet::new();
    let mut volume_destinations = Vec::new();
    if has_volume_members {
        for app in &apps {
            if let Err(error) = safe_component(&app.name) {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_volume_target_invalid", &error, AppExit::Upstream);
            }
            let runtime = match storage.get_app_runtime_config(app.id).await {
                Ok(runtime) => runtime,
                Err(error) => {
                    staged_state.pool().close().await;
                    drop(storage);
                    return report_error(out, "dr_volume_config_failed", &error.to_string(), AppExit::Upstream);
                }
            };
            for (index, mount) in runtime.mounts.iter().enumerate() {
                let member = format!("volumes/{}/{index:04}.tar", app.name);
                expected_volume_members.insert(member.clone());
                if opened.member_path(&member).is_none() {
                    staged_state.pool().close().await;
                    drop(storage);
                    return report_error(out, "dr_volume_member_missing", &format!("app {} declares mount {} but bundle member {member} is missing", app.name, mount.source), AppExit::Upstream);
                }
                let destination = target_volumes.join(&app.name).join(format!("dr-volume-{index:04}"));
                match inspect_restore_destination(&destination) {
                    Ok(Some(metadata)) if !*force_volumes => {
                        staged_state.pool().close().await;
                        drop(storage);
                        return report_error(out, "dr_target_volume_exists", &format!("volume destination {} already exists (directory={}, file={}); use --force-volumes only after reviewing it", destination.display(), metadata.is_dir(), metadata.is_file()), AppExit::Usage);
                    }
                    Ok(Some(metadata)) if !metadata.is_dir() => {
                        staged_state.pool().close().await;
                        drop(storage);
                        return report_error(out, "dr_target_volume_invalid", &format!("existing volume destination {} is not a directory", destination.display()), AppExit::Usage);
                    }
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        return report_error(out, "dr_target_volume_invalid", &error, AppExit::Usage);
                    }
                    _ => {}
                }
                volume_destinations.push(destination);
            }
        }
    }
    let actual_volume_members: BTreeSet<String> = manifest.members.iter()
        .filter(|member| matches!(member.kind, MemberKind::Volume))
        .map(|member| member.path.clone())
        .collect();
    if actual_volume_members != expected_volume_members {
        staged_state.pool().close().await;
        drop(storage);
        return report_error(out, "dr_volume_member_mismatch", "bundle volume members do not exactly match the restored database mount inventory", AppExit::Upstream);
    }
    if has_volume_members {
        let limit = match max_volume_bytes() {
            Ok(limit) => limit,
            Err(error) => {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_volume_limit_invalid", &error, AppExit::Usage);
            }
        };
        for member_path in actual_volume_members.iter() {
            let Some(source) = opened.member_path(member_path) else { continue; };
            let validation_root = match tempfile::tempdir() {
                Ok(root) => root,
                Err(error) => {
                    staged_state.pool().close().await;
                    drop(storage);
                    return report_error(out, "dr_volume_validate_failed", &error.to_string(), AppExit::Upstream);
                }
            };
            if let Err(error) = extract_volume_archive(source, validation_root.path(), limit) {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_volume_archive_invalid", &format!("member {member_path} failed validation: {error}"), AppExit::Upstream);
            }
        }
    }
    let config_member = opened.member_path("config/sovereign.toml");
    if config_member.is_some() {
        match inspect_restore_destination(&target_cfg) {
            Ok(Some(_metadata)) if !*force_config => {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_target_config_exists", &format!("configuration destination {} already exists; use --force-config to replace", target_cfg.display()), AppExit::Usage);
            }
            Ok(Some(metadata)) if !metadata.is_file() => {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_target_config_invalid", &format!("configuration destination {} is not a regular file", target_cfg.display()), AppExit::Usage);
            }
            Err(error) => {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_target_config_invalid", &error, AppExit::Usage);
            }
            _ => {}
        }
    }
    if let Some(config_path) = config_member {
        let size = fs::metadata(config_path).map(|metadata| metadata.len()).unwrap_or(u64::MAX);
        if size > 4 * 1024 * 1024 {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_config_too_large", "config member exceeds 4 MiB", AppExit::Upstream);
        }
    }
    if manifest.key_present {
        let bytes = match opened.read_member("master.key") {
            Ok(Some(bytes)) => bytes,
            _ => {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_master_key_missing", "master.key cannot be read", AppExit::Upstream);
            }
        };
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text.trim(),
            Err(error) => {
                staged_state.pool().close().await;
                drop(storage);
                return report_error(out, "dr_master_key_invalid", &error.to_string(), AppExit::Upstream);
            }
        };
        if let Err(error) = text.parse::<age::x25519::Identity>() {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_master_key_invalid", &format!("invalid age identity: {error}"), AppExit::Upstream);
        }
        if let Err(error) = read_local_passphrase() {
            staged_state.pool().close().await;
            drop(storage);
            return report_error(out, "dr_local_passphrase_required", &error, AppExit::Usage);
        }
    }
    staged_state.pool().close().await;
    drop(storage);
    drop(staged_state);

    let backup_count = expected_backup_members.len();
    let volume_count = volume_destinations.len();
    let mut report = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(&mut report, "DR import dry-run: verified; no destination writes performed");
    let _ = writeln!(&mut report, "Target DB: {} (fresh)", target_db.display());
    let _ = writeln!(&mut report, "Target master key: {}", target_key.display());
    let _ = writeln!(&mut report, "Schema: {}; epoch: {}", manifest.schema_version, manifest.data_epoch);
    let _ = writeln!(&mut report, "Apps: {}; backups: {backup_count}; volumes: {volume_count}; config: {}", manifest.inventory.apps, if config_member.is_some() { "included" } else { "omitted" });
    for destination in &volume_destinations {
        let _ = writeln!(&mut report, "  volume -> {}", destination.display());
    }
    let _ = writeln!(&mut report, "Imported jobs will remain durable but will not be automatically resumed.");
    let _ = writeln!(&mut report, "Next: run `sovereign dr import {}` without --dry-run, then review and start the daemon.", file.display());
    let _ = out.text(&report);
    Dispatch::Ok
}

#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let dr_cmd = match cmd {
        Cmd::Dr { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };

    match dr_cmd {
        DrCmd::Export {
            out: out_path_opt,
            db,
            master_key_path,
            config,
            backup_dir,
            include_config,
            include_backups,
            include_volumes,
            allow_live,
            no_key,
        } => {
            let db_path = db.clone().unwrap_or_else(connect::default_db_path);
            let key_path = master_key_path.clone().unwrap_or_else(connect::master_key_path);
            let backups_path = backup_dir.clone().unwrap_or_else(connect::default_backup_dir);
            let final_out = out_path_opt.clone().unwrap_or_else(|| {
                let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                PathBuf::from(format!("sovereign-dr-{ts}.sovdr"))
            });
            if final_out.exists() {
                return report_error(
                    out,
                    "dr_output_exists",
                    &format!("refusing to overwrite {}", final_out.display()),
                    AppExit::Usage,
                );
            }

            let sqlite = match SqliteState::open_existing(&db_path).await {
                Ok(state) => state,
                Err(error) => {
                    return report_error(
                        out,
                        "dr_database_unavailable",
                        &format!("cannot open existing database {}: {error}", db_path.display()),
                        AppExit::Upstream,
                    )
                }
            };
            let storage = Arc::new(sqlite.clone()) as Arc<dyn StoragePort>;
            let jobs_port = Arc::new(sqlite) as Arc<dyn JobPort>;

            let jobs = match jobs_port.list_jobs(None, None, JOB_SCAN_LIMIT).await {
                Ok(jobs) => jobs,
                Err(error) => {
                    return report_error(
                        out,
                        "dr_job_scan_failed",
                        &format!("cannot establish host quiescence: {error}"),
                        AppExit::Upstream,
                    )
                }
            };
            if jobs.len() as i64 >= JOB_SCAN_LIMIT {
                return report_error(
                    out,
                    "dr_job_scan_truncated",
                    "job scan reached its safety limit; refusing to claim the host is quiescent",
                    AppExit::Upstream,
                );
            }
            let live_job_ids: Vec<String> = jobs
                .iter()
                .filter(|job| matches!(job.state.as_str(), "queued" | "running" | "awaiting_approval"))
                .map(|job| job.id.to_string())
                .collect();
            let daemon_live = match daemon_probe(config.as_deref()) {
                Ok(live) => live,
                Err(error) => {
                    return report_error(out, "dr_live_probe_failed", &error, AppExit::Upstream)
                }
            };
            let is_live = daemon_live || !live_job_ids.is_empty();
            if is_live && !*allow_live {
                return report_error(
                    out,
                    "dr_host_live",
                    &format!(
                        "daemon_probe_live={daemon_live}; active_jobs={:?}; stop the daemon and settle jobs, or explicitly pass --allow-live",
                        live_job_ids
                    ),
                    AppExit::Generic,
                );
            }

            let schema_version = match storage.schema_version().await {
                Ok(Some(version)) if version <= CURRENT_SCHEMA_VERSION => version,
                Ok(Some(version)) => {
                    return report_error(
                        out,
                        "schema_too_new",
                        &format!("database schema {version} is newer than this binary supports ({CURRENT_SCHEMA_VERSION})"),
                        AppExit::Upstream,
                    )
                }
                Ok(None) => {
                    return report_error(out, "dr_schema_unknown", "database has no migration ledger", AppExit::Upstream)
                }
                Err(error) => {
                    return report_error(out, "dr_schema_read_failed", &error.to_string(), AppExit::Upstream)
                }
            };
            let data_epoch = match storage.get_data_epoch().await {
                Ok(epoch) if epoch >= 0 => epoch,
                Ok(epoch) => return report_error(out, "dr_epoch_invalid", &format!("invalid data epoch {epoch}"), AppExit::Upstream),
                Err(error) => return report_error(out, "dr_epoch_read_failed", &error.to_string(), AppExit::Upstream),
            };
            let apps = match storage.list_apps(None).await {
                Ok(apps) => apps,
                Err(error) => return report_error(out, "dr_inventory_failed", &error.to_string(), AppExit::Upstream),
            };
            let servers = match storage.list_servers().await {
                Ok(servers) => servers,
                Err(error) => return report_error(out, "dr_inventory_failed", &error.to_string(), AppExit::Upstream),
            };
            let mut domain_count = 0_usize;
            for app in &apps {
                match storage.list_domains(app.id).await {
                    Ok(domains) => domain_count += domains.len(),
                    Err(error) => return report_error(out, "dr_inventory_failed", &error.to_string(), AppExit::Upstream),
                }
            }
            let backup_inventory = match storage.list_backups(INVENTORY_SCAN_LIMIT).await {
                Ok(rows) if (rows.len() as u32) < INVENTORY_SCAN_LIMIT => rows,
                Ok(_) => return report_error(out, "dr_backup_scan_truncated", "backup inventory reached its safety limit", AppExit::Upstream),
                Err(error) => return report_error(out, "dr_backup_list_failed", &error.to_string(), AppExit::Upstream),
            };
            if !*include_backups && !backup_inventory.is_empty() {
                return report_error(out, "dr_backup_export_required", "database contains durable backup rows; use --include-backups so a restore does not contain dangling backup references", AppExit::Usage);
            }

            let temp_root = match tempfile::Builder::new().prefix("sovereign-dr-export-").tempdir() {
                Ok(dir) => dir,
                Err(error) => return report_error(out, "dr_staging_failed", &error.to_string(), AppExit::Upstream),
            };
            let snapshot_path = temp_root.path().join("state.db");
            if let Err(error) = storage.vacuum_into(&snapshot_path).await {
                return report_error(out, "dr_snapshot_failed", &error.to_string(), AppExit::Upstream);
            }
            let mut members = vec![MemberSource {
                path: "state.db".into(),
                kind: MemberKind::State,
                source: snapshot_path,
            }];

            if !*no_key {
                let local_passphrase = match read_local_passphrase() {
                    Ok(passphrase) => passphrase,
                    Err(error) => return report_error(out, "dr_master_key_passphrase_required", &error, AppExit::Usage),
                };
                let secrets = sovereign_secrets_age::AgeSecrets::new(&key_path, local_passphrase);
                let identity = match secrets.try_load_existing().await {
                    Ok(Some(identity)) => identity,
                    Ok(None) => return report_error(out, "dr_master_key_missing", &format!("master key not found at {}; use --no-key only when loss of encrypted secrets is intentional", key_path.display()), AppExit::Upstream),
                    Err(error) => return report_error(out, "dr_master_key_unwrap_failed", &error.to_string(), AppExit::Upstream),
                };
                let encoded = identity.to_string();
                let key_bytes = format!("{}\n", encoded.expose_secret()).into_bytes();
                let key_stage = match stage_bytes(&temp_root.path().join("master.key"), &key_bytes, true) {
                    Ok(path) => path,
                    Err(error) => return report_error(out, "dr_master_key_stage_failed", &error, AppExit::Upstream),
                };
                members.push(MemberSource { path: "master.key".into(), kind: MemberKind::MasterKey, source: key_stage });
            }

            if *include_config {
                let config_path = resolve_config_path(config.as_deref());
                if !config_path.is_file() {
                    return report_error(out, "dr_config_missing", &format!("requested config file {} does not exist", config_path.display()), AppExit::Upstream);
                }
                members.push(MemberSource { path: "config/sovereign.toml".into(), kind: MemberKind::Config, source: config_path });
            }

            if *include_backups {
                let sink = FileBackupSink::new(&backups_path);
                for backup in &backup_inventory {
                    let source = sink.path_for(backup.id);
                    if !source.is_file() {
                        return report_error(out, "dr_backup_member_missing", &format!("backup row {} has no sink object at {}; refusing an incomplete bundle", backup.id, source.display()), AppExit::Upstream);
                    }
                    members.push(MemberSource {
                        path: format!("backups/{}.db", backup.id),
                        kind: MemberKind::Backup,
                        source,
                    });
                }
            }

            if *include_volumes {
                let max_bytes = match max_volume_bytes() {
                    Ok(value) => value,
                    Err(error) => return report_error(out, "dr_volume_limit_invalid", &error, AppExit::Usage),
                };
                for app in &apps {
                    let runtime_config = match storage.get_app_runtime_config(app.id).await {
                        Ok(config) => config,
                        Err(error) => return report_error(out, "dr_volume_config_failed", &error.to_string(), AppExit::Upstream),
                    };
                    let volume_members = match create_volume_members(temp_root.path(), app, &runtime_config.mounts, max_bytes) {
                        Ok(members) => members,
                        Err(error) => return report_error(out, "dr_volume_export_failed", &error, AppExit::Upstream),
                    };
                    members.extend(volume_members);
                }
            }

            let member_paths: Vec<PathBuf> = members.iter().map(|member| member.source.clone()).collect();
            if let Err(error) = estimate_and_check_free_space(&final_out, &member_paths) {
                return report_error(out, "disk_full", &error, AppExit::Upstream);
            }
            let dr_passphrase = match read_dr_passphrase() {
                Ok(passphrase) => passphrase,
                Err(error) => return report_error(out, "dr_passphrase_required", &error, AppExit::Usage),
            };
            let manifest = match write_bundle_from_files(
                &final_out,
                &dr_passphrase,
                SourceInfo {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    protocol: sovereign_core::domain::PROTOCOL_VERSION,
                    target: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
                },
                schema_version,
                data_epoch,
                is_live,
                sovereign_dr::Inventory {
                    apps: apps.len(),
                    domains: domain_count,
                    servers: servers.len(),
                    jobs: jobs.len(),
                },
                {
                    let mut notes = Vec::new();
                    if is_live {
                        notes.push(format!("live export; daemon_probe_live={daemon_live}; active_jobs={}", live_job_ids.join(",")));
                        notes.push("application volumes may be changing during this live export".into());
                    }
                    if *no_key {
                        notes.push("master key intentionally omitted; encrypted secrets cannot be decrypted on the restored host".into());
                    }
                    if !*include_backups {
                        notes.push("sink backup snapshots were not included".into());
                    }
                    if !*include_volumes {
                        notes.push("application volumes were not included".into());
                    }
                    notes
                },
                members.clone(),
            ) {
                Ok(manifest) => manifest,
                Err(error) => return report_error(out, "dr_bundle_write_failed", &error.to_string(), AppExit::Upstream),
            };

            let set_id = BackupSetId::generate();
            let created_at = Timestamp::now();
            let manifest_json = match serde_json::to_string(&manifest) {
                Ok(value) => value,
                Err(error) => {
                    let _ = fs::remove_file(&final_out);
                    return report_error(out, "dr_manifest_serialize_failed", &error.to_string(), AppExit::Upstream);
                }
            };
            let artifacts = manifest
                .members
                .iter()
                .map(|member| BackupArtifact {
                    id: BackupArtifactId::generate(),
                    set_id,
                    kind: map_artifact_kind(member.kind),
                    target: member.path.clone(),
                    sink_key: format!("{}#{}", final_out.display(), member.path),
                    sha256: member.sha256.clone(),
                    size_bytes: member.size.min(i64::MAX as u64) as i64,
                    created_at,
                })
                .collect();
            let backup_set = BackupSet {
                id: set_id,
                scope: BackupScope::Dr,
                app_id: None,
                data_epoch,
                state: BackupSetState::Complete,
                manifest_json,
                created_at,
                completed_at: Some(created_at),
                verified_at: None,
            };
            if let Err(error) = storage.create_backup_set(backup_set, artifacts, "operator").await {
                let _ = fs::remove_file(&final_out);
                return report_error(out, "dr_backup_set_record_failed", &format!("bundle was created but its durable backup_set record failed; bundle removed: {error}"), AppExit::Upstream);
            }
            if let Err(error) = storage.append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: "operator".into(),
                kind: kind::BACKUP_CREATE,
                target: Some(format!("dr_bundle:{}", final_out.display())),
                payload: serde_json::json!({
                    "kind": "dr",
                    "path": final_out.display().to_string(),
                    "backup_set_id": set_id.to_string(),
                    "members": manifest.members.len(),
                    "live": is_live,
                    "active_job_ids": live_job_ids,
                    "key_present": manifest.key_present,
                }),
                policy_decision: Some(serde_json::Value::String("allowed".into())),
            }).await {
                return report_error(out, "dr_audit_write_failed", &format!("bundle and backup_set exist, but the detailed audit event could not be written: {error}"), AppExit::Upstream);
            }
            let _ = out.text(&format!(
                "Disaster recovery bundle exported to {} ({} members, schema {}, epoch {}, master_key={})",
                final_out.display(), manifest.members.len(), manifest.schema_version, manifest.data_epoch, manifest.key_present
            ));
            if is_live {
                let _ = out.text("WARNING: this bundle was exported from a live host; application volumes may not represent one instant in time.");
            }
            Dispatch::Ok
        }

        DrCmd::Inspect { file } => {
            let passphrase = match read_dr_passphrase() {
                Ok(passphrase) => passphrase,
                Err(error) => return report_error(out, "dr_passphrase_required", &error, AppExit::Usage),
            };
            let opened = match open_bundle(file, &passphrase) {
                Ok(opened) => opened,
                Err(error) => {
                    let code = match error {
                        sovereign_dr::DrError::WrongPassphrase => "dr_wrong_passphrase",
                        sovereign_dr::DrError::UnknownSchema(_) => "dr_unknown_schema",
                        sovereign_dr::DrError::Tampered(_) => "dr_tampered",
                        _ => "dr_bundle_invalid",
                    };
                    return report_error(out, code, &error.to_string(), AppExit::Upstream);
                }
            };
            let manifest = &opened.manifest;
            let mut report = String::new();
            use std::fmt::Write as _;
            let _ = writeln!(&mut report, "Schema: {}", manifest.schema);
            let _ = writeln!(&mut report, "Created: {}", manifest.created_at);
            let _ = writeln!(&mut report, "Source: {} (protocol {}, target {})", manifest.source.version, manifest.source.protocol, manifest.source.target);
            let _ = writeln!(&mut report, "Schema version: {} (this binary supports through {})", manifest.schema_version, CURRENT_SCHEMA_VERSION);
            let _ = writeln!(&mut report, "Data epoch: {}", manifest.data_epoch);
            let _ = writeln!(&mut report, "Live host: {}", manifest.live);
            let _ = writeln!(&mut report, "Master key included: {}", manifest.key_present);
            let _ = writeln!(&mut report, "Inventory: {} apps, {} domains, {} servers, {} jobs", manifest.inventory.apps, manifest.inventory.domains, manifest.inventory.servers, manifest.inventory.jobs);
            let _ = writeln!(&mut report, "\nMembers:");
            for member in &manifest.members {
                let _ = writeln!(&mut report, "  {:<36} {:<10} {:>12} bytes  sha256:{}", member.path, format!("{:?}", member.kind), member.size, member.sha256);
            }
            if !manifest.notes.is_empty() {
                let _ = writeln!(&mut report, "\nNotes:");
                for note in &manifest.notes {
                    let _ = writeln!(&mut report, "  - {note}");
                }
            }
            let _ = out.text(&report);
            Dispatch::Ok
        }

        DrCmd::Import {
            file,
            db,
            master_key_path,
            config_root,
            backup_dir,
            volumes_root,
            force_config,
            force_volumes,
        } => {
            let target_db = db.clone().unwrap_or_else(connect::default_db_path);
            let target_key = master_key_path.clone().unwrap_or_else(connect::master_key_path);
            let target_cfg = config_root
                .clone()
                .unwrap_or_else(|| PathBuf::from("/etc/sovereign"))
                .join("sovereign.toml");
            let target_backups = backup_dir.clone().unwrap_or_else(connect::default_backup_dir);
            let target_volumes = volumes_root.clone().unwrap_or_else(|| PathBuf::from("/opt/sovereign/apps"));

            if let Err(error) = ensure_fresh_db_target(&target_db) {
                return report_error(out, "dr_target_not_fresh", &error, AppExit::Usage);
            }
            if let Err(error) = ensure_restore_destination_absent(&target_key) {
                return report_error(out, "dr_target_key_exists", &error, AppExit::Usage);
            }

            let dr_passphrase = match read_dr_passphrase() {
                Ok(passphrase) => passphrase,
                Err(error) => return report_error(out, "dr_passphrase_required", &error, AppExit::Usage),
            };
            let opened = match open_bundle(file, &dr_passphrase) {
                Ok(opened) => opened,
                Err(error) => {
                    let code = match error {
                        sovereign_dr::DrError::WrongPassphrase => "dr_wrong_passphrase",
                        sovereign_dr::DrError::UnknownSchema(_) => "dr_unknown_schema",
                        sovereign_dr::DrError::Tampered(_) => "dr_tampered",
                        _ => "dr_bundle_invalid",
                    };
                    return report_error(out, code, &error.to_string(), AppExit::Upstream);
                }
            };
            let manifest = &opened.manifest;
            if manifest.schema_version > CURRENT_SCHEMA_VERSION {
                return report_error(out, "schema_too_new", &format!("bundle requires schema {}; this binary supports through {}", manifest.schema_version, CURRENT_SCHEMA_VERSION), AppExit::Upstream);
            }
            if manifest.schema_version <= 0 || manifest.data_epoch < 0 {
                return report_error(out, "dr_manifest_invalid", "schema_version and data_epoch are invalid", AppExit::Upstream);
            }
            if manifest.key_present != opened.member_path("master.key").is_some() {
                return report_error(out, "dr_manifest_invalid", "master-key presence does not match manifest", AppExit::Upstream);
            }
            // Read and validate the verified member in the bundle's private
            // scratch directory first. Do not create the destination parent or
            // any staging file until all target conflicts have been checked.
            let staged_db = target_db.with_file_name(format!(".sovdr-db-stage-{}", uuid::Uuid::new_v4()));
            let Some(state_member_path) = opened.member_path("state.db") else {
                return report_error(out, "dr_state_missing", "bundle does not contain state.db", AppExit::Upstream);
            };
            let staged_state = match SqliteState::open_existing(state_member_path).await {
                Ok(state) => state,
                Err(error) => {
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_state_database_invalid", &error.to_string(), AppExit::Upstream);
                }
            };
            let storage = Arc::new(staged_state.clone()) as Arc<dyn StoragePort>;
            let actual_schema = match storage.schema_version().await {
                Ok(Some(version)) => version,
                Ok(None) => {
                    drop(staged_state);
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_state_database_invalid", "restored DB has no migration ledger", AppExit::Upstream);
                }
                Err(error) => {
                    drop(staged_state);
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_state_database_invalid", &error.to_string(), AppExit::Upstream);
                }
            };
            if actual_schema != manifest.schema_version {
                drop(staged_state);
                let _ = fs::remove_file(&staged_db);
                return report_error(out, "dr_schema_mismatch", &format!("manifest schema {} does not match DB schema {actual_schema}", manifest.schema_version), AppExit::Upstream);
            }
            let actual_epoch = match storage.get_data_epoch().await {
                Ok(epoch) => epoch,
                Err(error) => {
                    drop(staged_state);
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_epoch_read_failed", &error.to_string(), AppExit::Upstream);
                }
            };
            if actual_epoch != manifest.data_epoch {
                drop(staged_state);
                let _ = fs::remove_file(&staged_db);
                return report_error(out, "dr_epoch_mismatch", &format!("manifest epoch {} does not match DB epoch {actual_epoch}", manifest.data_epoch), AppExit::Upstream);
            }

            let actual_apps = match storage.list_apps(None).await {
                Ok(apps) => apps,
                Err(error) => {
                    drop(staged_state);
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_inventory_read_failed", &error.to_string(), AppExit::Upstream);
                }
            };
            if actual_apps.len() != manifest.inventory.apps {
                drop(staged_state);
                let _ = fs::remove_file(&staged_db);
                return report_error(out, "dr_inventory_mismatch", &format!("manifest says {} apps but DB contains {}", manifest.inventory.apps, actual_apps.len()), AppExit::Upstream);
            }

            // Backup rows are references to durable sink files. Import refuses
            // if even one row has no corresponding authenticated bundle member.
            let backup_rows = match storage.list_backups(INVENTORY_SCAN_LIMIT).await {
                Ok(rows) => rows,
                Err(error) => {
                    drop(staged_state);
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_backup_list_failed", &error.to_string(), AppExit::Upstream);
                }
            };
            if backup_rows.len() as u32 >= INVENTORY_SCAN_LIMIT {
                staged_state.pool().close().await;
                drop(storage);
                drop(staged_state);
                let _ = fs::remove_file(&staged_db);
                return report_error(out, "dr_backup_scan_truncated", "restored DB backup inventory exceeded safety limit", AppExit::Upstream);
            }

            // Complete destination/member preflight before creating any
            // destination directories or staged files. This makes conflict
            // refusals side-effect free, including config and volume targets.
            let expected_backup_members: BTreeSet<String> = backup_rows.iter()
                .map(|backup| format!("backups/{}.db", backup.id))
                .collect();
            let actual_backup_members: BTreeSet<String> = manifest.members.iter()
                .filter(|member| matches!(member.kind, MemberKind::Backup))
                .map(|member| member.path.clone())
                .collect();
            if expected_backup_members != actual_backup_members {
                staged_state.pool().close().await;
                drop(storage);
                drop(staged_state);
                let _ = fs::remove_file(&staged_db);
                return report_error(out, "dr_backup_member_mismatch", "bundle backup members do not exactly match backup rows in state.db", AppExit::Upstream);
            }
            let backup_sink = FileBackupSink::new(&target_backups);
            for backup in &backup_rows {
                let destination = backup_sink.path_for(backup.id);
                if let Err(error) = ensure_restore_destination_absent(&destination) {
                    staged_state.pool().close().await;
                    drop(storage);
                    drop(staged_state);
                    let _ = fs::remove_file(&staged_db);
                    return report_error(out, "dr_target_backup_exists", &error, AppExit::Usage);
                }
            }
            if opened.member_path("config/sovereign.toml").is_some() {
                match inspect_restore_destination(&target_cfg) {
                    Ok(Some(_metadata)) if !*force_config => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        let _ = fs::remove_file(&staged_db);
                        return report_error(out, "dr_target_config_exists", &format!("configuration destination {} already exists; use --force-config to replace", target_cfg.display()), AppExit::Usage);
                    }
                    Ok(Some(metadata)) if !metadata.is_file() => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        let _ = fs::remove_file(&staged_db);
                        return report_error(out, "dr_target_config_invalid", &format!("configuration destination {} is not a regular file", target_cfg.display()), AppExit::Usage);
                    }
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        let _ = fs::remove_file(&staged_db);
                        return report_error(out, "dr_target_config_invalid", &error, AppExit::Usage);
                    }
                    _ => {}
                }
            }
            let has_volume_members = manifest.members.iter().any(|member| matches!(member.kind, MemberKind::Volume));
            let mut expected_volume_members = BTreeSet::new();
            if has_volume_members {
                for app in &actual_apps {
                    if let Err(error) = safe_component(&app.name) {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        let _ = fs::remove_file(&staged_db);
                        return report_error(out, "dr_volume_target_invalid", &error, AppExit::Upstream);
                    }
                    let runtime_config = match storage.get_app_runtime_config(app.id).await {
                        Ok(config) => config,
                        Err(error) => {
                            staged_state.pool().close().await;
                            drop(storage);
                            drop(staged_state);
                            let _ = fs::remove_file(&staged_db);
                            return report_error(out, "dr_volume_config_failed", &error.to_string(), AppExit::Upstream);
                        }
                    };
                    for (index, mount) in runtime_config.mounts.iter().enumerate() {
                        let member_path = format!("volumes/{}/{index:04}.tar", app.name);
                        expected_volume_members.insert(member_path.clone());
                        if opened.member_path(&member_path).is_none() {
                            staged_state.pool().close().await;
                            drop(storage);
                            drop(staged_state);
                            let _ = fs::remove_file(&staged_db);
                            return report_error(out, "dr_volume_member_missing", &format!("app {} declares mount {} but bundle member {} is missing", app.name, mount.source, member_path), AppExit::Upstream);
                        }
                        let destination = target_volumes.join(&app.name).join(format!("dr-volume-{index:04}"));
                        match inspect_restore_destination(&destination) {
                            Ok(Some(_metadata)) if !*force_volumes => {
                                staged_state.pool().close().await;
                                drop(storage);
                                drop(staged_state);
                                let _ = fs::remove_file(&staged_db);
                                return report_error(out, "dr_target_volume_exists", &format!("volume destination {} already exists; use --force-volumes only after reviewing it", destination.display()), AppExit::Usage);
                            }
                            Ok(Some(metadata)) if !metadata.is_dir() => {
                                staged_state.pool().close().await;
                                drop(storage);
                                drop(staged_state);
                                let _ = fs::remove_file(&staged_db);
                                return report_error(out, "dr_target_volume_invalid", &format!("volume destination {} is not a directory", destination.display()), AppExit::Usage);
                            }
                            Err(error) => {
                                staged_state.pool().close().await;
                                drop(storage);
                                drop(staged_state);
                                let _ = fs::remove_file(&staged_db);
                                return report_error(out, "dr_target_volume_invalid", &error, AppExit::Usage);
                            }
                            _ => {}
                        }
                    }
                }
            }
            let actual_volume_members: BTreeSet<String> = manifest.members.iter()
                .filter(|member| matches!(member.kind, MemberKind::Volume))
                .map(|member| member.path.clone())
                .collect();
            if expected_volume_members != actual_volume_members {
                staged_state.pool().close().await;
                drop(storage);
                drop(staged_state);
                let _ = fs::remove_file(&staged_db);
                return report_error(out, "dr_volume_member_mismatch", "bundle volume members do not exactly match the restored database mount inventory", AppExit::Upstream);
            }

            // Validate the portable identity and obtain the destination-local
            // wrapping passphrase before creating any staged target files.
            let imported_key: Option<(age::secrecy::SecretString, SecretString)> = if manifest.key_present {
                let raw_key = match opened.read_member("master.key") {
                    Ok(Some(bytes)) => bytes,
                    _ => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        return report_error(out, "dr_master_key_missing", "manifest declares master.key but member is absent or unreadable", AppExit::Upstream);
                    }
                };
                let raw_text = match std::str::from_utf8(&raw_key) {
                    Ok(text) => text.trim(),
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        return report_error(out, "dr_master_key_invalid", &error.to_string(), AppExit::Upstream);
                    }
                };
                let identity: age::x25519::Identity = match raw_text.parse() {
                    Ok(identity) => identity,
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        return report_error(out, "dr_master_key_invalid", &format!("invalid age identity: {error}"), AppExit::Upstream);
                    }
                };
                let local_passphrase = match read_local_passphrase() {
                    Ok(passphrase) => passphrase,
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        return report_error(out, "dr_local_passphrase_required", &error, AppExit::Usage);
                    }
                };
                Some((identity.to_string(), local_passphrase))
            } else {
                None
            };
            let volume_limit = match max_volume_bytes() {
                Ok(limit) => limit,
                Err(error) => {
                    staged_state.pool().close().await;
                    drop(storage);
                    drop(staged_state);
                    return report_error(out, "dr_volume_limit_invalid", &error, AppExit::Usage);
                }
            };
            if let Some(config_member) = opened.member_path("config/sovereign.toml") {
                let config_size = fs::metadata(config_member).map(|metadata| metadata.len()).unwrap_or(u64::MAX);
                if config_size > 4 * 1024 * 1024 {
                    staged_state.pool().close().await;
                    drop(storage);
                    drop(staged_state);
                    return report_error(out, "dr_config_too_large", "config member exceeds 4 MiB", AppExit::Upstream);
                }
            }

            // No destination writes occur above this line. Now create a
            // same-filesystem staging database and reopen that copy for the
            // runtime-config update and first-restore audit.
            staged_state.pool().close().await;
            drop(storage);
            drop(staged_state);
            if let Some(parent) = target_db.parent() {
                if let Err(error) = fs::create_dir_all(parent) {
                    return report_error(out, "dr_target_unavailable", &error.to_string(), AppExit::Upstream);
                }
            }
            if let Err(error) = opened.extract_member_to_file("state.db", &staged_db) {
                return report_error(out, "dr_state_extract_failed", &error.to_string(), AppExit::Upstream);
            }
            let staged_state = match SqliteState::open_existing(&staged_db).await {
                Ok(state) => state,
                Err(error) => {
                    remove_stage(&staged_db);
                    return report_error(out, "dr_state_database_invalid", &error.to_string(), AppExit::Upstream);
                }
            };
            let storage = Arc::new(staged_state.clone()) as Arc<dyn StoragePort>;
            let mut staged_paths: Vec<PathBuf> = vec![staged_db.clone()];
            let mut install_plans: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
            for backup in backup_rows {
                let member_path = format!("backups/{}.db", backup.id);
                let Some(source) = opened.member_path(&member_path) else {
                    drop(staged_state);
                    for path in &staged_paths { remove_stage(path); }
                    return report_error(out, "dr_backup_member_missing", &format!("restored backup row {} has no authenticated member {}; export with --include-backups", backup.id, member_path), AppExit::Upstream);
                };
                let destination = backup_sink.path_for(backup.id);
                if destination.exists() {
                    drop(staged_state);
                    for path in &staged_paths { remove_stage(path); }
                    return report_error(out, "dr_target_backup_exists", &format!("backup destination {} already exists", destination.display()), AppExit::Usage);
                }
                match stage_copy(&destination, source, false) {
                    Ok(stage) => {
                        staged_paths.push(stage.clone());
                        install_plans.push((stage, destination, false));
                    }
                    Err(error) => {
                        drop(staged_state);
                        for path in &staged_paths { remove_stage(path); }
                        return report_error(out, "dr_backup_stage_failed", &error, AppExit::Upstream);
                    }
                }
            }

            // Re-wrap the prevalidated source identity under the destination
            // host's local passphrase. The DR passphrase is never persisted.
            if let Some((identity_plaintext, local_passphrase)) = imported_key {
                let wrapped = match sovereign_secrets_age::wrapped::wrap(&local_passphrase, identity_plaintext.expose_secret()) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        for path in &staged_paths { remove_stage(path); }
                        return report_error(out, "dr_master_key_wrap_failed", &error.to_string(), AppExit::Upstream);
                    }
                };
                match stage_bytes(&target_key, &wrapped, true) {
                    Ok(stage) => {
                        staged_paths.push(stage.clone());
                        install_plans.push((stage, target_key.clone(), false));
                    }
                    Err(error) => {
                        staged_state.pool().close().await;
                        drop(storage);
                        drop(staged_state);
                        for path in &staged_paths { remove_stage(path); }
                        return report_error(out, "dr_master_key_stage_failed", &error, AppExit::Upstream);
                    }
                }
            }

            // Optional config member. Existing configuration is only replaced
            // when --force-config is explicit; a rollback copy is retained
            // until the database is committed.
            if let Some(source) = opened.member_path("config/sovereign.toml") {
                match stage_copy(&target_cfg, source, false) {
                    Ok(stage) => {
                        staged_paths.push(stage.clone());
                        install_plans.push((stage, target_cfg.clone(), *force_config));
                    }
                    Err(error) => {
                        drop(staged_state);
                        for path in &staged_paths { remove_stage(path); }
                        return report_error(out, "dr_config_stage_failed", &error, AppExit::Upstream);
                    }
                }
            }

            // Optional volumes: every declared mount must have exactly one
            // matching member. Paths are redirected to the selected restore
            // root and the staged DB is updated before it is published.
            let has_volume_members = manifest.members.iter().any(|member| matches!(member.kind, MemberKind::Volume));
            let mut restored_volume_count = 0_usize;
            if has_volume_members {
                for app in &actual_apps {
                    if let Err(error) = safe_component(&app.name) {
                        drop(staged_state);
                        for path in &staged_paths { remove_stage(path); }
                        return report_error(out, "dr_volume_target_invalid", &error, AppExit::Upstream);
                    }
                    let mut runtime_config = match storage.get_app_runtime_config(app.id).await {
                        Ok(config) => config,
                        Err(error) => {
                            drop(staged_state);
                            for path in &staged_paths { remove_stage(path); }
                            return report_error(out, "dr_volume_config_failed", &error.to_string(), AppExit::Upstream);
                        }
                    };
                    for (index, mount) in runtime_config.mounts.iter_mut().enumerate() {
                        let member_path = format!("volumes/{}/{index:04}.tar", app.name);
                        let Some(source) = opened.member_path(&member_path) else {
                            drop(staged_state);
                            for path in &staged_paths { remove_stage(path); }
                            return report_error(out, "dr_volume_member_missing", &format!("app {} declares mount {} but bundle member {} is missing", app.name, mount.source, member_path), AppExit::Upstream);
                        };
                        let destination = target_volumes.join(&app.name).join(format!("dr-volume-{index:04}"));
                        let stage = match make_stage_dir(&destination) {
                            Ok(stage) => stage,
                            Err(error) => {
                                drop(staged_state);
                                for path in &staged_paths { remove_stage(path); }
                                return report_error(out, "dr_volume_stage_failed", &error, AppExit::Upstream);
                            }
                        };
                        if let Err(error) = extract_volume_archive(source, &stage, volume_limit) {
                            drop(staged_state);
                            remove_stage(&stage);
                            for path in &staged_paths { remove_stage(path); }
                            return report_error(out, "dr_volume_extract_failed", &error, AppExit::Upstream);
                        }
                        staged_paths.push(stage.clone());
                        install_plans.push((stage.clone(), destination.clone(), *force_volumes));
                        mount.source = destination.to_string_lossy().to_string();
                        restored_volume_count += 1;
                    }
                    if let Err(error) = storage.set_app_runtime_config(app.id, &runtime_config).await {
                        drop(staged_state);
                        for path in &staged_paths { remove_stage(path); }
                        return report_error(out, "dr_volume_config_update_failed", &error.to_string(), AppExit::Upstream);
                    }
                }
            }

            // A post-hoc restore audit is written into the staged database.
            let digest = match manifest_digest(manifest) {
                Ok(digest) => digest,
                Err(error) => {
                    drop(staged_state);
                    for path in &staged_paths { remove_stage(path); }
                    return report_error(out, "dr_manifest_digest_failed", &error, AppExit::Upstream);
                }
            };
            if let Err(error) = storage.append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: "system".into(),
                kind: kind::BACKUP_RESTORE,
                target: Some(format!("dr_bundle:{digest}")),
                payload: serde_json::json!({
                    "kind": "dr",
                    "source_manifest_sha256": digest,
                    "source_schema_version": manifest.schema_version,
                    "data_epoch": manifest.data_epoch,
                    "master_key_restored": manifest.key_present,
                    "volumes_restored": restored_volume_count,
                    "jobs_resumed": false,
                }),
                policy_decision: Some(serde_json::Value::String("allowed".into())),
            }).await {
                drop(staged_state);
                for path in &staged_paths { remove_stage(path); }
                return report_error(out, "dr_restore_audit_failed", &error.to_string(), AppExit::Upstream);
            }
            // Close the SQLx pool explicitly so WAL/checkpoint state is flushed
            // and no connection keeps the staged DB open across the atomic rename.
            staged_state.pool().close().await;
            drop(storage);
            drop(staged_state);

            // Install all external members first and the DB last. The DB is the
            // commit marker. If any rename fails, already-installed members
            // are rolled back and previous forced destinations are restored.
            let mut installed: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
            for (stage, destination, force) in &install_plans {
                match install_staged(stage, destination, *force) {
                    Ok(backup) => installed.push((destination.clone(), backup)),
                    Err(error) => {
                        rollback_installs(&mut installed);
                        for (remaining_stage, _, _) in &install_plans { remove_stage(remaining_stage); }
                        remove_stage(&staged_db);
                        return report_error(out, "dr_import_commit_failed", &error, AppExit::Upstream);
                    }
                }
            }
            if let Err(error) = install_staged_empty_file(&staged_db, &target_db) {
                rollback_installs(&mut installed);
                for (remaining_stage, _, _) in &install_plans { remove_stage(remaining_stage); }
                remove_stage(&staged_db);
                return report_error(out, "dr_import_commit_failed", &error, AppExit::Upstream);
            }
            for (_, backup) in installed {
                if let Some(backup) = backup {
                    remove_stage(&backup);
                }
            }
            if let Some(parent) = target_db.parent() {
                #[cfg(unix)]
                if let Ok(dir) = File::open(parent) { let _ = dir.sync_all(); }
            }

            let _ = out.text(&format!(
                "Disaster recovery bundle imported into {}. Apps restored: {}. Master key: {}. Volumes restored: {}. Imported jobs were not automatically resumed.",
                target_db.display(), manifest.inventory.apps, manifest.key_present, restored_volume_count
            ));
            let _ = out.text("Next: review the config and external DNS/certificates, start the daemon, run `sovereign doctor --level basic`, reconcile routes, and verify every app health endpoint.");
            Dispatch::Ok
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_archive_roundtrips_nested_directories() {
        let source = tempfile::tempdir().expect("source tempdir");
        fs::create_dir_all(source.path().join("nested/deeper")).expect("nested dirs");
        fs::write(source.path().join("nested/deeper/payload.txt"), b"volume-data")
            .expect("source payload");

        let archive_dir = tempfile::tempdir().expect("archive tempdir");
        let archive_path = archive_dir.path().join("volume.tar");
        archive_volume(source.path(), &archive_path, 1024 * 1024).expect("archive volume");

        let destination = tempfile::tempdir().expect("destination tempdir");
        extract_volume_archive(&archive_path, destination.path(), 1024 * 1024)
            .expect("restore nested volume");
        assert_eq!(
            fs::read(destination.path().join("nested/deeper/payload.txt")).expect("restored payload"),
            b"volume-data"
        );
    }

    #[test]
    fn volume_archive_rejects_directory_file_path_aliases() {
        let archive = tempfile::NamedTempFile::new().expect("archive temp file");
        let mut builder = tar::Builder::new(archive.reopen().expect("reopen archive"));
        let mut directory = tar::Header::new_gnu();
        directory.set_entry_type(tar::EntryType::Directory);
        directory.set_size(0);
        directory.set_mode(0o700);
        directory.set_cksum();
        builder
            .append_data(&mut directory, "nested/", io::empty())
            .expect("append directory");
        let mut file = tar::Header::new_gnu();
        file.set_entry_type(tar::EntryType::Regular);
        file.set_size(0);
        file.set_mode(0o600);
        file.set_cksum();
        builder
            .append_data(&mut file, "nested", io::empty())
            .expect("append alias file");
        builder.finish().expect("finish archive");

        let destination = tempfile::tempdir().expect("destination tempdir");
        let error = extract_volume_archive(archive.path(), destination.path(), 1024)
            .expect_err("directory/file alias must be rejected");
        assert!(error.contains("duplicate path"));
    }
}
