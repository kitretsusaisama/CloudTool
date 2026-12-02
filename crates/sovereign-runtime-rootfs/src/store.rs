use crate::{unpack_verified_layer, LayerLimits, LayerUnpackReport, LayerWhiteout, OwnershipMap, LAYER_FORMAT_VERSION};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;
use uuid::Uuid;
use sovereign_runtime_api::UserNamespaceMapping;

const MAX_LAYER_MARKER_BYTES: u64 = 64 * 1024 * 1024;

/// Durable completion marker stored beside one extracted image layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerMarker {
    /// Marker schema version.
    pub schema_version: u32,
    /// Compressed OCI blob digest.
    pub digest: String,
    /// Compressed blob media type.
    pub media_type: String,
    /// Verified OCI DiffID of the uncompressed tar stream.
    pub diff_id: String,
    /// Compressed byte count.
    pub compressed_bytes: u64,
    /// Decompressed tar stream byte count.
    pub expanded_bytes: u64,
    /// Archive entry count.
    pub entries: usize,
    /// OCI whiteout marker count.
    pub whiteouts: usize,
    /// OCI whiteout operations retained for parent-rootfs composition.
    pub whiteout_entries: Vec<LayerWhiteout>,
    /// Extractor semantics version.
    pub extractor_version: u32,
    /// Ownership-map fingerprint used to translate container IDs to host IDs.
    pub ownership_map_digest: String,
}

/// Counts and bytes held by the extracted layer cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerStoreStatus {
    /// Number of complete extracted layer directories.
    pub layer_count: usize,
    /// Sum of regular-file bytes in completed layer trees.
    pub logical_bytes: u64,
}

