//! OCI layer composition into an immutable, effective image root filesystem.
//!
//! OCI whiteouts are applied in the filesystem composition step, not by passing
//! individual diff directories as OverlayFS lowerdirs. This matters because
//! OverlayFS whiteouts describe deletions from an upper layer; lower-layer OCI
//! whiteout files are not a general substitute for OCI layer application.

use crate::path::{open, open_parent, open_parent_existing, open_root, remove_at, LastComponent};
use crate::{LayerStore, LayerStoreError, LayerWhiteout, OwnershipMapError};
use serde::{Deserialize, Serialize};
use sha2::{Digest as ShaDigest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;

const MAX_ROOTFS_MARKER_BYTES: u64 = 1024 * 1024;
use uuid::Uuid;

/// Limits for materializing an effective root filesystem from OCI layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootfsLimits {
    /// Maximum number of filesystem objects created across the composition.
    pub max_entries: usize,
    /// Maximum number of file bytes copied across all layers (conservative I/O budget).
    pub max_copied_bytes: u64,
    /// Maximum number of layers in one image rootfs.
    pub max_layers: usize,
}

impl Default for RootfsLimits {
    fn default() -> Self {
        Self { max_entries: 1_000_000, max_copied_bytes: 128 * 1024 * 1024 * 1024, max_layers: 4096 }
    }
}

impl RootfsLimits {
    /// Validate resource ceilings before starting a potentially expensive composition.
    pub fn validate(&self) -> Result<(), RootfsStoreError> {
        if self.max_entries == 0 || self.max_copied_bytes == 0 || self.max_layers == 0 {
            return Err(RootfsStoreError::InvalidLimits("all rootfs limits must be non-zero".into()));
        }
        if self.max_layers > 4096 {
            return Err(RootfsStoreError::InvalidLimits("rootfs layer limit cannot exceed the OCI implementation maximum of 4096".into()));
        }
        Ok(())
    }
}

/// Durable marker for one fully composed, immutable image rootfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootfsMarker {
    /// Marker schema version.
    pub schema_version: u32,
    /// Stable digest identifying manifest plus ownership map.
    pub rootfs_digest: String,
    /// Original OCI image manifest digest.
    pub manifest_digest: String,
    /// Compressed layer blob digests in OCI base-to-top order.
    pub layer_digests: Vec<String>,
    /// Uncompressed OCI DiffIDs in the same base-to-top order.
    pub diff_ids: Vec<String>,
    /// UID/GID ownership-map fingerprint.
    pub ownership_map_digest: String,
    /// Number of final filesystem entries.
    pub entries: usize,
    /// Number of copied file bytes across composition operations.
    pub copied_bytes: u64,
    /// Rootfs composition semantics version.
    pub composition_version: u32,
}

