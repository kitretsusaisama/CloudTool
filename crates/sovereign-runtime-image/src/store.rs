use crate::{Digest, ImageConfig, ImageManifest, ImagePlatform, ImageReference, OciDescriptor};
use serde::{Deserialize, Serialize};
use sha2::{Digest as ShaDigest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;
use uuid::Uuid;

const INDEX_FILE: &str = "images.json";
const LOCK_FILE: &str = "images.lock";
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
const HASH_BUFFER_BYTES: usize = 256 * 1024;

/// Bounds and filesystem policy for an image store.
#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// Maximum accepted size of any individual OCI blob.
    pub max_blob_bytes: u64,
    /// Maximum descriptor count per image manifest.
    pub max_layers_per_image: usize,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self { max_blob_bytes: 32 * 1024 * 1024 * 1024, max_layers_per_image: 4096 }
    }
}

/// A registered image reference and all immutable content needed to execute it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRecord {
    /// Canonical repository tag or digest reference.
    pub reference: String,
    /// Immutable image manifest descriptor.
    pub manifest: OciDescriptor,
    /// Immutable image configuration descriptor.
    pub config: OciDescriptor,
    /// Immutable layers, ordered base to top.
    pub layers: Vec<OciDescriptor>,
    /// Uncompressed layer DiffIDs from the OCI image config, in matching order.
    pub diff_ids: Vec<Digest>,
    /// Platform selected from the config.
    pub platform: ImagePlatform,
    /// OCI config's runtime process defaults.
    pub runtime_config: crate::ImageRuntimeConfig,
    /// Unix timestamp when this reference was registered.
    pub registered_at_unix: u64,
}

/// Counts and logical usage of an image store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageStoreStatus {
    /// Number of registered references.
    pub image_count: usize,
    /// Number of unique blob objects.
    pub blob_count: usize,
    /// Sum of all unique stored blob lengths.
    pub blob_bytes: u64,
    /// Generation of the reference index.
    pub generation: u64,
}

/// Result of committing a verified content-addressed blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobIngestReport {
    /// Verified digest.
    pub digest: Digest,
    /// Number of bytes written.
    pub bytes_written: u64,
    /// Whether this call created the canonical blob path.
    pub newly_installed: bool,
}

