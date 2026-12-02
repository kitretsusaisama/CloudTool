use crate::{LayerStore, RootfsStore, RootfsStoreError};
use sovereign_runtime_image::Digest;
use thiserror::Error;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use serde::{Deserialize, Serialize};

/// Failure creating a verified workload OverlayFS layout.
#[derive(Debug, Error)]
pub enum OverlayLayoutError {
    /// Filesystem operation failed.
    #[error("overlay layout I/O error: {0}")]
    Io(#[from] io::Error),
    /// Rootfs store could not verify the requested lower directory.
    #[error("overlay rootfs verification failed: {0}")]
    Rootfs(#[from] RootfsStoreError),
    /// Layer and rootfs stores use inconsistent ownership mappings.
    #[error("overlay store ownership mapping mismatch")]
    OwnershipMapMismatch,
}

/// Immutable paths and ordered layers for one OverlayFS workload root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayLayout {
    /// The single effective, OCI-composed immutable rootfs lower directory.
    pub lower_dirs: Vec<PathBuf>,
    /// Per-workload writable upper directory.
    pub upper_dir: PathBuf,
    /// OverlayFS work directory; must share a filesystem with `upper_dir`.
    pub work_dir: PathBuf,
    /// Per-workload merged mountpoint.
    pub merged_dir: PathBuf,
    /// Host UID mapped to namespace UID 0; owns writable runtime directories.
    pub mapped_root_uid: u32,
    /// Host GID mapped to namespace GID 0; owns writable runtime directories.
    pub mapped_root_gid: u32,
    /// SHA-256 fingerprint of the exact UID/GID mapping used for image extraction.
    pub ownership_map_digest: String,
}

impl OverlayLayout {
    /// Construct an overlay only from a rootfs digest verified by `RootfsStore`.
    ///
    /// Accepting a raw path would let callers bypass the image/layer completion
    /// markers. OCI layers are composed before this point; exactly one effective
    /// rootfs is used as the lower directory.
    pub fn create(
        store: &LayerStore,
        rootfs_store: &RootfsStore,
        rootfs_digest: &Digest,
        workload_id: Uuid,
    ) -> Result<Self, OverlayLayoutError> {
        if store.ownership_map_digest() != rootfs_store.ownership_map_digest() {
            return Err(OverlayLayoutError::OwnershipMapMismatch);
        }
        let lower = rootfs_store.verified_path(rootfs_digest)?;
        let lower_meta = fs::symlink_metadata(&lower)?;
        if !lower_meta.is_dir() || lower_meta.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "verified overlay lower is not a real directory").into());
        }
        let lower_canonical = lower.canonicalize()?;
        if lower_canonical != lower {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "verified overlay lower path is not canonical").into());
        }
        let (mapped_root_uid, mapped_root_gid) = store.mapped_root_ids()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        let overlays = store.root().join("overlays");
        ensure_directory(&overlays)?;
        let workload_root = overlays.join(workload_id.to_string());
        create_or_verify_mapped_directory(&workload_root, mapped_root_uid, mapped_root_gid)?;
        let upper_dir = workload_root.join("upper");
        let work_dir = workload_root.join("work");
        let merged_dir = workload_root.join("merged");
        create_or_verify_mapped_directory(&upper_dir, mapped_root_uid, mapped_root_gid)?;
        create_or_verify_mapped_directory(&work_dir, mapped_root_uid, mapped_root_gid)?;
        create_or_verify_mapped_directory(&merged_dir, mapped_root_uid, mapped_root_gid)?;
        let layout = Self {
            lower_dirs: vec![lower], upper_dir, work_dir, merged_dir,
            mapped_root_uid, mapped_root_gid,
            ownership_map_digest: store.ownership_map_digest().to_owned(),
        };
        layout.validate()?;
        Ok(layout)
    }

    /// Validate that every directory is real, private, empty where required,
    /// and that upper/work share a filesystem as required by OverlayFS.
    pub fn validate(&self) -> io::Result<()> {
        if self.ownership_map_digest.len() != 64 || !self.ownership_map_digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "OverlayFS ownership-map fingerprint is malformed"));
        }
        if self.lower_dirs.len() != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Sovereign requires exactly one OCI-composed rootfs lower directory"));
        }
        for directory in &self.lower_dirs { validate_real_directory(directory, false)?; }
        validate_real_directory(&self.upper_dir, false)?;
        validate_real_directory(&self.work_dir, true)?;
        validate_real_directory(&self.merged_dir, true)?;
        let upper = fs::metadata(&self.upper_dir)?;
        let work = fs::metadata(&self.work_dir)?;
        let merged = fs::metadata(&self.merged_dir)?;
        for (label, metadata) in [("upper", &upper), ("work", &work), ("merged", &merged)] {
            if metadata.uid() != self.mapped_root_uid || metadata.gid() != self.mapped_root_gid {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!(
                    "OverlayFS {label} directory must be owned by mapped container root {}:{}",
                    self.mapped_root_uid, self.mapped_root_gid
                )));
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("OverlayFS {label} directory must not be accessible by group/other")));
            }
        }
        if upper.dev() != work.dev() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "OverlayFS upperdir and workdir must be on the same filesystem"));
        }
        if fs::read_dir(&self.work_dir)?.next().is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "OverlayFS workdir must be empty before mount"));
        }
        if fs::read_dir(&self.merged_dir)?.next().is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "OverlayFS mountpoint must be empty before mount"));
        }
        Ok(())
    }

    /// Build the OverlayFS mount data after validating all path delimiters.
    pub fn mount_options(&self) -> io::Result<String> {
        self.validate()?;
        let lower = self.lower_dirs.iter()
            .map(|path| escape_overlay_mount_path(path))
            .collect::<io::Result<Vec<_>>>()?
            .join(":");
        Ok(format!(
            "lowerdir={lower},upperdir={},workdir={},userxattr,redirect_dir=off,metacopy=off,index=off",
            escape_overlay_mount_path(&self.upper_dir)?,
            escape_overlay_mount_path(&self.work_dir)?,
        ))
    }
}