/// Failure composing or maintaining immutable image root filesystems.
#[derive(Debug, Error)]
pub enum RootfsStoreError {
    /// Underlying filesystem operation failed.
    #[error("rootfs store I/O error: {0}")]
    Io(#[from] io::Error),
    /// Layer store failed to provide a complete verified layer.
    #[error("rootfs layer store error: {0}")]
    LayerStore(#[from] LayerStoreError),
    /// Layer/image digest is invalid.
    #[error("rootfs digest error: {0}")]
    Digest(#[from] sovereign_runtime_image::DigestError),
    /// User namespace ownership mapping could not be applied.
    #[error("rootfs ownership mapping error: {0}")]
    Ownership(#[from] OwnershipMapError),
    /// Marker is corrupt or inconsistent.
    #[error("rootfs marker is corrupt: {0}")]
    CorruptMarker(String),
    /// Resource policy is invalid.
    #[error("invalid rootfs limits: {0}")]
    InvalidLimits(String),
    /// An extracted layer does not match the OCI image config DiffID.
    #[error("rootfs layer DiffID mismatch at index {index}: expected {expected}, got {actual}")]
    DiffIdMismatch { index: usize, expected: String, actual: String },
    /// Composition exceeded a configured resource budget.
    #[error("rootfs resource limit exceeded: {0}")]
    ResourceLimit(String),
    /// Image-layer content could not be represented safely.
    #[error("unsafe rootfs layer content: {0}")]
    UnsafeLayer(String),
    /// The destination or store path is unsafe.
    #[error("unsafe rootfs store path: {0}")]
    UnsafePath(String),
}

/// Store of immutable effective image root filesystems, scoped to one UID/GID map.
#[derive(Debug)]
pub struct RootfsStore {
    root: PathBuf,
    ownership_map_digest: String,
    root_uid: u32,
    root_gid: u32,
    local_lock: Mutex<()>,
}

#[derive(Default)]
struct CopyBudget {
    entries: usize,
    copied_bytes: u64,
    hardlinks: HashMap<(u64, u64), PathBuf>,
}

impl RootfsStore {
    /// Open a rootfs store whose contents use the same ID mapping as `layers`.
    pub fn open(root: impl AsRef<Path>, layers: &LayerStore) -> Result<Self, RootfsStoreError> {
        let base = ensure_directory(root.as_ref())?;
        let root = ensure_directory(&base.join("maps").join(layers.ownership_map_digest()))?;
        let (root_uid, root_gid) = layers.mapped_root_ids()?;
        Ok(Self {
            root,
            ownership_map_digest: layers.ownership_map_digest().to_owned(),
            root_uid,
            root_gid,
            local_lock: Mutex::new(()),
        })
    }

    /// Return the rootfs store path.
    pub fn root(&self) -> &Path { &self.root }

    /// Return the ownership-map fingerprint that scopes this rootfs store.
    pub fn ownership_map_digest(&self) -> &str { &self.ownership_map_digest }

    /// Compose an image record's exact ordered layer descriptors and DiffIDs.
    ///
    /// Callers should normally use this entry point rather than constructing the
    /// two parallel slices themselves; it prevents accidentally pairing a layer
    /// with a DiffID from another image or another order.
    pub fn install_image_record(
        &self,
        layers: &LayerStore,
        image: &sovereign_runtime_image::ImageRecord,
        limits: &RootfsLimits,
    ) -> Result<RootfsMarker, RootfsStoreError> {
        if image.layers.len() != image.diff_ids.len() {
            return Err(RootfsStoreError::CorruptMarker(
                "image record layer and DiffID counts differ".into(),
            ));
        }
        let layer_digests: Vec<_> = image.layers.iter().map(|layer| layer.digest.clone()).collect();
        self.install(layers, &image.manifest.digest, &layer_digests, &image.diff_ids, limits)
    }

    /// Return the stable rootfs path for an installed marker.
    pub fn rootfs_path(&self, rootfs_digest: &sovereign_runtime_image::Digest) -> PathBuf {
        self.root.join(rootfs_digest.hex())
    }

    /// Compose OCI layers in base-to-top order and atomically publish the resulting rootfs.
    ///
    /// Whiteouts are applied before copying normal entries from their own layer,
    /// irrespective of tar archive order. The final tree is a single immutable
    /// lowerdir suitable for per-workload OverlayFS upper/work directories.
    pub fn install(
        &self,
        layers: &LayerStore,
        manifest_digest: &sovereign_runtime_image::Digest,
        layer_digests: &[sovereign_runtime_image::Digest],
        expected_diff_ids: &[sovereign_runtime_image::Digest],
        limits: &RootfsLimits,
    ) -> Result<RootfsMarker, RootfsStoreError> {
        limits.validate()?;
        if layers.ownership_map_digest() != self.ownership_map_digest {
            return Err(RootfsStoreError::UnsafePath("rootfs and layer stores use different ownership maps".into()));
        }
        if layer_digests.len() > limits.max_layers {
            return Err(RootfsStoreError::ResourceLimit(format!("image has {} layers; configured limit is {}", layer_digests.len(), limits.max_layers)));
        }
        if layer_digests.len() != expected_diff_ids.len() {
            return Err(RootfsStoreError::CorruptMarker(format!(
                "image has {} layer descriptors but {} DiffIDs",
                layer_digests.len(), expected_diff_ids.len()
            )));
        }
        let layer_names: Vec<String> = layer_digests.iter().map(ToString::to_string).collect();
        let diff_id_names: Vec<String> = expected_diff_ids.iter().map(ToString::to_string).collect();
        let rootfs_digest = composition_digest(manifest_digest, &layer_names, &diff_id_names, &self.ownership_map_digest)?;
        let final_dir = self.rootfs_path(&rootfs_digest);
        let final_marker = marker_path(&self.root, &rootfs_digest);

        let _local = self.local_lock.lock().map_err(|_| RootfsStoreError::UnsafePath("rootfs lock poisoned".into()))?;
        let _file_lock = self.lock_store()?;
        if self.is_present(&rootfs_digest) {
            let marker = read_marker(&final_marker)?;
            if marker.manifest_digest != manifest_digest.to_string()
                || marker.layer_digests != layer_names
                || marker.diff_ids != diff_id_names
            {
                return Err(RootfsStoreError::CorruptMarker("existing rootfs marker conflicts with requested composition".into()));
            }
            return Ok(marker);
        }
        if fs::symlink_metadata(&final_dir).is_ok() { quarantine_and_remove(&self.root, &final_dir)?; }
        if fs::symlink_metadata(&final_marker).is_ok() { remove_file_or_symlink(&final_marker)?; }

        let temporary = self.root.join(format!(".tmp-{}", Uuid::new_v4()));
        create_private_directory(&temporary)?;
        let result = (|| -> Result<RootfsMarker, RootfsStoreError> {
            let destination_root = open_root(&temporary)?;
            let mut budget = CopyBudget::default();
            for (index, digest) in layer_digests.iter().enumerate() {
                let marker = layers.marker(digest)?;
                let expected = &expected_diff_ids[index];
                if marker.diff_id != expected.to_string() {
                    return Err(RootfsStoreError::DiffIdMismatch {
                        index,
                        expected: expected.to_string(),
                        actual: marker.diff_id,
                    });
                }
                apply_whiteouts(destination_root.as_fd(), &marker.whiteout_entries)?;
                let source = layers.layer_path(digest);
                copy_layer_contents(&source, destination_root.as_fd(), limits, &mut budget)?;
            }
            // The synthetic root directory is not an OCI tar entry. It must be
            // owned by the mapped container-root IDs and searchable by workloads;
            // leaving the staging directory at host-root 0700 makes every image
            // inaccessible from an unprivileged user namespace.
            set_rootfs_root_metadata(destination_root.as_fd(), self.root_uid, self.root_gid)?;
            sync_tree(&temporary)?;
            let marker = RootfsMarker {
                schema_version: 1,
                rootfs_digest: rootfs_digest.to_string(),
                manifest_digest: manifest_digest.to_string(),
                layer_digests: layer_names.clone(),
                diff_ids: diff_id_names.clone(),
                ownership_map_digest: self.ownership_map_digest.clone(),
                entries: budget.entries,
                copied_bytes: budget.copied_bytes,
                composition_version: 1,
            };
            fs::rename(&temporary, &final_dir)?;
            sync_directory(&self.root)?;
            write_marker_atomic(&self.root, &final_marker, &marker)?;
            Ok(marker)
        })();
        if result.is_err() { let _ = fs::remove_dir_all(&temporary); }
        result
    }

    /// Reconcile interrupted rootfs installs and remove incomplete cache objects.
    pub fn recover(&self) -> Result<usize, RootfsStoreError> {
        let _local = self.local_lock.lock().map_err(|_| RootfsStoreError::UnsafePath("rootfs lock poisoned".into()))?;
        let _file_lock = self.lock_store()?;
        let mut repaired = 0usize;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if name.starts_with(".tmp-") || name.starts_with(".stale-") || name.starts_with(".marker-") {
                remove_object(&path, &metadata)?;
                repaired += 1;
                continue;
            }
            if let Some(hex) = name.strip_suffix(".rootfs.json") {
                if !valid_digest_hex(hex) { continue; }
                let digest = sovereign_runtime_image::Digest::parse(&format!("sha256:{hex}"))?;
                if !self.is_present(&digest) {
                    remove_file_or_symlink(&path)?;
                    repaired += 1;
                }
                continue;
            }
            if valid_digest_hex(name) {
                let digest = sovereign_runtime_image::Digest::parse(&format!("sha256:{name}"))?;
                if !self.is_present(&digest) {
                    quarantine_and_remove(&self.root, &path)?;
                    repaired += 1;
                }
            }
        }
        sync_directory(&self.root)?;
        Ok(repaired)
    }

    /// Return true when the rootfs directory shape and provenance marker are structurally valid.
    ///
    /// This does not hash the complete tree contents. The rootfs store is private to the
    /// broker; deployments needing offline-tamper detection must add a content-integrity
    /// scan or a verity-backed snapshot before exposing this lowerdir to a workload.
    pub fn is_present(&self, digest: &sovereign_runtime_image::Digest) -> bool {
        let directory = self.rootfs_path(digest);
        let marker = marker_path(&self.root, digest);
        let directory_meta = match fs::symlink_metadata(&directory) { Ok(value) => value, Err(_) => return false };
        if !directory_meta.is_dir() || directory_meta.file_type().is_symlink() { return false; }
        let marker_meta = match fs::symlink_metadata(&marker) { Ok(value) => value, Err(_) => return false };
        if !marker_meta.is_file() || marker_meta.file_type().is_symlink() { return false; }
        read_marker(&marker).is_ok_and(|value| {
            value.schema_version == 1
                && value.composition_version == 1
                && value.rootfs_digest == digest.to_string()
                && value.ownership_map_digest == self.ownership_map_digest
        })
    }

    /// Return the path to a completed rootfs only after validating its provenance marker.
    ///
    /// The marker binds the path to its manifest/layer/DiffID/ownership inputs; it is not
    /// a Merkle root for every file. The caller must keep this store broker-private.
    pub fn verified_path(&self, digest: &sovereign_runtime_image::Digest) -> Result<PathBuf, RootfsStoreError> {
        self.marker(digest)?;
        Ok(self.rootfs_path(digest))
    }

    /// Load validated metadata for a composed rootfs.
    pub fn marker(&self, digest: &sovereign_runtime_image::Digest) -> Result<RootfsMarker, RootfsStoreError> {
        if !self.is_present(digest) {
            return Err(RootfsStoreError::UnsafePath(format!("rootfs {digest} is not installed or its marker is invalid")));
        }
        read_marker(&marker_path(&self.root, digest))
    }

    /// Remove unreferenced immutable rootfs directories.
    pub fn retain(&self, keep: &BTreeSet<sovereign_runtime_image::Digest>) -> Result<usize, RootfsStoreError> {
        let _local = self.local_lock.lock().map_err(|_| RootfsStoreError::UnsafePath("rootfs lock poisoned".into()))?;
        let _file_lock = self.lock_store()?;
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if !valid_digest_hex(&name) { continue; }
            let digest = sovereign_runtime_image::Digest::parse(&format!("sha256:{name}"))?;
            if keep.contains(&digest) { continue; }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(RootfsStoreError::UnsafePath(format!("refusing to remove non-directory rootfs {}", path.display())));
            }
            fs::remove_dir_all(&path)?;
            let marker = marker_path(&self.root, &digest);
            if fs::symlink_metadata(&marker).is_ok() { remove_file_or_symlink(&marker)?; }
            removed += 1;
        }
        sync_directory(&self.root)?;
        Ok(removed)
    }

    fn lock_store(&self) -> Result<File, RootfsStoreError> {
        let path = self.root.join("rootfs.lock");
        let file = OpenOptions::new().read(true).write(true).create(true).mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(RootfsStoreError::UnsafePath("rootfs.lock must be a private regular file".into()));
        }
        loop {
            // SAFETY: flock operates on the live lock-file descriptor.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 { return Ok(file); }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted { return Err(error.into()); }
        }
    }
}