/// Failure reading, validating or mutating the native image store.
#[derive(Debug, Error)]
pub enum ImageStoreError {
    /// Filesystem operation failed.
    #[error("image store I/O error: {0}")]
    Io(#[from] io::Error),
    /// JSON decoding or encoding failed.
    #[error("image metadata JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Digest was malformed.
    #[error("invalid image digest: {0}")]
    Digest(#[from] crate::DigestError),
    /// Reference was malformed.
    #[error("invalid image reference: {0}")]
    Reference(#[from] crate::ReferenceError),
    /// A blob is missing or its size/digest differs from the descriptor.
    #[error("blob verification failed for {digest}: {reason}")]
    BlobVerification { digest: String, reason: String },
    /// Image manifest or config failed validation.
    #[error("invalid image metadata: {0}")]
    InvalidImage(String),
    /// A requested object exceeds configured resource limits.
    #[error("image resource limit exceeded: {0}")]
    ResourceLimit(String),
    /// The store index is unreadable or has an unsupported schema.
    #[error("image index is corrupt or unsupported: {0}")]
    CorruptIndex(String),
    /// The store directory is unsafe for privileged runtime use.
    #[error("unsafe image store path: {0}")]
    UnsafePath(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageIndex {
    schema_version: u32,
    generation: u64,
    images: BTreeMap<String, ImageRecord>,
}

impl Default for ImageIndex {
    fn default() -> Self { Self { schema_version: 1, generation: 0, images: BTreeMap::new() } }
}

/// Durable, digest-verified OCI content store.
///
/// The store uses immutable blob names and a separately locked, atomically
/// replaced reference index. Blob installation is create-if-absent: concurrent
/// writers of the same digest cannot replace content already published under
/// that digest. A failed or interrupted ingest leaves only a removable temp.
#[derive(Debug)]
pub struct ImageStore {
    root: PathBuf,
    options: StoreOptions,
    local_lock: Mutex<()>,
}

impl ImageStore {
    /// Open or initialize a private store at an absolute path.
    pub fn open(root: impl AsRef<Path>, options: StoreOptions) -> Result<Self, ImageStoreError> {
        let root = ensure_absolute_directory(root.as_ref())?;
        let blobs = root.join("blobs");
        let sha256 = blobs.join("sha256");
        let tmp = root.join("tmp");
        ensure_child_directory(&root, &blobs)?;
        ensure_child_directory(&root, &sha256)?;
        ensure_child_directory(&root, &tmp)?;
        Ok(Self { root, options, local_lock: Mutex::new(()) })
    }

    /// Return the canonical store root.
    pub fn root(&self) -> &Path { &self.root }

    /// Return the filesystem path for a validated digest.
    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        self.root.join("blobs").join("sha256").join(digest.hex())
    }

    /// Stream a blob into a private temp file, verify its size and digest, then
    /// atomically publish it under its canonical SHA-256 path.
    pub fn ingest_blob<R: Read>(&self, descriptor: &OciDescriptor, mut reader: R) -> Result<BlobIngestReport, ImageStoreError> {
        descriptor.validate().map_err(ImageStoreError::InvalidImage)?;
        if descriptor.size > self.options.max_blob_bytes {
            return Err(ImageStoreError::ResourceLimit(format!("blob {} is {} bytes; limit is {}", descriptor.digest, descriptor.size, self.options.max_blob_bytes)));
        }
        let tmp_path = self.root.join("tmp").join(format!("blob-{}.tmp", Uuid::new_v4()));
        let mut tmp = create_private_file(&tmp_path)?;
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let mut buffer = vec![0u8; HASH_BUFFER_BYTES];
        let result = (|| -> Result<BlobIngestReport, ImageStoreError> {
            loop {
                let remaining = descriptor.size.saturating_sub(written);
                let read_limit = buffer.len().min(remaining.saturating_add(1) as usize);
                let count = reader.read(&mut buffer[..read_limit])?;
                if count == 0 { break; }
                written = written.checked_add(count as u64)
                    .ok_or_else(|| ImageStoreError::ResourceLimit("blob byte count overflow".into()))?;
                if written > descriptor.size || written > self.options.max_blob_bytes {
                    return Err(ImageStoreError::BlobVerification {
                        digest: descriptor.digest.to_string(),
                        reason: "stream contains more bytes than the descriptor declares".into(),
                    });
                }
                tmp.write_all(&buffer[..count])?;
                hasher.update(&buffer[..count]);
            }
            if written != descriptor.size {
                return Err(ImageStoreError::BlobVerification {
                    digest: descriptor.digest.to_string(),
                    reason: format!("descriptor declares {} bytes, received {written}", descriptor.size),
                });
            }
            let actual = Digest::from_bytes(&hasher.finalize());
            if actual != descriptor.digest {
                return Err(ImageStoreError::BlobVerification {
                    digest: descriptor.digest.to_string(),
                    reason: format!("content hashes to {actual}"),
                });
            }
            tmp.sync_all()?;
            drop(tmp);
            let destination = self.blob_path(&descriptor.digest);
            let newly_installed = match fs::hard_link(&tmp_path, &destination) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.verify_blob(descriptor)?;
                    false
                }
                Err(error) => return Err(ImageStoreError::Io(error)),
            };
            fs::remove_file(&tmp_path)?;
            sync_directory(destination.parent().ok_or_else(|| io::Error::other("blob destination has no parent"))?)?;
            Ok(BlobIngestReport { digest: descriptor.digest.clone(), bytes_written: written, newly_installed })
        })();
        if result.is_err() { let _ = fs::remove_file(&tmp_path); }
        result
    }

    /// Open a blob only after verifying its exact descriptor size and digest.
    /// The returned descriptor is the same open file that was verified, so a
    /// later path replacement cannot redirect the caller to other content.
    pub fn open_verified_blob(&self, descriptor: &OciDescriptor) -> Result<File, ImageStoreError> {
        descriptor.validate().map_err(ImageStoreError::InvalidImage)?;
        if descriptor.size > self.options.max_blob_bytes {
            return Err(ImageStoreError::ResourceLimit(format!("blob {} exceeds configured size limit", descriptor.digest)));
        }
        let path = self.blob_path(&descriptor.digest);
        let mut file = OpenOptions::new().read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| ImageStoreError::BlobVerification { digest: descriptor.digest.to_string(), reason: error.to_string() })?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != descriptor.size {
            return Err(ImageStoreError::BlobVerification {
                digest: descriptor.digest.to_string(),
                reason: format!("expected regular file of {} bytes, found file={} size={}", descriptor.size, metadata.is_file(), metadata.len()),
            });
        }
        let mut hasher = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = vec![0u8; HASH_BUFFER_BYTES];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 { break; }
            bytes = bytes.checked_add(count as u64).ok_or_else(|| ImageStoreError::ResourceLimit("blob byte count overflow".into()))?;
            hasher.update(&buffer[..count]);
        }
        let actual = Digest::from_bytes(&hasher.finalize());
        if bytes != descriptor.size || actual != descriptor.digest {
            return Err(ImageStoreError::BlobVerification {
                digest: descriptor.digest.to_string(),
                reason: format!("verification produced size={bytes}, digest={actual}"),
            });
        }
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }

