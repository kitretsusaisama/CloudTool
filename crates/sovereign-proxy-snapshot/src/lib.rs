//! Private, encrypted rollback snapshots for remote proxy transactions.
//!
//! The store is intentionally host-local and Linux-oriented. It uses a pinned
//! directory descriptor, `openat(O_NOFOLLOW)`, private file modes, an
//! authenticated XChaCha20-Poly1305 envelope, atomic publication, file fsync,
//! and directory fsync. A snapshot is addressed by the pair
//! `(operation_id, snapshot_id)`; both UUIDs are authenticated as AEAD
//! associated data so renaming or transplanting a blob fails closed.
//!
//! Key lifecycle is external. A [`SnapshotKeyProvider`] must supply the active
//! 256-bit key for writes and historical keys by key ID for reads. There is no
//! plaintext or implicit-key mode. Callers must persist the returned digest
//! and snapshot ID into the remote-proxy journal only after `put` succeeds.
//!
//! [`persist_prepared_with_snapshot`] holds the host maintenance lock across
//! durable blob publication and the journal pin. [`RemoteProxyCoordinator`]
//! orchestrates intent, prepare, commit, compensation from a still-Prepared
//! journal row, and restart reconciliation over an authenticated host-controller
//! port. Concrete engine adapters and their mTLS transport remain separate.
//! Lower-level synchronous filesystem methods must run on a bounded blocking
//! pool when called from Tokio.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use std::{
    collections::HashSet,
    ffi::{CString, OsStr},
    fs::{self, File},
    io::{self, Read, Write},
    os::{fd::{AsRawFd, FromRawFd, OwnedFd}, unix::{ffi::OsStrExt, fs::MetadataExt}},
    path::{Component, Path},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use sovereign_core::{
    error::AppError,
    ports::{
        RemoteProxyJournalLease, RemoteProxyJournalPort, RemoteProxyJournalRecord,
        RemoteProxyReceipt, RemoteProxyTransaction,
    },
};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"SVPXSNAP";
const FORMAT_VERSION: u16 = 1;
const NONCE_BYTES: usize = 24;
const DIGEST_BYTES: usize = 32;
const AEAD_TAG_BYTES: usize = 16;
const FIXED_HEADER_BYTES: usize = 8 + 2 + 2 + NONCE_BYTES + 8 + DIGEST_BYTES;
const MAX_KEY_ID_BYTES: usize = 64;
const MIN_SNAPSHOT_BYTES: u64 = 0;
const MAX_CONFIGURED_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;
/// Default per-invocation deletion budget recommended for host maintenance jobs.
pub const DEFAULT_GC_LIMIT: usize = 256;
/// Absolute maximum number of snapshot/temporary entries deleted by one GC call.
pub const MAX_GC_LIMIT: usize = 1024;
const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

/// Snapshot-store failures. Error messages deliberately avoid exposing
/// ciphertext, key material, or captured proxy configuration.
#[derive(Debug, Error)]
pub enum SnapshotStoreError {
    /// Invalid caller-supplied identity, digest, key ID or limit.
    #[error("invalid snapshot store input: {0}")]
    InvalidInput(&'static str),
    /// The requested key is unavailable. This is not a reason to fall back to
    /// plaintext or to a different key.
    #[error("snapshot encryption key unavailable: {0}")]
    KeyUnavailable(String),
    /// A file or authenticated envelope failed a security/integrity check.
    #[error("snapshot integrity or filesystem security check failed: {0}")]
    Integrity(&'static str),
    /// An immutable snapshot identity already contains different bytes.
    #[error("snapshot identity conflict")]
    Conflict,
    /// The requested operation is not supported on this platform.
    #[error("unsupported snapshot-store operation: {0}")]
    Unsupported(&'static str),
    /// Underlying filesystem operation failed.
    #[error("snapshot filesystem operation failed: {0}")]
    Io(#[from] io::Error),
    /// Authenticated encryption or decryption failed.
    #[error("snapshot authenticated encryption failed")]
    Crypto,
    /// The cross-process maintenance lock could not be acquired in time.
    #[error("snapshot maintenance lock acquisition timed out")]
    LockTimeout,
}

/// Stable identity of a rollback snapshot. Both values are required; a
/// snapshot ID alone is not globally unique or sufficient for authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotIdentity {
    /// Remote proxy operation that owns this rollback point.
    pub operation_id: Uuid,
    /// Opaque snapshot UUID stored in the remote-proxy journal.
    pub snapshot_id: Uuid,
}

impl SnapshotIdentity {
    /// Construct and validate an identity.
    pub fn new(operation_id: Uuid, snapshot_id: Uuid) -> Result<Self, SnapshotStoreError> {
        if operation_id.is_nil() || snapshot_id.is_nil() {
            return Err(SnapshotStoreError::InvalidInput("snapshot identity UUIDs must be non-nil"));
        }
        Ok(Self { operation_id, snapshot_id })
    }

    fn file_name(self) -> String {
        format!("{}.{}.snap", self.operation_id, self.snapshot_id)
    }
}

/// Public metadata for a persisted encrypted snapshot. It contains no
/// configuration bytes or encryption key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotDescriptor {
    /// Immutable operation/snapshot identity.
    pub identity: SnapshotIdentity,
    /// SHA-256 of the plaintext snapshot bytes.
    pub plaintext_sha256: String,
    /// Length of the plaintext snapshot bytes.
    pub plaintext_size_bytes: u64,
    /// Key ID used to encrypt this blob; key IDs are not secrets.
    pub encryption_key_id: String,
}

/// Limits enforced before allocation and before any filesystem mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotLimits {
    /// Maximum plaintext bytes in one snapshot.
    pub max_snapshot_bytes: u64,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self { max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES }
    }
}

impl SnapshotLimits {
    /// Validate limits. The hard ceiling prevents configuration from
    /// disabling bounded reads and writes.
    pub fn validate(self) -> Result<Self, SnapshotStoreError> {
        if !(MIN_SNAPSHOT_BYTES..=MAX_CONFIGURED_SNAPSHOT_BYTES).contains(&self.max_snapshot_bytes) {
            return Err(SnapshotStoreError::InvalidInput("max_snapshot_bytes must be at most 64 MiB"));
        }
        Ok(self)
    }

    fn max_envelope_bytes(self) -> u64 {
        self.max_snapshot_bytes
            .saturating_add(FIXED_HEADER_BYTES as u64)
            .saturating_add(MAX_KEY_ID_BYTES as u64)
            .saturating_add(AEAD_TAG_BYTES as u64)
    }
}