fn apply_whiteouts(root: BorrowedFd<'_>, whiteouts: &[LayerWhiteout]) -> Result<(), RootfsStoreError> {
    for whiteout in whiteouts {
        match whiteout {
            LayerWhiteout::Remove { path } => {
                validate_relative_path(path)?;
                let (parent, name) = match open_parent_existing(root, path) {
                    Ok(value) => value,
                    Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
                    Err(error) => return Err(error.into()),
                };
                remove_at(parent.as_fd(), &name)?;
            }
            LayerWhiteout::Opaque { path } => {
                if path.as_os_str().is_empty() {
                    clear_directory(root)?;
                } else {
                    validate_relative_path(path)?;
                    let directory = match open(root, path, LastComponent::MustExist) {
                        Ok(value) => value,
                        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
                        Err(error) => return Err(error.into()),
                    };
                    match open_readable_directory(directory.fd.as_fd()) {
                        Ok(readable) => {
                            let path = PathBuf::from(format!("/proc/self/fd/{}", readable.as_raw_fd()));
                            for entry in fs::read_dir(path)? {
                                let entry = entry?;
                                let name = cstring(entry.file_name().as_os_str())?;
                                remove_at(readable.as_fd(), &name)?;
                            }
                        }
                        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTDIR) | Some(libc::ENOENT)) => continue,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
    }
    Ok(())
}

fn clear_directory(directory: BorrowedFd<'_>) -> Result<(), RootfsStoreError> {
    let readable = open_readable_directory(directory)?;
    let path = PathBuf::from(format!("/proc/self/fd/{}", readable.as_raw_fd()));
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = cstring(entry.file_name().as_os_str())?;
        remove_at(readable.as_fd(), &name)?;
    }
    Ok(())
}

fn copy_layer_contents(
    source: &Path,
    destination_root: BorrowedFd<'_>,
    limits: &RootfsLimits,
    budget: &mut CopyBudget,
) -> Result<(), RootfsStoreError> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(RootfsStoreError::UnsafeLayer(format!("layer {} is not a real directory", source.display())));
    }
    copy_directory(source, destination_root, Path::new(""), limits, budget)
}