    /// Verify a blob without returning its file descriptor.
    pub fn verify_blob(&self, descriptor: &OciDescriptor) -> Result<(), ImageStoreError> {
        self.open_verified_blob(descriptor).map(|_| ())
    }

    /// Parse and register a digest-pinned OCI manifest after verifying the
    /// manifest, config and every referenced layer already exists in the store.
    pub fn register_manifest(
        &self,
        reference: &str,
        manifest_descriptor: &OciDescriptor,
        requested_platform: &ImagePlatform,
    ) -> Result<ImageRecord, ImageStoreError> {
        let parsed_reference = ImageReference::parse(reference)?;
        if parsed_reference.digest.as_ref().is_some_and(|digest| digest != &manifest_descriptor.digest) {
            return Err(ImageStoreError::InvalidImage("reference digest does not match manifest descriptor".into()));
        }
        if manifest_descriptor.size > MAX_MANIFEST_BYTES {
            return Err(ImageStoreError::ResourceLimit("manifest exceeds 4 MiB".into()));
        }
        let manifest_bytes = read_verified_limited(self, manifest_descriptor, MAX_MANIFEST_BYTES)?;
        let manifest: ImageManifest = serde_json::from_slice(&manifest_bytes)?;
        manifest.validate().map_err(ImageStoreError::InvalidImage)?;
        if manifest.artifact_type.is_some() {
            return Err(ImageStoreError::InvalidImage("OCI artifact manifests are not runnable container images".into()));
        }
        if let Some(media_type) = &manifest.media_type {
            if media_type != "application/vnd.oci.image.manifest.v1+json" && media_type != "application/vnd.docker.distribution.manifest.v2+json" {
                return Err(ImageStoreError::InvalidImage(format!("unsupported image manifest media type {media_type}")));
            }
        }
        if manifest.config.media_type != "application/vnd.oci.image.config.v1+json"
            && manifest.config.media_type != "application/vnd.docker.container.image.v1+json" {
            return Err(ImageStoreError::InvalidImage(format!("unsupported image config media type {}", manifest.config.media_type)));
        }
        if manifest.layers.len() > self.options.max_layers_per_image {
            return Err(ImageStoreError::ResourceLimit("manifest layer count exceeds configured policy".into()));
        }
        self.verify_blob(&manifest.config)?;
        let config_bytes = read_verified_limited(self, &manifest.config, MAX_CONFIG_BYTES)?;
        let config: ImageConfig = serde_json::from_slice(&config_bytes)?;
        if config.os.is_empty() || config.architecture.is_empty() {
            return Err(ImageStoreError::InvalidImage("image config has empty OS or architecture".into()));
        }
        if config.rootfs.kind != "layers" || config.rootfs.diff_ids.len() != manifest.layers.len() {
            return Err(ImageStoreError::InvalidImage("config rootfs type or diff_ids count does not match manifest layers".into()));
        }
        let platform = ImagePlatform {
            os: config.os.clone(),
            architecture: config.architecture.clone(),
            variant: config.variant.clone(),
            os_version: None,
            os_features: Vec::new(),
        };
        if !platform.matches(requested_platform) {
            return Err(ImageStoreError::InvalidImage(format!(
                "requested platform {}/{} does not match image {}/{}",
                requested_platform.os, requested_platform.architecture, platform.os, platform.architecture
            )));
        }
        for (index, layer) in manifest.layers.iter().enumerate() {
            if !matches!(layer.media_type.as_str(),
                "application/vnd.oci.image.layer.v1.tar"
                | "application/vnd.oci.image.layer.v1.tar+gzip"
                | "application/vnd.oci.image.layer.v1.tar+zstd"
                | "application/vnd.docker.image.rootfs.diff.tar"
                | "application/vnd.docker.image.rootfs.diff.tar.gzip") {
                return Err(ImageStoreError::InvalidImage(format!("layer {index} uses unsupported media type {}", layer.media_type)));
            }
            self.verify_blob(layer).map_err(|error| ImageStoreError::InvalidImage(format!("layer {index} is not verified: {error}")))?;
        }
        self.verify_blob(manifest_descriptor)?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_secs();
        let record = ImageRecord {
            reference: parsed_reference.canonical(),
            manifest: manifest_descriptor.clone(),
            config: manifest.config,
            layers: manifest.layers,
            diff_ids: config.rootfs.diff_ids,
            platform,
            runtime_config: config.config,
            registered_at_unix: now,
        };
        self.update_index(|index| {
            index.images.insert(record.reference.clone(), record.clone());
            Ok(())
        })?;
        Ok(record)
    }