/// Zeroizing encryption key material. The key ID is an opaque stable label
/// used for rotation; it must never contain a path or arbitrary metadata.
pub struct SnapshotKeyMaterial {
    key_id: String,
    key: Zeroizing<[u8; 32]>,
}

impl SnapshotKeyMaterial {
    /// Construct key material from a provider-owned 32-byte key.
    pub fn new(key_id: impl Into<String>, key: [u8; 32]) -> Result<Self, SnapshotStoreError> {
        let key_id = key_id.into();
        validate_key_id(&key_id)?;
        Ok(Self { key_id, key: Zeroizing::new(key) })
    }

    /// Key identifier, not key bytes.
    pub fn key_id(&self) -> &str { &self.key_id }
}

/// Host key-management boundary. Implementations should retrieve key material
/// from the host's protected key service or sealed secret store. The snapshot
/// crate never reads keys from environment variables or config files.
pub trait SnapshotKeyProvider: Send + Sync {
    /// Return the current encryption key for new snapshots.
    fn current_key(&self) -> Result<SnapshotKeyMaterial, SnapshotStoreError>;
    /// Return the exact historical key identified by the authenticated blob.
    fn key_by_id(&self, key_id: &str) -> Result<SnapshotKeyMaterial, SnapshotStoreError>;
}

/// Summary of a bounded garbage-collection pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotGcReport {
    /// Directory entries inspected.
    pub examined: usize,
    /// Old, valid, unreferenced encrypted snapshots deleted.
    pub snapshots_deleted: usize,
    /// Expired temporary files left by interrupted writes, deleted.
    pub temporary_files_deleted: usize,
    /// Entries retained because the caller marked them live.
    pub retained: usize,
    /// Malformed names or invalid files skipped without deletion.
    pub skipped: usize,
}

/// Failure while durably pinning a host-local snapshot into the proxy journal.
#[derive(Debug, Error)]
pub enum SnapshotJournalError {
    /// Snapshot encryption, filesystem or lock failure.
    #[error(transparent)]
    Snapshot(#[from] SnapshotStoreError),
    /// Immutable transaction or lease identity failed validation.
    #[error("remote proxy snapshot pin validation failed: {0}")]
    Validation(AppError),
    /// SQLite or another journal adapter rejected the prepared receipt.
    #[error("remote proxy journal rejected the prepared snapshot: {0}")]
    Journal(AppError),
    /// The bounded blocking worker failed before returning its result.
    #[error("snapshot blocking worker failed: {0}")]
    BlockingTask(#[from] tokio::task::JoinError),
}

/// Cross-process exclusive maintenance lease for a single snapshot-store root.
///
/// The lease owns the lock-file descriptor for its full lifetime. Closing or
/// dropping the guard releases the kernel `flock`; the lock file itself is
/// permanent and must never be unlinked while the store is in service.
#[must_use = "hold the maintenance guard across the snapshot and journal reference transaction"]
pub struct SnapshotMaintenanceGuard {
    lock_file: File,
    root_device: u64,
    root_inode: u64,
    lock_device: u64,
    lock_inode: u64,
}

impl std::fmt::Debug for SnapshotMaintenanceGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SnapshotMaintenanceGuard")
            .field("root_device", &self.root_device)
            .field("root_inode", &self.root_inode)
            .finish_non_exhaustive()
    }
}

/// Encrypted host-local rollback snapshot store.
pub struct SnapshotStore {
    root: File,
    key_provider: Arc<dyn SnapshotKeyProvider>,
    limits: SnapshotLimits,
}