fn copy_directory(
    source: &Path,
    destination_root: BorrowedFd<'_>,
    relative: &Path,
    limits: &RootfsLimits,
    budget: &mut CopyBudget,
) -> Result<(), RootfsStoreError> {
    for item in fs::read_dir(source)? {
        let item = item?;
        let name = item.file_name();
        let relative_path = relative.join(&name);
        validate_relative_path(&relative_path)?;
        let source_path = item.path();
        let metadata = fs::symlink_metadata(&source_path)?;
        bump_entry(budget, limits)?;
        let file_type = metadata.file_type();

        if file_type.is_dir() {
            let destination = ensure_destination_directory(destination_root, &relative_path)?;
            // Destination paths are always resolved from the pinned root descriptor.
            // Passing the child descriptor together with a root-relative path would
            // duplicate the prefix (e.g. etc/etc/file) and escape the intended layout.
            copy_directory(&source_path, destination_root, &relative_path, limits, budget)?;
            apply_directory_metadata(destination.as_fd(), metadata.uid(), metadata.gid(), metadata.mode(), metadata.mtime())?;
        } else if file_type.is_symlink() {
            copy_symlink(destination_root, &relative_path, &source_path, &metadata)?;
        } else if file_type.is_file() {
            copy_regular_file(destination_root, &relative_path, &source_path, &metadata, limits, budget)?;
        } else if file_type.is_char_device() {
            if metadata.rdev() == 0 {
                // OCI whiteouts are represented only in the verified marker and
                // have already been applied before this ordinary-entry pass.
                continue;
            }
            return Err(RootfsStoreError::UnsafeLayer(format!("unexpected character device at {}", relative_path.display())));
        } else {
            return Err(RootfsStoreError::UnsafeLayer(format!("unsupported special file at {}", relative_path.display())));
        }
    }
    Ok(())
}