/// Failure operating the durable extracted-layer store.
#[derive(Debug, Error)]
pub enum LayerStoreError {
    /// Filesystem operation failed.
    #[error("layer store I/O error: {0}")]
    Io(#[from] io::Error),
    /// Marker JSON is corrupt or inconsistent.
    #[error("layer marker is corrupt: {0}")]
    CorruptMarker(String),
    /// Image blob store failed to provide verified content.
    #[error("image blob is not available or verified: {0}")]
    Image(#[from] sovereign_runtime_image::ImageStoreError),
    /// Layer decompression or extraction failed.
    #[error("layer extraction failed: {0}")]
    Layer(#[from] crate::LayerError),
    /// Store path or object is unsafe.
    #[error("unsafe layer store path: {0}")]
    UnsafePath(String),
    /// Invalid digest.
    #[error("invalid layer digest: {0}")]
    Digest(#[from] sovereign_runtime_image::DigestError),
    /// Decompressed layer content does not match the image config DiffID.
    #[error("layer DiffID mismatch: expected {expected}, got {actual}")]
    DiffIdMismatch { expected: String, actual: String },
}

/// Durable cache for verified and fully extracted OCI image layers.
///
/// A layer directory is never considered present until its completion marker
/// is durably published. Extraction happens in a private `.tmp-*` directory;
/// all regular files and directories are synchronized before the directory is
/// renamed into place. The marker is then written and synchronized separately.
/// After a crash, an unmarked directory is quarantined and never used as a lowerdir.
#[derive(Debug)]
pub struct LayerStore {
    root: PathBuf,
    ownership: OwnershipMap,
    local_lock: Mutex<()> ,
}

impl LayerStore {
    /// Open a layer store scoped to one validated container-to-host ownership map.
    ///
    /// The map fingerprint is included in the directory layout so immutable
    /// extracted layers cannot be shared across incompatible UID/GID mappings.
    pub fn open(root: impl AsRef<Path>, mapping: UserNamespaceMapping) -> Result<Self, LayerStoreError> {
        let base = ensure_directory(root.as_ref())?;
        let ownership = OwnershipMap::new(mapping).map_err(|error| LayerStoreError::UnsafePath(error.to_string()))?;
        let map_root = base.join("maps").join(ownership.fingerprint());
        let root = ensure_directory(&map_root)?;
        Ok(Self { root, ownership, local_lock: Mutex::new(()) })
    }

    /// Fingerprint of the UID/GID ownership mapping for this store.
    pub fn ownership_map_digest(&self) -> &str { self.ownership.fingerprint() }

    /// Host IDs corresponding to container root in this store's mapping.
    /// Host UID/GID used for container root in this store's ownership map.
    ///
    /// Runtime-owned writable directories (OverlayFS upper/work and mount
    /// targets) must be owned by these IDs before a process enters the user
    /// namespace. Host-root ownership would make them inaccessible to the
    /// mapped container root.
    pub fn mapped_root_ids(&self) -> Result<(u32, u32), crate::OwnershipMapError> {
        Ok((self.ownership.host_uid(0)?, self.ownership.host_gid(0)?))
    }

    /// Return the canonical layer-store root.
    pub fn root(&self) -> &Path { &self.root }

    /// Return the stable directory path for a validated digest.
    pub fn layer_path(&self, digest: &sovereign_runtime_image::Digest) -> PathBuf {
        self.root.join(digest.hex())
    }

    /// Return true only when the layer directory and a valid completion marker exist.
    pub fn is_present(&self, digest: &sovereign_runtime_image::Digest) -> bool {
        let directory = self.layer_path(digest);
        let marker = marker_path(&self.root, digest);
        let directory_meta = match fs::symlink_metadata(&directory) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        if !directory_meta.is_dir() || directory_meta.file_type().is_symlink() { return false; }
        let marker_meta = match fs::symlink_metadata(&marker) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        if !marker_meta.is_file() || marker_meta.file_type().is_symlink() { return false; }
        read_marker(&marker).is_ok_and(|value| {
            value.schema_version == 1
                && value.extractor_version == LAYER_FORMAT_VERSION
                && value.digest == digest.to_string()
                && value.ownership_map_digest == self.ownership.fingerprint()
        })
    }

    /// Install a layer from the image store. Both the compressed digest and
    /// descriptor size are verified before extraction starts.
    pub fn install(
        &self,
        images: &sovereign_runtime_image::ImageStore,
        descriptor: &sovereign_runtime_image::OciDescriptor,
        expected_diff_id: &sovereign_runtime_image::Digest,
        limits: &LayerLimits,
    ) -> Result<LayerMarker, LayerStoreError> {
        let _local = self.local_lock.lock().map_err(|_| LayerStoreError::UnsafePath("layer lock poisoned".into()))?;
        let _file_lock = self.lock_store()?;
        let final_directory = self.root.join(descriptor.digest.hex());
        let final_marker = marker_path(&self.root, &descriptor.digest);
        if self.is_present(&descriptor.digest) {
            let marker = read_marker(&final_marker)?;
            if marker.diff_id != expected_diff_id.to_string() {
                return Err(LayerStoreError::DiffIdMismatch { expected: expected_diff_id.to_string(), actual: marker.diff_id });
            }
            return Ok(marker);
        }
        if fs::symlink_metadata(&final_directory).is_ok() {
            quarantine_and_remove(&self.root, &final_directory)?;
        }
        if fs::symlink_metadata(&final_marker).is_ok() {
            remove_file_or_symlink(&final_marker)?;
        }

        let temporary = self.root.join(format!(".tmp-{}", Uuid::new_v4()));
        create_private_directory(&temporary)?;
        let mut source = match images.open_verified_blob(descriptor) {
            Ok(file) => file,
            Err(error) => {
                let _ = fs::remove_dir_all(&temporary);
                return Err(error.into());
            }
        };
        let report: LayerUnpackReport = match unpack_verified_layer(&mut source, descriptor, &temporary, limits, &self.ownership) {
            Ok(report) => report,
            Err(error) => {
                let _ = fs::remove_dir_all(&temporary);
                return Err(error.into());
            }
        };
        if report.diff_id != expected_diff_id.to_string() {
            let _ = fs::remove_dir_all(&temporary);
            return Err(LayerStoreError::DiffIdMismatch {
                expected: expected_diff_id.to_string(),
                actual: report.diff_id,
            });
        }
        if let Err(error) = sync_tree(&temporary) {
            let _ = fs::remove_dir_all(&temporary);
            return Err(error.into());
        }
        if let Err(error) = fs::rename(&temporary, &final_directory) {
            let _ = fs::remove_dir_all(&temporary);
            return Err(error.into());
        }
        sync_directory(&self.root)?;

        let marker = LayerMarker {
            schema_version: 1,
            digest: report.digest,
            media_type: descriptor.media_type.clone(),
            diff_id: expected_diff_id.to_string(),
            compressed_bytes: report.compressed_bytes,
            expanded_bytes: report.expanded_bytes,
            entries: report.entries,
            whiteouts: report.whiteouts,
            whiteout_entries: report.whiteout_entries,
            extractor_version: LAYER_FORMAT_VERSION,
            ownership_map_digest: self.ownership.fingerprint().to_owned(),
        };
        write_marker_atomic(&self.root, &final_marker, &marker)?;
        Ok(marker)
    }

    /// Reconcile crash leftovers. Temporary and stale directories are removed;
    /// digest directories without valid markers are quarantined and deleted.
    pub fn recover(&self) -> Result<usize, LayerStoreError> {
        let _local = self.local_lock.lock().map_err(|_| LayerStoreError::UnsafePath("layer lock poisoned".into()))?;
        let _file_lock = self.lock_store()?;
        let mut repaired = 0usize;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let metadata = fs::symlink_metadata(&path)?;
            if name.starts_with(".tmp-") || name.starts_with(".stale-") || name.starts_with(".marker-") {
                remove_object(&path, &metadata)?;
                repaired += 1;
                continue;
            }
            if let Some(hex) = name.strip_suffix(".done") {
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

    /// Retain only the given verified digests. Unknown filesystem entries are
    /// never recursively deleted by garbage collection.
    pub fn retain(&self, keep: &BTreeSet<sovereign_runtime_image::Digest>) -> Result<usize, LayerStoreError> {
        let _local = self.local_lock.lock().map_err(|_| LayerStoreError::UnsafePath("layer lock poisoned".into()))?;
        let _file_lock = self.lock_store()?;
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !valid_digest_hex(name) { continue; }
            let digest = sovereign_runtime_image::Digest::parse(&format!("sha256:{name}"))?;
            if keep.contains(&digest) { continue; }
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(LayerStoreError::UnsafePath(format!("refusing to remove non-directory layer object {}", path.display())));
            }
            fs::remove_dir_all(&path)?;
            let marker = marker_path(&self.root, &digest);
            if fs::symlink_metadata(&marker).is_ok() { remove_file_or_symlink(&marker)?; }
            removed += 1;
        }
        sync_directory(&self.root)?;
        Ok(removed)
    }

    /// Load validated metadata for a completed layer.
    pub fn marker(&self, digest: &sovereign_runtime_image::Digest) -> Result<LayerMarker, LayerStoreError> {
        if !self.is_present(digest) {
            return Err(LayerStoreError::UnsafePath(format!("layer {digest} is not installed or its marker is invalid")));
        }
        read_marker(&marker_path(&self.root, digest))
    }

    /// Return a count and logical byte estimate for completed layers.
    pub fn status(&self) -> Result<LayerStoreStatus, LayerStoreError> {
        let mut count = 0usize;
        let mut bytes = 0u64;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !valid_digest_hex(name) { continue; }
            let digest = sovereign_runtime_image::Digest::parse(&format!("sha256:{name}"))?;
            if !self.is_present(&digest) { continue; }
            count += 1;
            bytes = bytes.saturating_add(tree_logical_bytes(&entry.path())?);
        }
        Ok(LayerStoreStatus { layer_count: count, logical_bytes: bytes })
    }

    fn lock_store(&self) -> Result<File, LayerStoreError> {
        let path = self.root.join("layers.lock");
        let file = OpenOptions::new().read(true).write(true).create(true).mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(LayerStoreError::UnsafePath("layers.lock must be a private regular file".into()));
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

fn marker_path(root: &Path, digest: &sovereign_runtime_image::Digest) -> PathBuf {
    root.join(format!("{}.done", digest.hex()))
}

fn read_marker(path: &Path) -> Result<LayerMarker, LayerStoreError> {
    let mut file = OpenOptions::new().read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(LayerStoreError::UnsafePath(format!("marker {} must be a private regular file", path.display())));
    }
    if metadata.len() > MAX_LAYER_MARKER_BYTES {
        return Err(LayerStoreError::CorruptMarker(format!("marker {} exceeds {} bytes", path.display(), MAX_LAYER_MARKER_BYTES)));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    Read::by_ref(&mut file).take(MAX_LAYER_MARKER_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LAYER_MARKER_BYTES {
        return Err(LayerStoreError::CorruptMarker(format!("marker {} grew beyond the size limit while being read", path.display())));
    }
    let marker: LayerMarker = serde_json::from_slice(&bytes).map_err(|error| LayerStoreError::CorruptMarker(error.to_string()))?;
    if marker.schema_version != 1 || marker.extractor_version != LAYER_FORMAT_VERSION {
        return Err(LayerStoreError::CorruptMarker("unsupported marker or extractor version".into()));
    }
    if sovereign_runtime_image::Digest::parse(&marker.diff_id).is_err() {
        return Err(LayerStoreError::CorruptMarker("layer DiffID is malformed".into()));
    }
    if marker.whiteouts != marker.whiteout_entries.len() {
        return Err(LayerStoreError::CorruptMarker("whiteout count does not match whiteout metadata".into()));
    }
    for whiteout in &marker.whiteout_entries {
        let (path, may_be_empty) = match whiteout {
            LayerWhiteout::Remove { path } => (path, false),
            LayerWhiteout::Opaque { path } => (path, true),
        };
        if (!may_be_empty && path.as_os_str().is_empty())
            || path.is_absolute()
            || path.components().any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
            || path.as_os_str().as_bytes().contains(&0)
            || path.as_os_str().as_bytes().len() > 4096
        {
            return Err(LayerStoreError::CorruptMarker("whiteout path is not a safe relative path".into()));
        }
    }
    if marker.ownership_map_digest.len() != 64 || !marker.ownership_map_digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(LayerStoreError::CorruptMarker("ownership map digest is malformed".into()));
    }
    let digest = sovereign_runtime_image::Digest::parse(&marker.digest)
        .map_err(|error| LayerStoreError::CorruptMarker(error.to_string()))?;
    if digest.hex() != path.file_stem().and_then(|s| s.to_str()).unwrap_or_default() {
        return Err(LayerStoreError::CorruptMarker("marker digest does not match its filename".into()));
    }
    Ok(marker)
}

fn write_marker_atomic(root: &Path, destination: &Path, marker: &LayerMarker) -> Result<(), LayerStoreError> {
    let temporary = root.join(format!(".marker-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<(), LayerStoreError> {
        let bytes = serde_json::to_vec(marker).map_err(|error| LayerStoreError::CorruptMarker(error.to_string()))?;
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

fn ensure_directory(path: &Path) -> Result<PathBuf, LayerStoreError> {
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::CurDir | Component::ParentDir)) {
        return Err(LayerStoreError::UnsafePath("layer store path must be absolute and normalized".into()));
    }
    let mut current = PathBuf::from("/");
    for component in path.components() {
        if let Component::Normal(name) = component {
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(LayerStoreError::UnsafePath(format!("{} is not a real directory", current.display()))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?;
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(LayerStoreError::UnsafePath("layer store root is not a real directory".into()));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(path.to_path_buf())
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn sync_tree(root: &Path) -> io::Result<()> {
    // syncfs flushes files and directories even when image metadata has made
    // some paths non-traversable to the broker's unprivileged filesystem walker.
    let directory = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW).open(root)?;
    // SAFETY: directory is a live descriptor for the filesystem being synchronized.
    if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 { return Err(io::Error::last_os_error()); }
    directory.sync_all()
}

fn tree_logical_bytes(root: &Path) -> io::Result<u64> {
    let mut bytes = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() { continue; }
        if metadata.is_dir() { bytes = bytes.saturating_add(tree_logical_bytes(&path)?); }
        else if metadata.is_file() { bytes = bytes.saturating_add(metadata.len()); }
    }
    Ok(bytes)
}

fn quarantine_and_remove(root: &Path, path: &Path) -> Result<(), LayerStoreError> {
    let metadata = fs::symlink_metadata(path)?;
    let stale = root.join(format!(".stale-{}", Uuid::new_v4()));
    fs::rename(path, &stale)?;
    sync_directory(root)?;
    remove_object(&stale, &metadata)?;
    Ok(())
}

fn remove_object(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    if metadata.file_type().is_symlink() || metadata.is_file() {
        fs::remove_file(path)
    } else if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn remove_file_or_symlink(path: &Path) -> Result<(), LayerStoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        return Err(LayerStoreError::UnsafePath(format!("refusing to unlink directory as marker: {}", path.display())));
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

    fn test_mapping() -> UserNamespaceMapping {
        use sovereign_runtime_api::{IdMapping, SetgroupsPolicy};
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: if uid == 0 { 100_000 } else { uid }, length: 1 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: if gid == 0 { 200_000 } else { gid }, length: 1 }],
            setgroups: SetgroupsPolicy::Deny,
        }
    }

    fn open_store(path: impl AsRef<Path>) -> LayerStore {
        LayerStore::open(path, test_mapping()).unwrap()
    }

    fn digest(byte: char) -> sovereign_runtime_image::Digest {
        sovereign_runtime_image::Digest::parse(&format!("sha256:{}", byte.to_string().repeat(64))).unwrap()
    }

    #[test]
    fn incomplete_layer_is_never_reported_present_and_recovery_removes_it() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_store(temp.path().join("layers"));
        let digest = digest('a');
        fs::create_dir(store.layer_path(&digest)).unwrap();
        assert!(!store.is_present(&digest));
        assert_eq!(store.recover().unwrap(), 1);
        assert!(!store.layer_path(&digest).exists());
    }

    #[test]
    fn valid_marker_is_required_and_must_match_digest() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_store(temp.path().join("layers"));
        let digest = digest('b');
        fs::create_dir(store.layer_path(&digest)).unwrap();
        let marker = LayerMarker {
            schema_version: 1, digest: digest.to_string(), media_type: "application/vnd.oci.image.layer.v1.tar".into(),
            diff_id: digest.to_string(),
            compressed_bytes: 100, expanded_bytes: 1000, entries: 2, whiteouts: 0, whiteout_entries: Vec::new(),
            extractor_version: LAYER_FORMAT_VERSION, ownership_map_digest: store.ownership_map_digest().to_owned(),
        };
        write_marker_atomic(store.root(), &marker_path(store.root(), &digest), &marker).unwrap();
        assert!(store.is_present(&digest));
        fs::write(marker_path(store.root(), &digest), br#"{"schema_version":1,"digest":"sha256:bad"}"#).unwrap();
        assert!(!store.is_present(&digest));
    }

    #[test]
    fn marker_reader_rejects_oversized_files_and_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let oversized = temp.path().join("oversized.done");
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&oversized).unwrap();
        file.set_len(MAX_LAYER_MARKER_BYTES + 1).unwrap();
        drop(file);
        assert!(matches!(read_marker(&oversized), Err(LayerStoreError::CorruptMarker(_))));

        let target = temp.path().join("target");
        fs::write(&target, b"{}" ).unwrap();
        let link = temp.path().join("linked.done");
        symlink(&target, &link).unwrap();
        assert!(matches!(read_marker(&link), Err(LayerStoreError::Io(_))));
    }

    #[test]
    fn retain_deletes_only_unreferenced_digest_directories() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_store(temp.path().join("layers"));
        let keep = digest('c');
        let remove = digest('d');
        for value in [&keep, &remove] {
            fs::create_dir(store.layer_path(value)).unwrap();
            let marker = LayerMarker {
                schema_version: 1, digest: value.to_string(), media_type: "application/vnd.oci.image.layer.v1.tar".into(),
                diff_id: value.to_string(),
                compressed_bytes: 1, expanded_bytes: 1, entries: 1, whiteouts: 0, whiteout_entries: Vec::new(),
                extractor_version: LAYER_FORMAT_VERSION,
                ownership_map_digest: store.ownership_map_digest().to_owned(),
            };
            write_marker_atomic(store.root(), &marker_path(store.root(), value), &marker).unwrap();
        }
        let mut set = BTreeSet::new();
        set.insert(keep.clone());
        assert_eq!(store.retain(&set).unwrap(), 1);
        assert!(store.is_present(&keep));
        assert!(!store.layer_path(&remove).exists());
    }
}