impl std::fmt::Debug for SnapshotStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SnapshotStore")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl SnapshotStore {
    /// Open or create a private directory rooted at an absolute, normalized
    /// path. Every path component is opened without following symlinks; the
    /// final directory must be owned by the effective UID and mode 0700 or
    /// stricter. The directory descriptor is retained for all later I/O.
    pub fn open(
        root: impl AsRef<Path>,
        key_provider: Arc<dyn SnapshotKeyProvider>,
        limits: SnapshotLimits,
    ) -> Result<Self, SnapshotStoreError> {
        let limits = limits.validate()?;
        let root = open_private_root(root.as_ref())?;
        Ok(Self { root, key_provider, limits })
    }

    /// Acquire the host-wide snapshot maintenance lock.
    ///
    /// Call this before any snapshot `put`/`delete`, and retain the guard
    /// through the matching journal snapshot-reference commit. For garbage
    /// collection, acquire it before scanning the journal for retained IDs and
    /// keep it through deletion. Independent processes and independently opened
    /// store handles serialize on the same kernel `flock`. The timeout must be
    /// between 1 ms and 30 seconds. Snapshot filesystem calls are synchronous;
    /// Tokio callers must use a bounded blocking pool.
    pub fn lock_maintenance(
        &self,
        timeout: Duration,
    ) -> Result<SnapshotMaintenanceGuard, SnapshotStoreError> {
        if timeout.is_zero() || timeout > Duration::from_secs(30) {
            return Err(SnapshotStoreError::InvalidInput(
                "maintenance lock timeout must be between 1 ms and 30 seconds",
            ));
        }
        let lock_name = cstring_component(".maintenance.lock")?;
        let lock_file = openat_file(
            &self.root,
            &lock_name,
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            FILE_MODE as libc::mode_t,
        )?;
        verify_maintenance_lock_file(&lock_file)?;
        // Make a newly created lock-file directory entry durable before a
        // second process can rely on the stable inode as its lock identity.
        self.root.sync_all()?;

        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: lock_file is a live descriptor for the regular lock file.
            let result = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == libc::EINTR => continue,
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                    if Instant::now() >= deadline {
                        return Err(SnapshotStoreError::LockTimeout);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => return Err(SnapshotStoreError::Io(error)),
            }
        }

        // Revalidate after acquisition. This catches replacement of the
        // directory entry between open and flock and binds the guard to this
        // exact pinned root directory and lock inode.
        verify_maintenance_lock_file(&lock_file)?;
        let root_metadata = self.root.metadata()?;
        let lock_metadata = lock_file.metadata()?;
        Ok(SnapshotMaintenanceGuard {
            lock_file,
            root_device: root_metadata.dev(),
            root_inode: root_metadata.ino(),
            lock_device: lock_metadata.dev(),
            lock_inode: lock_metadata.ino(),
        })
    }

    /// Persist a complete pre-change proxy configuration. `expected_sha256`
    /// must be copied from the validated `Prepared` receipt's
    /// `previous_config_sha256`. The caller must acquire `guard` before this
    /// call and retain it through the corresponding journal `Prepared` commit;
    /// this serializes the snapshot-to-journal pin window against garbage
    /// collection. The file and directory are synced and authenticated-readback
    /// verified before this method returns. Repeating the exact same call is
    /// idempotent; reusing an identity for different bytes fails closed.
    pub fn put(
        &self,
        guard: &SnapshotMaintenanceGuard,
        identity: SnapshotIdentity,
        plaintext: &[u8],
        expected_sha256: &str,
    ) -> Result<SnapshotDescriptor, SnapshotStoreError> {
        self.verify_maintenance_guard(guard)?;
        validate_identity(identity)?;
        validate_sha256(expected_sha256)?;
        if plaintext.len() as u64 > self.limits.max_snapshot_bytes {
            return Err(SnapshotStoreError::InvalidInput("snapshot exceeds configured byte limit"));
        }
        let digest = sha256_hex(plaintext);
        if digest != expected_sha256 {
            return Err(SnapshotStoreError::Integrity("snapshot bytes do not match the prepared receipt digest"));
        }

        let key = self.key_provider.current_key()?;
        validate_key_id(&key.key_id)?;
        let encrypted = self.encrypt(identity, plaintext, &digest, &key)?;
        match self.publish_atomic(identity, &encrypted) {
            Ok(()) => {
                // Re-open through the same no-follow path, authenticate the
                // envelope and compare the exact bytes before acknowledging
                // durable snapshot availability to the journal adapter.
                let (observed, stored_bytes) = self.read(identity)?;
                if observed.plaintext_sha256 != digest || stored_bytes.as_slice() != plaintext {
                    return Err(SnapshotStoreError::Integrity("published snapshot did not survive authenticated readback"));
                }
                Ok(observed)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let (existing, existing_bytes) = self.read(identity)?;
                if existing.plaintext_sha256 == digest && existing_bytes.as_slice() == plaintext {
                    // The earlier publisher may have returned after an unlink
                    // error with the final link already present. Re-sync the
                    // directory before treating this retry as durable.
                    self.root.sync_all()?;
                    Ok(existing)
                } else {
                    Err(SnapshotStoreError::Conflict)
                }
            }
            Err(error) => Err(SnapshotStoreError::Io(error)),
        }
    }

    /// Read, authenticate and verify one snapshot. This checks the file's
    /// owner, mode, type, link count, bounded size, AEAD tag, identity binding
    /// and plaintext SHA-256 before returning any bytes.
    pub fn read(
        &self,
        identity: SnapshotIdentity,
    ) -> Result<(SnapshotDescriptor, Vec<u8>), SnapshotStoreError> {
        validate_identity(identity)?;
        let name = cstring_component(&identity.file_name())?;
        let mut file = openat_file(&self.root, &name, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0)?;
        let before = verify_snapshot_file(&file, self.limits.max_envelope_bytes())?;
        let mut bytes = Vec::with_capacity(before.len() as usize);
        Read::by_ref(&mut file).take(self.limits.max_envelope_bytes().saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != before.len() {
            return Err(SnapshotStoreError::Integrity("snapshot size changed during read"));
        }
        let after = verify_snapshot_file(&file, self.limits.max_envelope_bytes())?;
        if !same_file_state(&before, &after) {
            return Err(SnapshotStoreError::Integrity("snapshot changed while being read"));
        }
        let (descriptor, plaintext) = self.decrypt(identity, &bytes)?;
        if plaintext.len() as u64 > self.limits.max_snapshot_bytes {
            return Err(SnapshotStoreError::Integrity("decrypted snapshot exceeds configured byte limit"));
        }
        Ok((descriptor, plaintext))
    }

    /// Verify one snapshot against a journal-persisted plaintext digest
    /// without exposing the configuration bytes to the caller.
    pub fn verify(
        &self,
        identity: SnapshotIdentity,
        expected_sha256: &str,
    ) -> Result<SnapshotDescriptor, SnapshotStoreError> {
        validate_sha256(expected_sha256)?;
        let (descriptor, _bytes) = self.read(identity)?;
        if descriptor.plaintext_sha256 != expected_sha256 {
            return Err(SnapshotStoreError::Integrity("snapshot digest differs from journal evidence"));
        }
        Ok(descriptor)
    }

    /// Delete a snapshot only when the supplied descriptor exactly matches
    /// authenticated on-disk metadata. Callers must first prove that the
    /// snapshot is no longer referenced by any active, operator-held, audit-
    /// retained or rollback-retained journal record.
    pub fn delete(
        &self,
        guard: &SnapshotMaintenanceGuard,
        descriptor: &SnapshotDescriptor,
    ) -> Result<(), SnapshotStoreError> {
        self.verify_maintenance_guard(guard)?;
        let observed = self.verify(descriptor.identity, &descriptor.plaintext_sha256)?;
        if observed != *descriptor {
            return Err(SnapshotStoreError::Conflict);
        }
        self.unlink_snapshot(descriptor.identity)
    }

    /// Garbage-collect old unreferenced snapshots and stale temporary files.
    /// `retained` must be built from an authoritative journal scan and include
    /// every active, `NeedsOperator`, audit-retained and rollback-retained
    /// identity. The caller must acquire the host's snapshot-GC coordination
    /// lock before querying the journal for retained IDs and keep it through
    /// collection. The guard is required by this API and validated against the
    /// pinned root; this method intentionally has no database dependency.
    /// Only valid snapshots older than `older_than` are removed. Corrupt files,
    /// symlinks, hard-link anomalies and malformed names are skipped.
    pub fn collect_garbage(
        &self,
        guard: &SnapshotMaintenanceGuard,
        retained: &HashSet<SnapshotIdentity>,
        older_than: SystemTime,
        max_deletions: usize,
    ) -> Result<SnapshotGcReport, SnapshotStoreError> {
        self.verify_maintenance_guard(guard)?;
        if max_deletions == 0 || max_deletions > MAX_GC_LIMIT {
            return Err(SnapshotStoreError::InvalidInput("GC deletion limit must be between 1 and 1024"));
        }
        let entries = read_dir_from_pinned_fd(&self.root)?;
        let cutoff = i64::try_from(older_than.duration_since(UNIX_EPOCH)
            .map_err(|_| SnapshotStoreError::InvalidInput("GC cutoff predates Unix epoch"))?
            .as_secs())
            .map_err(|_| SnapshotStoreError::InvalidInput("GC cutoff exceeds the filesystem timestamp range"))?;
        let mut report = SnapshotGcReport::default();
        let mut deleted = 0usize;
        for entry in entries {
            if deleted >= max_deletions { break; }
            report.examined += 1;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                report.skipped += 1;
                continue;
            };
            if name == ".maintenance.lock" {
                // The stable lock inode must remain present; unlinking it while
                // another process is waiting could split the lock domain.
                continue;
            }
            if let Some(temp_name) = name.strip_prefix(".tmp-") {
                if Uuid::parse_str(temp_name).is_err() || temp_name != Uuid::parse_str(temp_name).map(|v| v.to_string()).unwrap_or_default() {
                    report.skipped += 1;
                    continue;
                }
                let c_name = cstring_component(&name)?;
                match openat_file(&self.root, &c_name, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
                    Ok(file) => {
                        let metadata = file.metadata()?;
                        if !private_regular_metadata(&metadata, true) || metadata.mtime() > cutoff {
                            report.skipped += 1;
                            continue;
                        }
                        unlinkat_name(&self.root, &c_name)?;
                        report.temporary_files_deleted += 1;
                        deleted += 1;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => report.skipped += 1,
                }
                continue;
            }
            let Some(identity) = parse_snapshot_name(&name) else {
                report.skipped += 1;
                continue;
            };
            if retained.contains(&identity) {
                report.retained += 1;
                continue;
            }
            match self.read(identity) {
                Ok((descriptor, _)) => {
                    if descriptor.identity != identity {
                        report.skipped += 1;
                        continue;
                    }
                    let c_name = cstring_component(&name)?;
                    let file = match openat_file(&self.root, &c_name, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(_) => { report.skipped += 1; continue; }
                    };
                    let metadata = file.metadata()?;
                    if !private_regular_metadata(&metadata, true) || metadata.mtime() > cutoff {
                        report.skipped += 1;
                        continue;
                    }
                    unlinkat_name(&self.root, &c_name)?;
                    report.snapshots_deleted += 1;
                    deleted += 1;
                }
                Err(_) => report.skipped += 1,
            }
        }
        if deleted > 0 {
            self.root.sync_all()?;
        }
        Ok(report)
    }

    fn verify_maintenance_guard(
        &self,
        guard: &SnapshotMaintenanceGuard,
    ) -> Result<(), SnapshotStoreError> {
        let root_metadata = self.root.metadata()?;
        if root_metadata.dev() != guard.root_device || root_metadata.ino() != guard.root_inode {
            return Err(SnapshotStoreError::Integrity(
                "maintenance guard belongs to a different snapshot root",
            ));
        }
        verify_maintenance_lock_file(&guard.lock_file)?;
        let held = guard.lock_file.metadata()?;
        if held.dev() != guard.lock_device || held.ino() != guard.lock_inode {
            return Err(SnapshotStoreError::Integrity("maintenance lock inode changed"));
        }
        let lock_name = cstring_component(".maintenance.lock")?;
        let named = openat_file(
            &self.root,
            &lock_name,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        let named_metadata = named.metadata()?;
        if named_metadata.dev() != guard.lock_device || named_metadata.ino() != guard.lock_inode {
            return Err(SnapshotStoreError::Integrity(
                "maintenance lock path no longer identifies the locked inode",
            ));
        }
        Ok(())
    }

    fn encrypt(
        &self,
        identity: SnapshotIdentity,
        plaintext: &[u8],
        digest_hex: &str,
        key: &SnapshotKeyMaterial,
    ) -> Result<Vec<u8>, SnapshotStoreError> {
        let mut nonce = [0u8; NONCE_BYTES];
        File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let digest = hex::decode(digest_hex).map_err(|_| SnapshotStoreError::Integrity("internal SHA-256 encoding failed"))?;
        let key_id = key.key_id.as_bytes();
        let aad = build_aad(identity, &nonce, plaintext.len() as u64, &digest, key_id);
        let cipher = XChaCha20Poly1305::new_from_slice(&key.key[..]).map_err(|_| SnapshotStoreError::Crypto)?;
        let ciphertext = cipher.encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
            .map_err(|_| SnapshotStoreError::Crypto)?;
        let mut blob = Vec::with_capacity(aad.len() - 32 + ciphertext.len());
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
        blob.extend_from_slice(&(key_id.len() as u16).to_be_bytes());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&(plaintext.len() as u64).to_be_bytes());
        blob.extend_from_slice(&digest);
        blob.extend_from_slice(key_id);
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    fn decrypt(
        &self,
        identity: SnapshotIdentity,
        blob: &[u8],
    ) -> Result<(SnapshotDescriptor, Vec<u8>), SnapshotStoreError> {
        if blob.len() < FIXED_HEADER_BYTES + 1 + AEAD_TAG_BYTES || &blob[..8] != MAGIC {
            return Err(SnapshotStoreError::Integrity("snapshot envelope header is missing or truncated"));
        }
        let version = u16::from_be_bytes([blob[8], blob[9]]);
        if version != FORMAT_VERSION {
            return Err(SnapshotStoreError::Integrity("unsupported snapshot envelope version"));
        }
        let key_len = u16::from_be_bytes([blob[10], blob[11]]) as usize;
        if key_len == 0 || key_len > MAX_KEY_ID_BYTES {
            return Err(SnapshotStoreError::Integrity("snapshot key ID length is invalid"));
        }
        let nonce_start = 12;
        let nonce_end = nonce_start + NONCE_BYTES;
        let nonce: [u8; NONCE_BYTES] = blob[nonce_start..nonce_end].try_into()
            .map_err(|_| SnapshotStoreError::Integrity("snapshot nonce is truncated"))?;
        let length_start = nonce_end;
        let length_end = length_start + 8;
        let plaintext_len = u64::from_be_bytes(blob[length_start..length_end].try_into()
            .map_err(|_| SnapshotStoreError::Integrity("snapshot length is truncated"))?);
        if plaintext_len > self.limits.max_snapshot_bytes {
            return Err(SnapshotStoreError::Integrity("snapshot plaintext length exceeds configured limit"));
        }
        let digest_start = length_end;
        let digest_end = digest_start + DIGEST_BYTES;
        let digest: [u8; DIGEST_BYTES] = blob[digest_start..digest_end].try_into()
            .map_err(|_| SnapshotStoreError::Integrity("snapshot digest is truncated"))?;
        let key_start = digest_end;
        let key_end = key_start.checked_add(key_len)
            .ok_or(SnapshotStoreError::Integrity("snapshot header length overflow"))?;
        let expected_total = (key_end as u64)
            .checked_add(plaintext_len)
            .and_then(|value| value.checked_add(AEAD_TAG_BYTES as u64))
            .ok_or(SnapshotStoreError::Integrity("snapshot envelope length overflow"))?;
        if expected_total != blob.len() as u64 {
            return Err(SnapshotStoreError::Integrity("snapshot envelope length does not match its authenticated header"));
        }
        let key_id = std::str::from_utf8(&blob[key_start..key_end])
            .map_err(|_| SnapshotStoreError::Integrity("snapshot key ID is not UTF-8"))?;
        validate_key_id(key_id).map_err(|_| SnapshotStoreError::Integrity("snapshot key ID is invalid"))?;
        let key = self.key_provider.key_by_id(key_id)?;
        if key.key_id != key_id {
            return Err(SnapshotStoreError::Integrity("key provider returned a different key ID"));
        }
        let aad = build_aad(identity, &nonce, plaintext_len, &digest, key_id.as_bytes());
        let cipher = XChaCha20Poly1305::new_from_slice(&key.key[..]).map_err(|_| SnapshotStoreError::Crypto)?;
        let plaintext = cipher.decrypt(XNonce::from_slice(&nonce), Payload {
            msg: &blob[key_end..],
            aad: &aad,
        }).map_err(|_| SnapshotStoreError::Integrity("snapshot authentication failed"))?;
        let actual_digest: [u8; DIGEST_BYTES] = Sha256::digest(&plaintext).into();
        if plaintext.len() as u64 != plaintext_len || actual_digest != digest {
            return Err(SnapshotStoreError::Integrity("snapshot plaintext size or digest verification failed"));
        }
        Ok((SnapshotDescriptor {
            identity,
            plaintext_sha256: hex::encode(digest),
            plaintext_size_bytes: plaintext_len,
            encryption_key_id: key_id.to_owned(),
        }, plaintext))
    }

    fn publish_atomic(&self, identity: SnapshotIdentity, encrypted: &[u8]) -> io::Result<()> {
        let temp_name = format!(".tmp-{}", Uuid::new_v4());
        let temp_c = CString::new(temp_name).expect("generated temp name has no NUL");
        let final_c = CString::new(identity.file_name()).expect("UUID filename has no NUL");
        let result = (|| {
            let fd = openat_owned(
                self.root.as_raw_fd(),
                &temp_c,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                FILE_MODE as libc::mode_t,
            )?;
            let mut file = File::from(fd);
            file.write_all(encrypted)?;
            file.sync_all()?;
            // `linkat` publishes without replacing an existing immutable blob.
            // A crash before temp unlink leaves a harmless extra hard link;
            // the final file remains complete because its contents were fsynced.
            if unsafe { libc::linkat(self.root.as_raw_fd(), temp_c.as_ptr(), self.root.as_raw_fd(), final_c.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::unlinkat(self.root.as_raw_fd(), temp_c.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.root.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            // Best-effort cleanup; never hide the primary publication error.
            unsafe { libc::unlinkat(self.root.as_raw_fd(), temp_c.as_ptr(), 0); }
        }
        result
    }

    fn unlink_snapshot(&self, identity: SnapshotIdentity) -> Result<(), SnapshotStoreError> {
        let name = cstring_component(&identity.file_name())?;
        match unlinkat_name(&self.root, &name) {
            Ok(()) => { self.root.sync_all()?; Ok(()) }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SnapshotStoreError::Io(error)),
        }
    }
}

/// Persist and journal-pin a prepared proxy rollback snapshot under one
/// cross-process maintenance lock.
///
/// The caller must already have recorded the operation `Intent` and claimed
/// its `RemoteProxyJournalLease`. This function validates the immutable
/// transaction/receipt, acquires the host snapshot lock on Tokio's blocking
/// pool, writes and authenticates the encrypted snapshot, then awaits the
/// journal's `Prepared` commit **without releasing the same lock**. Only after
/// the journal call returns is the guard dropped. If the journal result is
/// ambiguous or fails after the blob was published, the blob is deliberately
/// retained; recovery must inspect the journal and host operation before any
/// deletion. This helper does not create, claim or renew the journal lease.
///
/// `journal` is normally the host's durable SQLite adapter. The snapshot bytes
/// are moved into a bounded blocking worker and never serialized into the
/// journal. The caller must invoke this on a Tokio runtime.
pub async fn persist_prepared_with_snapshot(
    store: Arc<SnapshotStore>,
    journal: &dyn RemoteProxyJournalPort,
    transaction: &RemoteProxyTransaction,
    receipt: &RemoteProxyReceipt,
    snapshot_id: Uuid,
    plaintext: Zeroizing<Vec<u8>>,
    lease: &RemoteProxyJournalLease,
    lock_timeout: Duration,
) -> Result<RemoteProxyJournalRecord, SnapshotJournalError> {
    receipt.validate_for(transaction).map_err(SnapshotJournalError::Validation)?;
    if lease.operation_id != transaction.operation_id
        || lease.owner_id.is_nil()
        || lease.fencing_token < 1
    {
        return Err(SnapshotJournalError::Validation(AppError::validation(
            "remote proxy snapshot lease identity or fencing token is invalid",
        )));
    }
    let identity = SnapshotIdentity::new(transaction.operation_id, snapshot_id)?;
    let expected_sha256 = receipt.previous_config_sha256.clone();

    let lock_store = Arc::clone(&store);
    let guard = tokio::task::spawn_blocking(move || lock_store.lock_maintenance(lock_timeout)).await??;

    let put_store = Arc::clone(&store);
    let (guard, descriptor) = tokio::task::spawn_blocking(move || {
        let descriptor = put_store.put(&guard, identity, plaintext.as_slice(), &expected_sha256)?;
        Ok::<_, SnapshotStoreError>((guard, descriptor))
    }).await??;

    if descriptor.identity != identity || descriptor.plaintext_sha256 != receipt.previous_config_sha256 {
        return Err(SnapshotJournalError::Snapshot(SnapshotStoreError::Integrity(
            "persisted snapshot descriptor does not match prepared receipt identity or digest",
        )));
    }

    let record = journal.persist_remote_proxy_prepared(
        transaction,
        receipt,
        snapshot_id,
        &descriptor.plaintext_sha256,
        lease,
    ).await.map_err(SnapshotJournalError::Journal)?;

    // This explicit drop is intentionally after the awaited journal commit.
    drop(guard);
    Ok(record)
}

fn validate_identity(identity: SnapshotIdentity) -> Result<(), SnapshotStoreError> {
    if identity.operation_id.is_nil() || identity.snapshot_id.is_nil() {
        return Err(SnapshotStoreError::InvalidInput("snapshot identity UUIDs must be non-nil"));
    }
    Ok(())
}

fn validate_key_id(value: &str) -> Result<(), SnapshotStoreError> {
    if value.is_empty() || value.len() > MAX_KEY_ID_BYTES
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.')
    {
        return Err(SnapshotStoreError::InvalidInput("key ID must be 1-64 ASCII letters, digits, dot, underscore or hyphen"));
    }
    Ok(())
}

fn validate_sha256(value: &str) -> Result<(), SnapshotStoreError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(SnapshotStoreError::InvalidInput("SHA-256 must be 64 lowercase hexadecimal characters"));
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String { hex::encode(Sha256::digest(bytes)) }

fn build_aad(
    identity: SnapshotIdentity,
    nonce: &[u8; NONCE_BYTES],
    plaintext_len: u64,
    digest: &[u8],
    key_id: &[u8],
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(FIXED_HEADER_BYTES + key_id.len() + 32);
    aad.extend_from_slice(MAGIC);
    aad.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
    aad.extend_from_slice(&(key_id.len() as u16).to_be_bytes());
    aad.extend_from_slice(nonce);
    aad.extend_from_slice(&plaintext_len.to_be_bytes());
    aad.extend_from_slice(digest);
    aad.extend_from_slice(identity.operation_id.as_bytes());
    aad.extend_from_slice(identity.snapshot_id.as_bytes());
    aad.extend_from_slice(key_id);
    aad
}

fn parse_snapshot_name(name: &str) -> Option<SnapshotIdentity> {
    let value = name.strip_suffix(".snap")?;
    let (operation, snapshot) = value.split_once('.')?;
    let operation_id = Uuid::parse_str(operation).ok()?;
    let snapshot_id = Uuid::parse_str(snapshot).ok()?;
    if operation_id.to_string() != operation || snapshot_id.to_string() != snapshot { return None; }
    SnapshotIdentity::new(operation_id, snapshot_id).ok()
}

fn cstring_component(value: &str) -> Result<CString, SnapshotStoreError> {
    if value.is_empty() || value == "." || value == ".." || value.contains('/') || value.contains('\\') || value.contains('\0') {
        return Err(SnapshotStoreError::InvalidInput("filename must be one safe path component"));
    }
    CString::new(value).map_err(|_| SnapshotStoreError::InvalidInput("filename contains NUL"))
}

fn open_private_root(path: &Path) -> Result<File, SnapshotStoreError> {
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::CurDir | Component::ParentDir)) {
        return Err(SnapshotStoreError::InvalidInput("snapshot root must be absolute and normalized"));
    }
    let mut current = File::open("/")?;
    let components: Vec<_> = path.components().filter_map(|component| match component {
        Component::RootDir => None,
        Component::Normal(name) => Some(name.to_owned()),
        _ => None,
    }).collect();
    if components.is_empty() {
        return Err(SnapshotStoreError::InvalidInput("snapshot root cannot be filesystem root"));
    }
    for (index, component) in components.iter().enumerate() {
        let name = cstring_os(component)?;
        let mut child = match openat_owned(
            current.as_raw_fd(), &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0,
        ) {
            Ok(fd) => File::from(fd),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), DIR_MODE as libc::mode_t) } != 0 {
                    let mkdir_error = io::Error::last_os_error();
                    if mkdir_error.kind() != io::ErrorKind::AlreadyExists { return Err(SnapshotStoreError::Io(mkdir_error)); }
                }
                // Persist creation of this directory entry before descending.
                current.sync_all()?;
                File::from(openat_owned(
                    current.as_raw_fd(), &name,
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    0,
                )?)
            }
            Err(error) => return Err(SnapshotStoreError::Io(error)),
        };
        if index + 1 == components.len() {
            verify_private_directory(&child)?;
        }
        // Keep only the descriptor; the caller-supplied path is never used for I/O again.
        std::mem::swap(&mut current, &mut child);
    }
    Ok(current)
}