fn copy_regular_file(
    root: BorrowedFd<'_>,
    path: &Path,
    source: &Path,
    metadata: &fs::Metadata,
    limits: &RootfsLimits,
    budget: &mut CopyBudget,
) -> Result<(), RootfsStoreError> {
    budget.copied_bytes = budget.copied_bytes.checked_add(metadata.len())
        .ok_or_else(|| RootfsStoreError::ResourceLimit("rootfs copy byte count overflow".into()))?;
    if budget.copied_bytes > limits.max_copied_bytes {
        return Err(RootfsStoreError::ResourceLimit(format!("rootfs copy exceeds {} bytes", limits.max_copied_bytes)));
    }
    let inode = (metadata.dev(), metadata.ino());
    if let Some(previous) = budget.hardlinks.get(&inode) {
        let (from_parent, from_name) = open_parent(root, previous)?;
        let (to_parent, to_name) = open_parent(root, path)?;
        remove_at(to_parent.as_fd(), &to_name)?;
        // SAFETY: both parent descriptors are confined under the private rootfs root.
        let result = unsafe { libc::linkat(from_parent.as_raw_fd(), from_name.as_ptr(), to_parent.as_raw_fd(), to_name.as_ptr(), 0) };
        if result != 0 { return Err(io::Error::last_os_error().into()); }
        return Ok(());
    }

    let mut input = OpenOptions::new().read(true).custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(source)?;
    let (parent, name) = open_parent(root, path)?;
    remove_at(parent.as_fd(), &name)?;
    // SAFETY: parent is a descriptor-resolved directory and name is NUL-terminated.
    let raw = unsafe {
        libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600)
    };
    if raw < 0 { return Err(io::Error::last_os_error().into()); }
    // SAFETY: raw is a newly created descriptor.
    let output = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut output_file = File::from(output);
    let copied = io::copy(&mut input, &mut output_file)?;
    if copied != metadata.len() {
        return Err(RootfsStoreError::UnsafeLayer(format!(
            "source file {} changed while composing rootfs: expected {} bytes, copied {copied}",
            source.display(), metadata.len()
        )));
    }
    output_file.sync_all()?;
    apply_file_metadata(output_file.as_raw_fd(), metadata.uid(), metadata.gid(), metadata.mode(), metadata.mtime())?;
    budget.hardlinks.insert(inode, path.to_path_buf());
    Ok(())
}