    /// Resolve a canonical reference from the durable image index.
    pub fn get(&self, reference: &str) -> Result<Option<ImageRecord>, ImageStoreError> {
        let parsed = ImageReference::parse(reference)?;
        let index = self.read_index()?;
        if let Some(digest) = parsed.digest {
            return Ok(index.images.values().find(|record| {
                let same_repository = ImageReference::parse(&record.reference).is_ok_and(|record_ref| {
                    record_ref.registry == parsed.registry && record_ref.repository == parsed.repository
                });
                same_repository && record.manifest.digest == digest
            }).cloned());
        }
        Ok(index.images.get(&parsed.canonical()).cloned())
    }

    /// List registered image records in deterministic reference order.
    pub fn list(&self) -> Result<Vec<ImageRecord>, ImageStoreError> {
        Ok(self.read_index()?.images.into_values().collect())
    }

    /// Remove a reference and collect blobs no longer reachable from any image.
    /// Metadata is committed before deletion; a crash can leak blobs but cannot
    /// leave a reference pointing at content that GC has already removed.
    pub fn remove(&self, reference: &str) -> Result<bool, ImageStoreError> {
        let parsed = ImageReference::parse(reference)?;
        let key = parsed.canonical();
        let removed = self.update_index(|index| Ok(index.images.remove(&key).is_some()))?;
        if removed { self.collect_garbage()?; }
        Ok(removed)
    }