fn cstring_os(value: &OsStr) -> Result<CString, SnapshotStoreError> {
    CString::new(value.as_bytes()).map_err(|_| SnapshotStoreError::InvalidInput("snapshot root component contains NUL"))
}

fn verify_private_directory(directory: &File) -> Result<(), SnapshotStoreError> {
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o700 != 0o700 || metadata.mode() & 0o077 != 0
    {
        return Err(SnapshotStoreError::Integrity("snapshot root must be a directory owned by the service UID with mode 0700 or stricter"));
    }
    Ok(())
}

fn openat_owned(parent_fd: i32, name: &CString, flags: i32, mode: libc::mode_t) -> io::Result<OwnedFd> {
    // SAFETY: parent_fd is an open directory descriptor; name is NUL-terminated;
    // returned descriptors are checked and immediately wrapped as OwnedFd.
    let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags, mode) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: successful openat returns a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_file(parent: &File, name: &CString, flags: i32, mode: libc::mode_t) -> io::Result<File> {
    Ok(File::from(openat_owned(parent.as_raw_fd(), name, flags, mode)?))
}

fn verify_maintenance_lock_file(file: &File) -> Result<(), SnapshotStoreError> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o600 != 0o600
        || metadata.mode() & 0o177 != 0
        || metadata.nlink() != 1
        || metadata.len() != 0
    {
        return Err(SnapshotStoreError::Integrity(
            "maintenance lock must be an empty, service-owned, single-link regular file with owner-only read/write mode",
        ));
    }
    Ok(())
}