fn copy_symlink(root: BorrowedFd<'_>, path: &Path, source: &Path, metadata: &fs::Metadata) -> Result<(), RootfsStoreError> {
    let target = fs::read_link(source)?;
    let (parent, name) = open_parent(root, path)?;
    remove_at(parent.as_fd(), &name)?;
    let target = cstring(target.as_os_str())?;
    // SAFETY: parent/name/target are valid NUL-terminated strings; target is data, not resolved here.
    if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: the link itself is addressed; no symlink target is followed.
    if unsafe { libc::fchownat(parent.as_raw_fd(), name.as_ptr(), metadata.uid(), metadata.gid(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, libc::timespec { tv_sec: metadata.mtime() as libc::time_t, tv_nsec: metadata.mtime_nsec() as libc::c_long }];
    // SAFETY: the symlink itself is addressed; its target is never followed.
    if unsafe { libc::utimensat(parent.as_raw_fd(), name.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn ensure_destination_directory(root: BorrowedFd<'_>, path: &Path) -> Result<OwnedFd, RootfsStoreError> {
    let (parent, name) = open_parent(root, path)?;
    // If an upper layer changes a lower non-directory into a directory, remove
    // that object first. Existing directories are merged, as OCI requires.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: stat is an output struct, AT_SYMLINK_NOFOLLOW avoids following the final component.
    let result = unsafe { libc::fstatat(parent.as_raw_fd(), name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) };
    if result == 0 {
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR { remove_at(parent.as_fd(), &name)?; }
    } else {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::NotFound { return Err(error.into()); }
    }
    // SAFETY: parent is a confined directory descriptor.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists { return Err(error.into()); }
    }
    // SAFETY: open the resulting directory without following a final symlink.
    let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 { return Err(io::Error::last_os_error().into()); }
    // SAFETY: raw is a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn apply_directory_metadata(fd: BorrowedFd<'_>, uid: u32, gid: u32, mode: u32, mtime: i64) -> Result<(), RootfsStoreError> {
    let readable = open_readable_directory(fd)?;
    // SAFETY: fd is a live directory descriptor; chown is restricted to this inode.
    if unsafe { libc::fchown(readable.as_raw_fd(), uid, gid) } != 0 { return Err(io::Error::last_os_error().into()); }
    if unsafe { libc::fchmod(readable.as_raw_fd(), mode & 0o7777) } != 0 { return Err(io::Error::last_os_error().into()); }
    let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, libc::timespec { tv_sec: mtime as libc::time_t, tv_nsec: 0 }];
    if unsafe { libc::futimens(readable.as_raw_fd(), times.as_ptr()) } != 0 { return Err(io::Error::last_os_error().into()); }
    Ok(())
}

fn apply_file_metadata(fd: std::os::fd::RawFd, uid: u32, gid: u32, mode: u32, mtime: i64) -> Result<(), RootfsStoreError> {
    // SAFETY: caller owns fd for the duration of all three operations.
    if unsafe { libc::fchown(fd, uid, gid) } != 0 { return Err(io::Error::last_os_error().into()); }
    if unsafe { libc::fchmod(fd, mode & 0o7777) } != 0 { return Err(io::Error::last_os_error().into()); }
    let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, libc::timespec { tv_sec: mtime as libc::time_t, tv_nsec: 0 }];
    if unsafe { libc::futimens(fd, times.as_ptr()) } != 0 { return Err(io::Error::last_os_error().into()); }
    Ok(())
}

fn set_rootfs_root_metadata(root: BorrowedFd<'_>, uid: u32, gid: u32) -> Result<(), RootfsStoreError> {
    let readable = open_readable_directory(root)?;
    // A container root maps to these host IDs. Mode 0755 is the OCI rootfs
    // default; individual image paths keep their archive-provided metadata.
    if unsafe { libc::fchown(readable.as_raw_fd(), uid, gid) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if unsafe { libc::fchmod(readable.as_raw_fd(), 0o755) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn open_readable_directory(fd: BorrowedFd<'_>) -> Result<OwnedFd, RootfsStoreError> {
    // SAFETY: the directory descriptor is pinned; opening "." reopens that same directory.
    let raw = unsafe { libc::openat(fd.as_raw_fd(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if raw < 0 { return Err(io::Error::last_os_error().into()); }
    // SAFETY: raw is a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn bump_entry(budget: &mut CopyBudget, limits: &RootfsLimits) -> Result<(), RootfsStoreError> {
    budget.entries = budget.entries.checked_add(1).ok_or_else(|| RootfsStoreError::ResourceLimit("rootfs entry count overflow".into()))?;
    if budget.entries > limits.max_entries { return Err(RootfsStoreError::ResourceLimit(format!("rootfs exceeds {} entries", limits.max_entries))); }
    Ok(())
}

fn validate_relative_path(path: &Path) -> Result<(), RootfsStoreError> {
    if path.as_os_str().is_empty() { return Ok(()); }
    if path.as_os_str().as_bytes().len() > 4096 || path.as_os_str().as_bytes().contains(&0) {
        return Err(RootfsStoreError::UnsafeLayer("rootfs path is too long or contains NUL".into()));
    }
    for component in path.components() {
        if !matches!(component, Component::Normal(_) | Component::CurDir) {
            return Err(RootfsStoreError::UnsafeLayer(format!("rootfs path is not relative and normalized: {}", path.display())));
        }
    }
    Ok(())
}

fn cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

fn composition_digest(
    manifest: &sovereign_runtime_image::Digest,
    layers: &[String],
    diff_ids: &[String],
    ownership: &str,
) -> Result<sovereign_runtime_image::Digest, RootfsStoreError> {
    // Version and ordered compressed/uncompressed identities are both included:
    // future composition semantics cannot accidentally reuse an old rootfs key.
    let encoded = serde_json::to_vec(&(1u32, manifest.to_string(), layers, diff_ids, ownership))
        .map_err(|error| RootfsStoreError::CorruptMarker(error.to_string()))?;
    Ok(sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(encoded)))
}

fn marker_path(root: &Path, digest: &sovereign_runtime_image::Digest) -> PathBuf {
    root.join(format!("{}.rootfs.json", digest.hex()))
}

fn read_marker(path: &Path) -> Result<RootfsMarker, RootfsStoreError> {
    let mut file = OpenOptions::new().read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(RootfsStoreError::UnsafePath(format!("rootfs marker {} must be a private regular file", path.display())));
    }
    if metadata.len() > MAX_ROOTFS_MARKER_BYTES {
        return Err(RootfsStoreError::CorruptMarker(format!("rootfs marker {} exceeds {} bytes", path.display(), MAX_ROOTFS_MARKER_BYTES)));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    Read::by_ref(&mut file).take(MAX_ROOTFS_MARKER_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ROOTFS_MARKER_BYTES {
        return Err(RootfsStoreError::CorruptMarker(format!("rootfs marker {} grew beyond the size limit while being read", path.display())));
    }
    let marker: RootfsMarker = serde_json::from_slice(&bytes)
        .map_err(|error| RootfsStoreError::CorruptMarker(error.to_string()))?;
    if marker.schema_version != 1 || marker.composition_version != 1 {
        return Err(RootfsStoreError::CorruptMarker("unsupported rootfs marker or composition version".into()));
    }
    let digest = sovereign_runtime_image::Digest::parse(&marker.rootfs_digest)?;
    if digest.hex() != path.file_name().and_then(|name| name.to_str()).unwrap_or_default().strip_suffix(".rootfs.json").unwrap_or_default() {
        return Err(RootfsStoreError::CorruptMarker("rootfs marker digest does not match its filename".into()));
    }
    sovereign_runtime_image::Digest::parse(&marker.manifest_digest)?;
    for digest in &marker.layer_digests { sovereign_runtime_image::Digest::parse(digest)?; }
    for digest in &marker.diff_ids { sovereign_runtime_image::Digest::parse(digest)?; }
    if marker.layer_digests.len() != marker.diff_ids.len() {
        return Err(RootfsStoreError::CorruptMarker("layer digest and DiffID counts differ".into()));
    }
    let expected_rootfs = composition_digest(
        &sovereign_runtime_image::Digest::parse(&marker.manifest_digest)?,
        &marker.layer_digests,
        &marker.diff_ids,
        &marker.ownership_map_digest,
    )?;
    if expected_rootfs != digest {
        return Err(RootfsStoreError::CorruptMarker("rootfs digest does not match its composition inputs".into()));
    }
    if marker.ownership_map_digest.len() != 64 || !marker.ownership_map_digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(RootfsStoreError::CorruptMarker("ownership map digest is malformed".into()));
    }
    Ok(marker)
}

fn write_marker_atomic(root: &Path, destination: &Path, marker: &RootfsMarker) -> Result<(), RootfsStoreError> {
    let temporary = root.join(format!(".marker-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<(), RootfsStoreError> {
        let bytes = serde_json::to_vec(marker).map_err(|error| RootfsStoreError::CorruptMarker(error.to_string()))?;
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, destination)?;
        sync_directory(root)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result
}

fn ensure_directory(path: &Path) -> Result<PathBuf, RootfsStoreError> {
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::CurDir | Component::ParentDir)) {
        return Err(RootfsStoreError::UnsafePath("rootfs store path must be absolute and normalized".into()));
    }
    let mut current = PathBuf::from("/");
    for component in path.components() {
        if let Component::Normal(name) = component {
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(RootfsStoreError::UnsafePath(format!("{} is not a real directory", current.display()))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?;
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(path.to_path_buf())
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn sync_tree(root: &Path) -> io::Result<()> {
    let directory = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW).open(root)?;
    // SAFETY: directory is a live descriptor for the filesystem being synchronized.
    if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 { return Err(io::Error::last_os_error()); }
    directory.sync_all()
}

fn quarantine_and_remove(root: &Path, path: &Path) -> Result<(), RootfsStoreError> {
    let stale = root.join(format!(".stale-{}", Uuid::new_v4()));
    fs::rename(path, &stale)?;
    sync_directory(root)?;
    fs::remove_dir_all(stale)?;
    Ok(())
}

fn remove_object(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    if metadata.file_type().is_symlink() || metadata.is_file() { fs::remove_file(path) }
    else if metadata.is_dir() { fs::remove_dir_all(path) }
    else { fs::remove_file(path) }
}

fn remove_file_or_symlink(path: &Path) -> Result<(), RootfsStoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        return Err(RootfsStoreError::UnsafePath(format!("refusing to unlink directory as marker: {}", path.display())));
    }
    fs::remove_file(path)?;
    Ok(())
}

fn valid_digest_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sync_directory(path: &Path) -> io::Result<()> { File::open(path)?.sync_all() }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LayerLimits;
    use sha2::{Digest as _, Sha256};
    use sovereign_runtime_api::{IdMapping, SetgroupsPolicy, UserNamespaceMapping};
    use std::io::Cursor;

    fn mapping() -> UserNamespaceMapping {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: if uid == 0 { 100_000 } else { uid }, length: 1 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: if gid == 0 { 200_000 } else { gid }, length: 1 }],
            setgroups: SetgroupsPolicy::Deny,
        }
    }

    fn header(size: u64) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        header
    }

    fn tar_bytes(entries: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        entries(&mut builder);
        builder.finish().unwrap();
        builder.into_inner().unwrap()
    }

    fn install_layer(
        images: &sovereign_runtime_image::ImageStore,
        layers: &LayerStore,
        bytes: Vec<u8>,
    ) -> sovereign_runtime_image::Digest {
        use std::collections::BTreeMap;
        let descriptor = sovereign_runtime_image::OciDescriptor {
            media_type: "application/vnd.oci.image.layer.v1.tar".into(),
            digest: sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(&bytes)),
            size: bytes.len() as u64,
            platform: None,
            annotations: BTreeMap::new(),
            urls: Vec::new(),
        };
        let diff_id = sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(&bytes));
        images.ingest_blob(&descriptor, Cursor::new(bytes)).unwrap();
        layers.install(images, &descriptor, &diff_id, &LayerLimits::default()).unwrap();
        descriptor.digest
    }

    #[test]
    fn composes_remove_and_opaque_whiteouts_before_same_layer_entries() {
        let temp = tempfile::tempdir().unwrap();
        let images = sovereign_runtime_image::ImageStore::open(
            temp.path().join("images"),
            sovereign_runtime_image::StoreOptions::default(),
        ).unwrap();
        let layers = LayerStore::open(temp.path().join("layers"), mapping()).unwrap();

        let base = tar_bytes(|builder| {
            builder.append_data(&mut header(4), "etc/keep", &b"keep"[..]).unwrap();
            builder.append_data(&mut header(6), "etc/remove", &b"remove"[..]).unwrap();
        });
        let base_digest = install_layer(&images, &layers, base);

        // The whiteout is physically after `etc/add` in the tar. It must still
        // be applied before the layer's ordinary entries during composition.
        let update = tar_bytes(|builder| {
            builder.append_data(&mut header(5), "etc/add", &b"added"[..]).unwrap();
            builder.append_data(&mut header(0), "etc/.wh.remove", &b""[..]).unwrap();
        });
        let update_digest = install_layer(&images, &layers, update);

        let rootfs = RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(b"manifest-one"));
        let composed = rootfs.install(
            &layers,
            &manifest,
            &[base_digest.clone(), update_digest.clone()],
            &[base_digest.clone(), update_digest.clone()],
            &RootfsLimits::default(),
        ).unwrap();
        let root = rootfs.verified_path(&sovereign_runtime_image::Digest::parse(&composed.rootfs_digest).unwrap()).unwrap();
        assert_eq!(fs::read(root.join("etc/keep")).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("etc/add")).unwrap(), b"added");
        assert!(!root.join("etc/remove").exists());

        let opaque = tar_bytes(|builder| {
            builder.append_data(&mut header(4), "etc/only", &b"only"[..]).unwrap();
            builder.append_data(&mut header(0), "etc/.wh..wh..opq", &b""[..]).unwrap();
        });
        let opaque_digest = install_layer(&images, &layers, opaque);
        let manifest_two = sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(b"manifest-two"));
        let final_rootfs = rootfs.install(
            &layers,
            &manifest_two,
            &[base_digest.clone(), update_digest.clone(), opaque_digest.clone()],
            &[base_digest, update_digest, opaque_digest],
            &RootfsLimits::default(),
        ).unwrap();
        let final_root = rootfs.verified_path(&sovereign_runtime_image::Digest::parse(&final_rootfs.rootfs_digest).unwrap()).unwrap();
        assert_eq!(fs::read(final_root.join("etc/only")).unwrap(), b"only");
        assert!(!final_root.join("etc/keep").exists());
        assert!(!final_root.join("etc/add").exists());
        assert!(!final_root.join("etc/remove").exists());
    }

    #[test]
    fn rejects_diff_id_mismatch_before_publishing_rootfs() {
        let temp = tempfile::tempdir().unwrap();
        let images = sovereign_runtime_image::ImageStore::open(
            temp.path().join("images"),
            sovereign_runtime_image::StoreOptions::default(),
        ).unwrap();
        let layers = LayerStore::open(temp.path().join("layers"), mapping()).unwrap();
        let bytes = tar_bytes(|builder| {
            builder.append_data(&mut header(4), "file", &b"data"[..]).unwrap();
        });
        let layer = install_layer(&images, &layers, bytes);
        let rootfs = RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(b"manifest-mismatch"));
        let wrong = sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(b"not-the-diffid"));
        assert!(matches!(
            rootfs.install(&layers, &manifest, &[layer], &[wrong], &RootfsLimits::default()),
            Err(RootfsStoreError::DiffIdMismatch { index: 0, .. })
        ));
        assert!(fs::read_dir(rootfs.root()).unwrap().all(|entry| {
            let name = entry.unwrap().file_name();
            !name.to_string_lossy().ends_with(".rootfs.json")
        }));
    }

    #[test]
    fn rootfs_marker_reader_rejects_oversized_files_and_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let oversized = temp.path().join("oversized.rootfs.json");
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&oversized).unwrap();
        file.set_len(MAX_ROOTFS_MARKER_BYTES + 1).unwrap();
        drop(file);
        assert!(matches!(read_marker(&oversized), Err(RootfsStoreError::CorruptMarker(_))));

        let target = temp.path().join("target");
        fs::write(&target, b"{}" ).unwrap();
        let link = temp.path().join("linked.rootfs.json");
        symlink(&target, &link).unwrap();
        assert!(matches!(read_marker(&link), Err(RootfsStoreError::Io(_))));
    }

    #[test]
    fn empty_layer_list_composes_a_valid_scratch_rootfs() {
        let temp = tempfile::tempdir().unwrap();
        let layers = LayerStore::open(temp.path().join("layers"), mapping()).unwrap();
        let rootfs = RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(b"scratch-manifest"));
        let marker = rootfs.install(&layers, &manifest, &[], &[], &RootfsLimits::default()).unwrap();
        let path = rootfs.verified_path(&sovereign_runtime_image::Digest::parse(&marker.rootfs_digest).unwrap()).unwrap();
        assert!(fs::read_dir(&path).unwrap().next().is_none());
        let metadata = fs::metadata(&path).unwrap();
        let expected_uid = if unsafe { libc::geteuid() } == 0 { 100_000 } else { unsafe { libc::geteuid() } };
        let expected_gid = if unsafe { libc::getegid() } == 0 { 200_000 } else { unsafe { libc::getegid() } };
        assert_eq!(metadata.uid(), expected_uid);
        assert_eq!(metadata.gid(), expected_gid);
        assert_eq!(metadata.mode() & 0o777, 0o755);
    }
}