/// RAII handle for one active OverlayFS mount.
#[derive(Debug)]
pub struct OverlayMount {
    target: PathBuf,
    mounted: bool,
}

impl OverlayMount {
    /// Mount a validated OverlayFS layout using nodev/nosuid flags.
    #[cfg(target_os = "linux")]
    pub fn mount(layout: &OverlayLayout) -> io::Result<Self> {
        layout.validate()?;
        let target = CString::new(layout.merged_dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "overlay mount path contains NUL"))?;
        let options = CString::new(layout.mount_options()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "overlay mount options contain NUL"))?;
        // SAFETY: all pointers are valid NUL-terminated strings for the duration
        // of mount(2); the data string references only store-controlled paths.
        let result = unsafe {
            libc::mount(c"overlay".as_ptr(), target.as_ptr(), c"overlay".as_ptr(), libc::MS_NODEV | libc::MS_NOSUID, options.as_ptr().cast())
        };
        if result != 0 { return Err(io::Error::last_os_error()); }
        Ok(Self { target: layout.merged_dir.clone(), mounted: true })
    }

    /// Unmount this rootfs. A busy mount remains mounted and returns an error;
    /// callers must not delete its upper/work or layer directories in that case.
    #[cfg(target_os = "linux")]
    pub fn unmount(&mut self) -> io::Result<()> {
        let target = CString::new(self.target.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "overlay mount path contains NUL"))?;
        // SAFETY: target is a valid NUL-terminated mountpoint path.
        let result = unsafe { libc::umount2(target.as_ptr(), 0) };
        if result != 0 { return Err(io::Error::last_os_error()); }
        self.mounted = false;
        Ok(())
    }

    /// Mount target path.
    pub fn target(&self) -> &Path { &self.target }

    /// Whether this handle still owns an active mount.
    pub fn is_mounted(&self) -> bool { self.mounted }
}

impl Drop for OverlayMount {
    fn drop(&mut self) {
        if !self.mounted { return; }
        #[cfg(target_os = "linux")]
        if let Ok(target) = CString::new(self.target.as_os_str().as_bytes()) {
            // SAFETY: best-effort normal unmount. Never use MNT_DETACH here:
            // lazy detachment can hide a still-busy mount while callers tear
            // down its upper/work directories. On EBUSY the mount is left in
            // place for broker reconciliation from mountinfo.
            if unsafe { libc::umount2(target.as_ptr(), 0) } == 0 {
                self.mounted = false;
            }
        }
    }
}