fn verify_snapshot_file(file: &File, max_bytes: u64) -> Result<FileState, SnapshotStoreError> {
    let metadata = file.metadata()?;
    if !private_regular_metadata(&metadata, true) {
        return Err(SnapshotStoreError::Integrity("snapshot file owner, mode, type or link count is unsafe"));
    }
    if metadata.len() > max_bytes || metadata.len() < (FIXED_HEADER_BYTES + 1 + AEAD_TAG_BYTES) as u64 {
        return Err(SnapshotStoreError::Integrity("snapshot file size is outside configured bounds"));
    }
    Ok(FileState {
        device: metadata.dev(), inode: metadata.ino(), len: metadata.len(),
        mtime: metadata.mtime(), mtime_nsec: metadata.mtime_nsec(),
        ctime: metadata.ctime(), ctime_nsec: metadata.ctime_nsec(),
    })
}

fn private_regular_metadata(metadata: &fs::Metadata, allow_publication_link: bool) -> bool {
    let links_ok = if allow_publication_link { (1..=2).contains(&metadata.nlink()) } else { metadata.nlink() == 1 };
    metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o400 != 0
        && metadata.mode() & 0o077 == 0
        && links_ok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileState {
    device: u64,
    inode: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileState {
    fn len(&self) -> u64 { self.len }
}

fn same_file_state(left: &FileState, right: &FileState) -> bool {
    left.device == right.device && left.inode == right.inode && left.len == right.len
        && left.mtime == right.mtime && left.mtime_nsec == right.mtime_nsec
        && left.ctime == right.ctime && left.ctime_nsec == right.ctime_nsec
}

fn unlinkat_name(parent: &File, name: &CString) -> io::Result<()> {
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_dir_from_pinned_fd(directory: &File) -> Result<Vec<fs::DirEntry>, SnapshotStoreError> {
    #[cfg(target_os = "linux")]
    {
        let pinned = format!("/proc/self/fd/{}", directory.as_raw_fd());
        let mut entries = Vec::new();
        for entry in fs::read_dir(pinned)? {
            if entries.len() >= 10_000 {
                return Err(SnapshotStoreError::InvalidInput("snapshot directory exceeds the 10,000-entry GC scan bound"));
            }
            entries.push(entry?);
        }
        Ok(entries)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = directory;
        Err(SnapshotStoreError::Unsupported("garbage collection requires Linux /proc/self/fd"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct TestKeys;
    impl SnapshotKeyProvider for TestKeys {
        fn current_key(&self) -> Result<SnapshotKeyMaterial, SnapshotStoreError> {
            SnapshotKeyMaterial::new("test-key-v1", [7u8; 32])
        }
        fn key_by_id(&self, key_id: &str) -> Result<SnapshotKeyMaterial, SnapshotStoreError> {
            if key_id != "test-key-v1" { return Err(SnapshotStoreError::KeyUnavailable(key_id.to_owned())); }
            SnapshotKeyMaterial::new("test-key-v1", [7u8; 32])
        }
    }

    fn store(path: &Path) -> SnapshotStore {
        SnapshotStore::open(path, Arc::new(TestKeys), SnapshotLimits::default()).expect("private snapshot store")
    }

    struct RotatingKeys {
        active: std::sync::Mutex<&'static str>,
    }

    impl SnapshotKeyProvider for RotatingKeys {
        fn current_key(&self) -> Result<SnapshotKeyMaterial, SnapshotStoreError> {
            let id = *self.active.lock().expect("active key mutex");
            Self::material(id)
        }

        fn key_by_id(&self, key_id: &str) -> Result<SnapshotKeyMaterial, SnapshotStoreError> {
            Self::material(key_id)
        }
    }

    impl RotatingKeys {
        fn material(key_id: &str) -> Result<SnapshotKeyMaterial, SnapshotStoreError> {
            match key_id {
                "test-key-v1" => SnapshotKeyMaterial::new(key_id, [7u8; 32]),
                "test-key-v2" => SnapshotKeyMaterial::new(key_id, [9u8; 32]),
                _ => Err(SnapshotStoreError::KeyUnavailable(key_id.to_owned())),
            }
        }
    }

    fn identity() -> SnapshotIdentity {
        SnapshotIdentity::new(Uuid::new_v4(), Uuid::new_v4()).expect("valid UUIDs")
    }

    fn put_snapshot(
        store: &SnapshotStore,
        identity: SnapshotIdentity,
        plaintext: &[u8],
        digest: &str,
    ) -> Result<SnapshotDescriptor, SnapshotStoreError> {
        let guard = store.lock_maintenance(Duration::from_secs(1))?;
        store.put(&guard, identity, plaintext, digest)
    }

    #[test]
    fn encrypted_round_trip_and_idempotent_put() {
        let temp = tempdir().expect("tempdir");
        let store = store(&temp.path().join("snapshots"));
        let identity = identity();
        let plaintext = b"{\"apps\":{\"http\":{\"servers\":{}}}}";
        let digest = sha256_hex(plaintext);
        let descriptor = put_snapshot(&store, identity, plaintext, &digest).expect("persist");
        assert_eq!(descriptor.encryption_key_id, "test-key-v1");
        let (read_descriptor, bytes) = store.read(identity).expect("read and authenticate");
        assert_eq!(read_descriptor, descriptor);
        assert_eq!(bytes.as_slice(), plaintext);
        assert_eq!(put_snapshot(&store, identity, plaintext, &digest).expect("idempotent"), descriptor);
    }

    #[test]
    fn wrong_expected_digest_creates_no_snapshot() {
        let temp = tempdir().expect("tempdir");
        let store = store(&temp.path().join("snapshots"));
        let identity = identity();
        assert!(matches!(put_snapshot(&store, identity, b"proxy config", &"0".repeat(64)), Err(SnapshotStoreError::Integrity(_))));
        assert!(store.read(identity).is_err());
    }

    #[test]
    fn identity_is_authenticated_not_only_filename_bound() {
        let temp = tempdir().expect("tempdir");
        let store = store(&temp.path().join("snapshots"));
        let first = identity();
        let second = identity();
        let plaintext = b"prior proxy config";
        let digest = sha256_hex(plaintext);
        put_snapshot(&store, first, plaintext, &digest).expect("persist");
        use std::os::unix::fs::PermissionsExt;
        let first_path = temp.path().join("snapshots").join(first.file_name());
        let second_path = temp.path().join("snapshots").join(second.file_name());
        fs::copy(first_path, &second_path).expect("copy envelope to another identity");
        fs::set_permissions(&second_path, fs::Permissions::from_mode(0o600)).expect("secure copied blob mode");
        assert!(matches!(store.read(second), Err(SnapshotStoreError::Integrity(_))));
    }

    #[test]
    fn symlink_snapshot_is_never_followed() {
        use std::os::unix::fs::symlink;
        let temp = tempdir().expect("tempdir");
        let store = store(&temp.path().join("snapshots"));
        let identity = identity();
        let outside = temp.path().join("outside");
        fs::write(&outside, b"not a snapshot").expect("outside file");
        symlink(&outside, temp.path().join("snapshots").join(identity.file_name())).expect("symlink");
        assert!(store.read(identity).is_err());
    }

    #[test]
    fn tampered_ciphertext_fails_authentication() {
        use std::os::unix::fs::OpenOptionsExt;
        use std::io::{Seek, SeekFrom};
        let temp = tempdir().expect("tempdir");
        let store = store(&temp.path().join("snapshots"));
        let identity = identity();
        let plaintext = b"prior proxy config";
        let digest = sha256_hex(plaintext);
        put_snapshot(&store, identity, plaintext, &digest).expect("persist");
        let path = temp.path().join("snapshots").join(identity.file_name());
        let mut file = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(path).expect("open blob");
        file.seek(SeekFrom::End(-1)).expect("seek ciphertext");
        file.write_all(&[0xff]).expect("tamper");
        file.sync_all().expect("sync tamper");
        assert!(matches!(store.read(identity), Err(SnapshotStoreError::Integrity(_))));
    }

    #[test]
    fn concurrent_identical_puts_publish_one_immutable_blob() {
        let temp = tempdir().expect("tempdir");
        let store = Arc::new(store(&temp.path().join("snapshots")));
        let identity = identity();
        let plaintext = b"same prior proxy config".to_vec();
        let digest = sha256_hex(&plaintext);
        let first_store = Arc::clone(&store);
        let first_bytes = plaintext.clone();
        let first_digest = digest.clone();
        let first = std::thread::spawn(move || put_snapshot(&first_store, identity, &first_bytes, &first_digest));
        let second_store = Arc::clone(&store);
        let second_bytes = plaintext.clone();
        let second_digest = digest.clone();
        let second = std::thread::spawn(move || put_snapshot(&second_store, identity, &second_bytes, &second_digest));
        assert_eq!(first.join().expect("first thread").expect("first put"), second.join().expect("second thread").expect("second put"));
        let (_, recovered) = store.read(identity).expect("single published blob");
        assert_eq!(recovered.as_slice(), plaintext.as_slice());
    }

    #[test]
    fn root_path_symlink_is_rejected() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let temp = tempdir().expect("tempdir");
        let target = temp.path().join("target");
        fs::create_dir(&target).expect("target directory");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).expect("private mode");
        let link = temp.path().join("linked");
        symlink(&target, &link).expect("directory symlink");
        assert!(SnapshotStore::open(link.join("snapshots"), Arc::new(TestKeys), SnapshotLimits::default()).is_err());
    }

    #[test]
    fn gc_never_removes_a_retained_identity() {
        let temp = tempdir().expect("tempdir");
        let store = store(&temp.path().join("snapshots"));
        let identity = identity();
        let plaintext = b"prior proxy config";
        let digest = sha256_hex(plaintext);
        put_snapshot(&store, identity, plaintext, &digest).expect("persist");
        let retained = HashSet::from([identity]);
        let guard = store.lock_maintenance(Duration::from_secs(1)).expect("maintenance lock");
        let report = store.collect_garbage(&guard, &retained, SystemTime::now() + std::time::Duration::from_secs(1), DEFAULT_GC_LIMIT).expect("gc");
        assert_eq!(report.snapshots_deleted, 0);
        assert_eq!(report.retained, 1);
        assert!(store.read(identity).is_ok());
    }

    #[test]
    fn maintenance_lock_serializes_independent_store_handles() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("snapshots");
        let first = store(&root);
        let second = store(&root);
        let first_guard = first.lock_maintenance(Duration::from_secs(1)).expect("first lock");
        assert!(matches!(
            second.lock_maintenance(Duration::from_millis(40)),
            Err(SnapshotStoreError::LockTimeout),
        ));
        drop(first_guard);
        let second_guard = second.lock_maintenance(Duration::from_secs(1)).expect("lock after release");
        drop(second_guard);
    }

    #[test]
    fn maintenance_guard_cannot_be_used_for_another_root() {
        let first_temp = tempdir().expect("first tempdir");
        let second_temp = tempdir().expect("second tempdir");
        let first = store(&first_temp.path().join("snapshots"));
        let second = store(&second_temp.path().join("snapshots"));
        let guard = first.lock_maintenance(Duration::from_secs(1)).expect("first lock");
        assert!(matches!(
            second.collect_garbage(&guard, &HashSet::new(), SystemTime::now(), DEFAULT_GC_LIMIT),
            Err(SnapshotStoreError::Integrity(_)),
        ));
    }

    #[test]
    fn maintenance_lock_refuses_symlink_replacement() {
        use std::os::unix::fs::symlink;
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("snapshots");
        let store = store(&root);
        let outside = temp.path().join("outside-lock");
        fs::write(&outside, b"").expect("outside file");
        symlink(&outside, root.join(".maintenance.lock")).expect("lock symlink");
        assert!(store.lock_maintenance(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn key_rotation_keeps_historical_snapshots_readable() {
        let temp = tempdir().expect("tempdir");
        let provider = Arc::new(RotatingKeys { active: std::sync::Mutex::new("test-key-v1") });
        let store = SnapshotStore::open(temp.path().join("snapshots"), provider.clone(), SnapshotLimits::default())
            .expect("private snapshot store");
        let first = identity();
        let first_bytes = b"snapshot encrypted under key one";
        let first_digest = sha256_hex(first_bytes);
        let first_descriptor = put_snapshot(&store, first, first_bytes, &first_digest).expect("write v1 snapshot");
        assert_eq!(first_descriptor.encryption_key_id, "test-key-v1");

        *provider.active.lock().expect("active key mutex") = "test-key-v2";
        let second = identity();
        let second_bytes = b"snapshot encrypted under key two";
        let second_digest = sha256_hex(second_bytes);
        let second_descriptor = put_snapshot(&store, second, second_bytes, &second_digest).expect("write v2 snapshot");
        assert_eq!(second_descriptor.encryption_key_id, "test-key-v2");
        assert_eq!(store.read(first).expect("read historical v1 snapshot").1.as_slice(), first_bytes);
        assert_eq!(store.read(second).expect("read current v2 snapshot").1.as_slice(), second_bytes);
    }
}

mod remote_proxy_coordinator;
pub use remote_proxy_coordinator::{
    RemoteProxyCoordinator, RemoteProxyCoordinatorError, RemoteProxyHostControllerPort,
    RemoteProxyHostOperation, RemoteProxyPrepareResult,
};