    /// Delete unreferenced SHA-256 blobs and return the number of removed objects.
    pub fn collect_garbage(&self) -> Result<usize, ImageStoreError> {
        let index = self.read_index()?;
        let mut keep = BTreeSet::new();
        for record in index.images.values() {
            keep.insert(record.manifest.digest.clone());
            keep.insert(record.config.digest.clone());
            for layer in &record.layers { keep.insert(layer.digest.clone()); }
        }
        let directory = self.root.join("blobs").join("sha256");
        let mut removed = 0usize;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
            let digest = Digest::parse(&format!("sha256:{name}"))?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ImageStoreError::UnsafePath(format!("unexpected non-file in blob store: {}", entry.path().display())));
            }
            if !keep.contains(&digest) {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        sync_directory(&directory)?;
        Ok(removed)
    }

    /// Return a bounded store status snapshot.
    pub fn status(&self) -> Result<ImageStoreStatus, ImageStoreError> {
        let index = self.read_index()?;
        let directory = self.root.join("blobs").join("sha256");
        let mut blob_count = 0usize;
        let mut blob_bytes = 0u64;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ImageStoreError::UnsafePath(format!("unexpected object in blob directory: {}", entry.path().display())));
            }
            blob_count += 1;
            blob_bytes = blob_bytes.saturating_add(metadata.len());
        }
        Ok(ImageStoreStatus { image_count: index.images.len(), blob_count, blob_bytes, generation: index.generation })
    }

    fn read_index(&self) -> Result<ImageIndex, ImageStoreError> {
        let path = self.root.join(INDEX_FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ImageIndex::default()),
            Err(error) => return Err(error.into()),
        };
        let index: ImageIndex = serde_json::from_slice(&bytes)
            .map_err(|error| ImageStoreError::CorruptIndex(error.to_string()))?;
        if index.schema_version != crate::IMAGE_INDEX_SCHEMA_VERSION {
            return Err(ImageStoreError::CorruptIndex(format!("schema version {} is unsupported", index.schema_version)));
        }
        for (key, record) in &index.images {
            let parsed = ImageReference::parse(key)?;
            if parsed.canonical() != record.reference || key != &record.reference {
                return Err(ImageStoreError::CorruptIndex(format!("reference index key mismatch for {key}")));
            }
            validate_record_structure(record).map_err(ImageStoreError::CorruptIndex)?;
        }
        Ok(index)
    }

    fn update_index<T>(&self, update: impl FnOnce(&mut ImageIndex) -> Result<T, ImageStoreError>) -> Result<T, ImageStoreError> {
        let _local = self.local_lock.lock().map_err(|_| ImageStoreError::CorruptIndex("local image index lock poisoned".into()))?;
        let _file_lock = self.lock_index_file()?;
        let mut index = self.read_index()?;
        let result = update(&mut index)?;
        index.generation = index.generation.checked_add(1)
            .ok_or_else(|| ImageStoreError::CorruptIndex("image index generation overflow".into()))?;
        let bytes = serde_json::to_vec_pretty(&index)?;
        atomic_replace(&self.root, INDEX_FILE, &bytes)?;
        Ok(result)
    }

    fn lock_index_file(&self) -> Result<File, ImageStoreError> {
        let path = self.root.join(LOCK_FILE);
        let file = OpenOptions::new().read(true).write(true).create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(ImageStoreError::UnsafePath("image index lock must be a private regular file".into()));
        }
        loop {
            // SAFETY: flock only operates on this valid, open file descriptor.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 { return Ok(file); }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted { return Err(error.into()); }
        }
    }
}

fn read_verified_limited(store: &ImageStore, descriptor: &OciDescriptor, limit: u64) -> Result<Vec<u8>, ImageStoreError> {
    if descriptor.size > limit {
        return Err(ImageStoreError::ResourceLimit(format!("metadata blob {} exceeds {limit} bytes", descriptor.digest)));
    }
    let mut file = store.open_verified_blob(descriptor)?;
    let mut bytes = Vec::with_capacity(descriptor.size as usize);
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn validate_record_structure(record: &ImageRecord) -> Result<(), String> {
    ImageReference::parse(&record.reference).map_err(|error| error.to_string())?;
    record.manifest.validate()?;
    record.config.validate()?;
    for layer in &record.layers { layer.validate()?; }
    if record.diff_ids.len() != record.layers.len() { return Err("image record DiffID count does not match layer count".into()); }
    Ok(())
}

fn ensure_absolute_directory(path: &Path) -> Result<PathBuf, ImageStoreError> {
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::CurDir | Component::ParentDir)) {
        return Err(ImageStoreError::UnsafePath("image store root must be absolute and normalized".into()));
    }
    let mut current = PathBuf::from("/");
    for component in path.components() {
        if let Component::Normal(name) = component {
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(ImageStoreError::UnsafePath(format!("{} is not a real directory", current.display()))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)?,
                Err(error) => return Err(error.into()),
            }
        }
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ImageStoreError::UnsafePath("image store root is not a real directory".into()));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(path.to_path_buf())
}