/// Escape path characters interpreted as OverlayFS option separators.
///
/// OverlayFS mount data uses `:` between lowerdirs and commas between options;
/// a backslash is escaped as well. A newline or NUL is rejected rather than
/// passed through to the kernel's mount-option parser.
pub fn escape_overlay_mount_path(path: &Path) -> io::Result<String> {
    let value = path.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "overlay mount path must be valid UTF-8"))?;
    if value.is_empty() || value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "overlay mount path contains an invalid control character"));
    }
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, ':' | ',' | '\\') { escaped.push('\\'); }
        escaped.push(character);
    }
    Ok(escaped)
}

/// Create a workload overlay from one OCI-composed immutable rootfs directory.
pub fn build_overlay_layout(
    store: &LayerStore,
    rootfs_store: &RootfsStore,
    rootfs_digest: &Digest,
    workload_id: Uuid,
) -> Result<OverlayLayout, OverlayLayoutError> {
    OverlayLayout::create(store, rootfs_store, rootfs_digest, workload_id)
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a real directory", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        }
        Err(error) => Err(error),
    }
}

fn create_or_verify_mapped_directory(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a real directory", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(path)?,
        Err(error) => return Err(error),
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "OverlayFS directory path contains NUL"))?;
    // lchown is deliberate: a path swap to a symlink must never chown its target.
    // These paths are below the broker-owned overlays directory and are also
    // checked with symlink_metadata immediately before ownership is changed.
    if unsafe { libc::lchown(c_path.as_ptr(), uid, gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() || metadata.uid() != uid || metadata.gid() != gid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "OverlayFS directory ownership changed during provisioning"));
    }
    Ok(())
}

fn validate_real_directory(path: &Path, require_empty: bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a real directory", path.display())));
    }
    if require_empty && fs::read_dir(path)?.next().is_some() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} must be empty", path.display())));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
impl OverlayMount {
    /// OverlayFS is available only on Linux hosts.
    pub fn mount(_layout: &OverlayLayout) -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "OverlayFS mounting requires Linux"))
    }

    /// OverlayFS is available only on Linux hosts.
    pub fn unmount(&mut self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "OverlayFS unmounting requires Linux"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping() -> sovereign_runtime_api::UserNamespaceMapping {
        sovereign_runtime_api::UserNamespaceMapping {
            uid: vec![sovereign_runtime_api::IdMapping { inside_id: 0, outside_id: 100_000, length: 1 }],
            gid: vec![sovereign_runtime_api::IdMapping { inside_id: 0, outside_id: 200_000, length: 1 }],
            setgroups: sovereign_runtime_api::SetgroupsPolicy::Deny,
        }
    }

    #[test]
    fn overlay_uses_one_verified_composed_rootfs_not_raw_diff_layers() {
        let temp = tempfile::tempdir().unwrap();
        let layers = LayerStore::open(temp.path().join("layers"), mapping()).unwrap();
        let rootfs_store = crate::RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = sovereign_runtime_image::Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let marker = rootfs_store.install(&layers, &manifest, &[], &[], &crate::RootfsLimits::default()).unwrap();
        let rootfs_digest = sovereign_runtime_image::Digest::parse(&marker.rootfs_digest).unwrap();
        let layout = build_overlay_layout(&layers, &rootfs_store, &rootfs_digest, Uuid::new_v4()).unwrap();
        assert_eq!(layout.lower_dirs.len(), 1);
        assert!(layout.lower_dirs[0].is_dir());
    }

    #[test]
    fn overlay_mount_paths_escape_kernel_option_delimiters() {
        assert_eq!(escape_overlay_mount_path(Path::new("/var/lib/a:b,c\\d")).unwrap(), "/var/lib/a\\:b\\,c\\\\d");
        assert!(escape_overlay_mount_path(Path::new("/bad\npath")).is_err());
    }
}