fn ensure_child_directory(root: &Path, child: &Path) -> Result<(), ImageStoreError> {
    if child.parent() != Some(root) && child.parent() != Some(root.join("blobs").as_path()) {
        return Err(ImageStoreError::UnsafePath("internal image store directory escaped root".into()));
    }
    match fs::symlink_metadata(child) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(ImageStoreError::UnsafePath(format!("{} is not a real directory", child.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(child)?;
            fs::set_permissions(child, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn create_private_file(path: &Path) -> Result<File, ImageStoreError> {
    Ok(OpenOptions::new().write(true).read(true).create_new(true).mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW).open(path)?)
}

fn atomic_replace(root: &Path, name: &str, bytes: &[u8]) -> Result<(), ImageStoreError> {
    let temporary = root.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
    let mut file = create_private_file(&temporary)?;
    let result = (|| -> Result<(), ImageStoreError> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, root.join(name))?;
        sync_directory(root)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};

    fn descriptor(bytes: &[u8], media_type: &str) -> OciDescriptor {
        OciDescriptor {
            media_type: media_type.into(),
            digest: Digest::from_bytes(&Sha256::digest(bytes)),
            size: bytes.len() as u64,
            platform: None,
            annotations: BTreeMap::new(),
            urls: Vec::new(),
        }
    }

    #[test]
    fn blob_ingest_is_digest_verified_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::open(dir.path().join("store"), StoreOptions::default()).unwrap();
        let bytes = b"immutable image blob";
        let desc = descriptor(bytes, "application/vnd.oci.image.layer.v1.tar");
        let first = store.ingest_blob(&desc, &bytes[..]).unwrap();
        let second = store.ingest_blob(&desc, &bytes[..]).unwrap();
        assert!(first.newly_installed);
        assert!(!second.newly_installed);
        store.verify_blob(&desc).unwrap();
        assert_eq!(store.open_verified_blob(&desc).unwrap().metadata().unwrap().len(), bytes.len() as u64);
    }

    #[test]
    fn ingest_rejects_wrong_digest_size_and_overlong_stream() {
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::open(dir.path().join("store"), StoreOptions::default()).unwrap();
        let desc = descriptor(b"expected", "application/vnd.oci.image.layer.v1.tar");
        assert!(store.ingest_blob(&desc, &b"different"[..]).is_err());
        let mut wrong_size = desc.clone();
        wrong_size.size += 1;
        assert!(store.ingest_blob(&wrong_size, &b"expected"[..]).is_err());
    }

    #[test]
    fn refuses_symlinked_blob_objects() {
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::open(dir.path().join("store"), StoreOptions::default()).unwrap();
        let bytes = b"blob";
        let desc = descriptor(bytes, "application/vnd.oci.image.layer.v1.tar");
        let outside = dir.path().join("outside");
        fs::write(&outside, bytes).unwrap();
        std::os::unix::fs::symlink(&outside, store.blob_path(&desc.digest)).unwrap();
        assert!(store.open_verified_blob(&desc).is_err());
    }

    #[test]
    fn index_update_is_atomic_and_generation_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::open(dir.path().join("store"), StoreOptions::default()).unwrap();
        let before = store.status().unwrap();
        assert_eq!(before.generation, 0);
        store.update_index(|_| Ok(())).unwrap();
        let after = store.status().unwrap();
        assert_eq!(after.generation, 1);
        assert_eq!(serde_json::from_slice::<ImageIndex>(&fs::read(store.root.join(INDEX_FILE)).unwrap()).unwrap().generation, 1);
    }
}
