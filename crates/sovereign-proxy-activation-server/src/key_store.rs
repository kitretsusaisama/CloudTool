//! Encrypted, atomically rotated host activation HMAC key ring.
//!
//! The file contains only `SecretsPort` ciphertext. The encryption/master key
//! is deliberately external to this crate. The keyring and lock are stored in
//! a service-owned 0700 directory; files are 0600, opened with `O_NOFOLLOW`,
//! and atomically replaced after fsync. Historical keys are accepted only
//! through a bounded overlap window long enough for the maximum request TTL
//! plus allowed future clock skew.

use std::{
    fs::{self, File, OpenOptions},
    ffi::CString,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use sovereign_core::{
    error::AppError,
    ports::{RemoteProxyActivationKeyMaterial, RemoteProxyActivationKeyProviderPort, SecretsPort},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const KEYRING_SCHEMA_VERSION: u16 = 2;
const MAX_KEYRING_BYTES: usize = 64 * 1024;
const MAX_ENCRYPTED_KEY_BYTES: usize = 16 * 1024;
const MAX_KEY_ID_BYTES: usize = 64;
const MAX_PREVIOUS_KEYS: usize = 7;
const MAX_USED_KEY_IDS: usize = 512;
const MIN_ROTATION_OVERLAP_SECS: i64 = 150;
const MAX_ROTATION_OVERLAP_SECS: i64 = 600;
const FILE_MODE: u32 = 0o600;
const DIRECTORY_MODE: u32 = 0o700;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(10);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncryptedActivationKeyRing {
    schema_version: u16,
    generation: u64,
    active: EncryptedActivationKey,
    previous: Vec<PreviousActivationKey>,
    /// Append-only key IDs prevent a retired identifier from being recycled.
    /// The bound is deliberate: once reached, rotation fails closed and the
    /// operator must perform a separately reviewed keyring migration.
    used_key_ids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncryptedActivationKey {
    key_id: String,
    ciphertext_hex: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousActivationKey {
    key: EncryptedActivationKey,
    accept_until_unix: i64,
}

/// Protected keyring adapter failures. Error messages never include key bytes
/// or decrypted material.
#[derive(Debug, thiserror::Error)]
pub enum ActivationKeyStoreError {
    /// The directory/file layout or keyring document is unsafe or invalid.
    #[error("activation key store security or integrity validation failed: {0}")]
    Integrity(&'static str),
    /// The requested key is unavailable or outside its overlap window.
    #[error("activation key is unavailable")]
    Unavailable,
    /// The encrypted key cannot be authenticated/decrypted.
    #[error("activation key decryption failed")]
    Decryption,
    /// Filesystem operation failed without exposing key material.
    #[error("activation key store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// External key encryption provider failed.
    #[error("activation key encryption provider failed")]
    Encryption,
    /// Cross-process keyring lock could not be obtained in time.
    #[error("activation key store lock timed out")]
    LockTimeout,
}

/// Service-local encrypted activation key ring.
pub struct ProtectedFileActivationKeyProvider {
    // All keyring and lock operations are descriptor-relative to this pinned
    // private directory. `path` is retained only for diagnostics/tests.
    root: File,
    key_name: CString,
    lock_name: CString,
    path: PathBuf,
    secrets: Arc<dyn SecretsPort>,
}

impl std::fmt::Debug for ProtectedFileActivationKeyProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProtectedFileActivationKeyProvider")
            .field("path", &self.path)
            .field("secrets", &"[EXTERNAL SECRETS PROVIDER]")
            .finish_non_exhaustive()
    }
}

impl ProtectedFileActivationKeyProvider {
    /// Construct for an absolute keyring path whose parent already exists and
    /// is owned by the current service UID with exact mode 0700. No directories
    /// or keys are created implicitly during construction.
    pub fn new(path: impl Into<PathBuf>, secrets: Arc<dyn SecretsPort>) -> Result<Self, AppError> {
        let path = path.into();
        let file_name = path.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| to_app_error(ActivationKeyStoreError::Integrity("keyring filename is invalid")))?;
        validate_keyring_name(file_name).map_err(to_app_error)?;
        let parent = path.parent()
            .ok_or_else(|| to_app_error(ActivationKeyStoreError::Integrity("keyring parent is absent")))?;
        let root = open_private_root(parent).map_err(to_app_error)?;
        let key_name = CString::new(file_name)
            .map_err(|_| to_app_error(ActivationKeyStoreError::Integrity("keyring filename is invalid")))?;
        let lock_name = CString::new(format!(".{file_name}.lock"))
            .map_err(|_| to_app_error(ActivationKeyStoreError::Integrity("keyring lock filename is invalid")))?;
        Ok(Self { root, key_name, lock_name, path, secrets })
    }

    /// Initialize a missing keyring with the first active key. The raw key is
    /// encrypted immediately through the injected host `SecretsPort`.
    pub fn initialize(&self, key_id: &str, key: [u8; 32]) -> Result<(), AppError> {
        let key = Zeroizing::new(key);
        validate_key_id(key_id).map_err(to_app_error)?;
        let _lock = self.acquire_lock().map_err(to_app_error)?;
        match self.open_keyring_read() {
            Ok(_) => return Err(AppError::Conflict("proxy activation keyring", 1)),
            Err(ActivationKeyStoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(to_app_error(error)),
        }
        let active = self.encrypt_key(key_id, &key).map_err(to_app_error)?;
        let ring = EncryptedActivationKeyRing {
            schema_version: KEYRING_SCHEMA_VERSION,
            generation: 1,
            active,
            previous: Vec::new(),
            used_key_ids: vec![key_id.to_owned()],
        };
        self.write_ring(&ring).map_err(to_app_error)?;
        // Read-after-write and AEAD decryption are mandatory before callers
        // can treat the key as provisioned.
        let persisted = self.read_ring().map_err(to_app_error)?;
        let recovered = self.decrypt_key(&persisted.active).map_err(to_app_error)?;
        if recovered.key_id() != key_id || recovered.key_bytes() != &*key {
            return Err(AppError::Storage("activation key protection readback did not match the provisioned key".into()));
        }
        Ok(())
    }

    /// Rotate to a fresh key ID/key while retaining all still-valid previous
    /// keys and adding the old active key to the overlap window. Overlap must
    /// be at least 150 seconds (120-second max TTL + 30-second future skew) and
    /// no more than ten minutes. Key IDs are never reused.
    pub fn rotate(
        &self,
        key_id: &str,
        key: [u8; 32],
        now_unix: i64,
        previous_accept_for_secs: i64,
    ) -> Result<u64, AppError> {
        let key = Zeroizing::new(key);
        validate_key_id(key_id).map_err(to_app_error)?;
        if now_unix <= 0
            || !(MIN_ROTATION_OVERLAP_SECS..=MAX_ROTATION_OVERLAP_SECS).contains(&previous_accept_for_secs)
        {
            return Err(AppError::validation("activation key rotation time or overlap is outside policy"));
        }
        let _lock = self.acquire_lock().map_err(to_app_error)?;
        let mut ring = self.read_ring().map_err(to_app_error)?;
        if ring.used_key_ids.iter().any(|used| used == key_id) {
            return Err(AppError::Conflict("proxy activation key ID", 0));
        }
        if ring.used_key_ids.len() >= MAX_USED_KEY_IDS {
            return Err(AppError::Overloaded { capacity: "activation key ID tombstones", retry_after_secs: 3_600 });
        }
        ring.previous.retain(|entry| entry.accept_until_unix > now_unix);
        if ring.previous.len() >= MAX_PREVIOUS_KEYS {
            return Err(AppError::Overloaded { capacity: "activation key overlap slots", retry_after_secs: 30 });
        }
        let accept_until_unix = now_unix.checked_add(previous_accept_for_secs)
            .ok_or_else(|| AppError::validation("activation key overlap expiry overflow"))?;
        let previous_active = PreviousActivationKey {
            key: std::mem::replace(&mut ring.active, self.encrypt_key(key_id, &key).map_err(to_app_error)?),
            accept_until_unix,
        };
        ring.previous.push(previous_active);
        ring.previous.sort_by(|left, right| left.key.key_id.cmp(&right.key.key_id));
        ring.used_key_ids.push(key_id.to_owned());
        ring.generation = ring.generation.checked_add(1)
            .ok_or_else(|| AppError::Storage("activation keyring generation exhausted".into()))?;
        self.write_ring(&ring).map_err(to_app_error)?;
        let persisted = self.read_ring().map_err(to_app_error)?;
        let recovered = self.decrypt_key(&persisted.active).map_err(to_app_error)?;
        if recovered.key_id() != key_id || recovered.key_bytes() != &*key {
            return Err(AppError::Storage("activation key protection readback did not match the rotated key".into()));
        }
        Ok(persisted.generation)
    }

    /// Current monotonic keyring generation (metadata only).
    pub fn generation(&self) -> Result<u64, AppError> {
        self.read_ring().map(|ring| ring.generation).map_err(to_app_error)
    }

    fn encrypt_key(&self, key_id: &str, key: &[u8; 32]) -> Result<EncryptedActivationKey, ActivationKeyStoreError> {
        let ciphertext = self.secrets.encrypt(key).map_err(|_| ActivationKeyStoreError::Encryption)?;
        if ciphertext.is_empty() || ciphertext.len() > MAX_ENCRYPTED_KEY_BYTES {
            return Err(ActivationKeyStoreError::Integrity("encrypted key size is outside policy"));
        }
        Ok(EncryptedActivationKey { key_id: key_id.to_owned(), ciphertext_hex: hex::encode(ciphertext) })
    }

    fn decrypt_key(&self, encrypted: &EncryptedActivationKey) -> Result<RemoteProxyActivationKeyMaterial, ActivationKeyStoreError> {
        validate_key_id(&encrypted.key_id)?;
        if encrypted.ciphertext_hex.is_empty()
            || encrypted.ciphertext_hex.len() > MAX_ENCRYPTED_KEY_BYTES * 2
            || encrypted.ciphertext_hex.len() % 2 != 0
            || !encrypted.ciphertext_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ActivationKeyStoreError::Integrity("encrypted key encoding is invalid"));
        }
        let ciphertext = hex::decode(&encrypted.ciphertext_hex)
            .map_err(|_| ActivationKeyStoreError::Integrity("encrypted key encoding is invalid"))?;
        let plaintext = Zeroizing::new(self.secrets.decrypt(&ciphertext).map_err(|_| ActivationKeyStoreError::Decryption)?);
        if plaintext.len() != 32 {
            return Err(ActivationKeyStoreError::Integrity("decrypted activation key is not 256 bits"));
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(plaintext.as_slice());
        RemoteProxyActivationKeyMaterial::from_zeroizing(encrypted.key_id.clone(), key)
            .map_err(|_| ActivationKeyStoreError::Integrity("activation key ID is invalid"))
    }

    fn read_ring(&self) -> Result<EncryptedActivationKeyRing, ActivationKeyStoreError> {
        let file = self.open_keyring_read()?;
        let metadata = file.metadata()?;
        if metadata.len() == 0 || metadata.len() > MAX_KEYRING_BYTES as u64 {
            return Err(ActivationKeyStoreError::Integrity("keyring file size is outside policy"));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take((MAX_KEYRING_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_KEYRING_BYTES {
            return Err(ActivationKeyStoreError::Integrity("keyring file exceeds its size limit"));
        }
        let ring: EncryptedActivationKeyRing = serde_json::from_slice(&bytes)
            .map_err(|_| ActivationKeyStoreError::Integrity("keyring document is invalid"))?;
        validate_ring(&ring)?;
        Ok(ring)
    }

    fn write_ring(&self, ring: &EncryptedActivationKeyRing) -> Result<(), ActivationKeyStoreError> {
        verify_private_directory(&self.root)?;
        validate_ring(ring)?;
        let bytes = serde_json::to_vec(ring)
            .map_err(|_| ActivationKeyStoreError::Integrity("keyring serialization failed"))?;
        if bytes.len() > MAX_KEYRING_BYTES {
            return Err(ActivationKeyStoreError::Integrity("keyring exceeds its size limit"));
        }
        let temporary = CString::new(format!(".{}.{}.tmp", self.key_name.to_string_lossy(), Uuid::new_v4()))
            .map_err(|_| ActivationKeyStoreError::Integrity("temporary keyring filename is invalid"))?;
        let result = (|| {
            let mut file = openat_file(
                &self.root,
                &temporary,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                FILE_MODE as libc::mode_t,
            )?;
            verify_private_file(&file)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            // renameat replaces the directory entry itself (never follows a
            // symlink) and both names are relative to the pinned root fd.
            // SAFETY: both C strings are NUL-terminated and root is a live fd.
            let renamed = unsafe {
                libc::renameat(self.root.as_raw_fd(), temporary.as_ptr(), self.root.as_raw_fd(), self.key_name.as_ptr())
            };
            if renamed != 0 {
                return Err(ActivationKeyStoreError::Io(std::io::Error::last_os_error()));
            }
            self.root.sync_all()?;
            let readback = self.open_keyring_read()?;
            verify_private_file(&readback)?;
            Ok::<(), ActivationKeyStoreError>(())
        })();
        if result.is_err() {
            // SAFETY: unlinkat removes only the named temporary entry under
            // the pinned directory. It cannot follow a symlink.
            unsafe { libc::unlinkat(self.root.as_raw_fd(), temporary.as_ptr(), 0); }
        }
        result
    }

    fn open_keyring_read(&self) -> Result<File, ActivationKeyStoreError> {
        verify_private_directory(&self.root)?;
        let file = openat_file(
            &self.root,
            &self.key_name,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        verify_private_file(&file)?;
        Ok(file)
    }

    fn acquire_lock(&self) -> Result<ActivationKeyStoreLock, ActivationKeyStoreError> {
        verify_private_directory(&self.root)?;
        let file = openat_file(
            &self.root,
            &self.lock_name,
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            FILE_MODE as libc::mode_t,
        )?;
        verify_private_file(&file)?;
        self.root.sync_all()?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            // SAFETY: flock only borrows the live file descriptor and does not
            // retain the pointer; the RAII guard releases the same fd on drop.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::WouldBlock && error.kind() != std::io::ErrorKind::Interrupted {
                return Err(ActivationKeyStoreError::Io(error));
            }
            if Instant::now() >= deadline {
                return Err(ActivationKeyStoreError::LockTimeout);
            }
            thread::sleep(LOCK_POLL);
        }
        // Reopen after acquisition and compare the named inode to the held
        // descriptor. This rejects lock-path replacement races.
        let named = openat_file(
            &self.root,
            &self.lock_name,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        let held_metadata = file.metadata()?;
        let named_metadata = named.metadata()?;
        if held_metadata.dev() != named_metadata.dev() || held_metadata.ino() != named_metadata.ino() {
            return Err(ActivationKeyStoreError::Integrity("activation key lock path changed while acquiring lock"));
        }
        Ok(ActivationKeyStoreLock { file })
    }
}

impl RemoteProxyActivationKeyProviderPort for ProtectedFileActivationKeyProvider {
    fn current_key(&self) -> Result<RemoteProxyActivationKeyMaterial, AppError> {
        let ring = self.read_ring().map_err(to_app_error)?;
        self.decrypt_key(&ring.active).map_err(to_app_error)
    }

    fn key_by_id(&self, key_id: &str, now_unix: i64) -> Result<RemoteProxyActivationKeyMaterial, AppError> {
        validate_key_id(key_id).map_err(to_app_error)?;
        if now_unix <= 0 {
            return Err(AppError::validation("activation key lookup time must be positive"));
        }
        let ring = self.read_ring().map_err(to_app_error)?;
        if ring.active.key_id == key_id {
            return self.decrypt_key(&ring.active).map_err(to_app_error);
        }
        let previous = ring.previous.iter()
            .find(|entry| entry.key.key_id == key_id && now_unix < entry.accept_until_unix)
            .ok_or_else(|| to_app_error(ActivationKeyStoreError::Unavailable))?;
        self.decrypt_key(&previous.key).map_err(to_app_error)
    }
}

struct ActivationKeyStoreLock {
    file: File,
}

impl Drop for ActivationKeyStoreLock {
    fn drop(&mut self) {
        // SAFETY: the file remains open for the duration of this guard.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn validate_key_id(value: &str) -> Result<(), ActivationKeyStoreError> {
    if value.is_empty() || value.len() > MAX_KEY_ID_BYTES
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(ActivationKeyStoreError::Integrity("activation key ID is invalid"));
    }
    Ok(())
}

fn validate_ring(ring: &EncryptedActivationKeyRing) -> Result<(), ActivationKeyStoreError> {
    if ring.schema_version != KEYRING_SCHEMA_VERSION
        || ring.generation == 0
        || ring.previous.len() > MAX_PREVIOUS_KEYS
        || ring.used_key_ids.is_empty()
        || ring.used_key_ids.len() > MAX_USED_KEY_IDS
        || ring.generation != ring.used_key_ids.len() as u64
    {
        return Err(ActivationKeyStoreError::Integrity("keyring version, generation or history size is invalid"));
    }
    validate_encrypted_key(&ring.active)?;
    let mut seen = std::collections::BTreeSet::new();
    for key_id in &ring.used_key_ids {
        validate_key_id(key_id)?;
        if !seen.insert(key_id.as_str()) {
            return Err(ActivationKeyStoreError::Integrity("keyring key ID tombstones contain duplicates"));
        }
    }
    if !seen.contains(ring.active.key_id.as_str()) {
        return Err(ActivationKeyStoreError::Integrity("active key ID is absent from key ID tombstones"));
    }
    let mut live_ids = std::collections::BTreeSet::new();
    live_ids.insert(ring.active.key_id.as_str());
    for previous in &ring.previous {
        validate_encrypted_key(&previous.key)?;
        if previous.accept_until_unix <= 0
            || !seen.contains(previous.key.key_id.as_str())
            || !live_ids.insert(previous.key.key_id.as_str())
        {
            return Err(ActivationKeyStoreError::Integrity("keyring history contains an expired, duplicate or untracked entry"));
        }
    }
    Ok(())
}

fn validate_encrypted_key(key: &EncryptedActivationKey) -> Result<(), ActivationKeyStoreError> {
    validate_key_id(&key.key_id)?;
    if key.ciphertext_hex.is_empty()
        || key.ciphertext_hex.len() > MAX_ENCRYPTED_KEY_BYTES * 2
        || key.ciphertext_hex.len() % 2 != 0
        || !key.ciphertext_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ActivationKeyStoreError::Integrity("encrypted key encoding is invalid"));
    }
    Ok(())
}

fn validate_keyring_name(name: &str) -> Result<(), ActivationKeyStoreError> {
    if name.is_empty() || name.len() > 128
        || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || name == "." || name == ".."
    {
        return Err(ActivationKeyStoreError::Integrity("keyring filename is invalid"));
    }
    Ok(())
}

fn open_private_root(path: &Path) -> Result<File, ActivationKeyStoreError> {
    if !path.is_absolute() || fs::canonicalize(path)?.as_path() != path {
        return Err(ActivationKeyStoreError::Integrity("keyring parent must be an absolute canonical path"));
    }
    let mut root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open("/")?;
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(value) => {
                let name = CString::new(value.to_string_lossy().as_bytes())
                    .map_err(|_| ActivationKeyStoreError::Integrity("keyring parent component is invalid"))?;
                root = openat_file(
                    &root,
                    &name,
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    0,
                )?;
                verify_traversal_directory(&root)?;
            }
            _ => return Err(ActivationKeyStoreError::Integrity("keyring parent path is not normalized")),
        }
    }
    verify_private_directory(&root)?;
    Ok(root)
}

fn openat_owned(parent: &File, name: &CString, flags: i32, mode: libc::mode_t) -> std::io::Result<OwnedFd> {
    // SAFETY: `name` is a valid NUL-terminated component, and the parent fd is
    // held by a live `File`. A successful call returns a fresh owned fd.
    let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, mode) };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

fn openat_file(parent: &File, name: &CString, flags: i32, mode: libc::mode_t) -> std::io::Result<File> {
    Ok(File::from(openat_owned(parent, name, flags, mode)?))
}

fn verify_traversal_directory(directory: &File) -> Result<(), ActivationKeyStoreError> {
    let metadata = directory.metadata()?;
    let mode = metadata.permissions().mode() & 0o7777;
    let effective_uid = unsafe { libc::geteuid() };
    let trusted_owner = metadata.uid() == effective_uid || metadata.uid() == 0;
    let writable_by_untrusted = mode & 0o022 != 0
        && !(metadata.uid() == 0 && mode & 0o1000 != 0);
    if !metadata.is_dir() || !trusted_owner || writable_by_untrusted {
        return Err(ActivationKeyStoreError::Integrity("keyring path traverses an untrusted or writable directory"));
    }
    Ok(())
}

fn verify_private_directory(directory: &File) -> Result<(), ActivationKeyStoreError> {
    let metadata = directory.metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o7777 != DIRECTORY_MODE
    {
        return Err(ActivationKeyStoreError::Integrity("keyring directory must be service-owned mode 0700"));
    }
    Ok(())
}

fn verify_private_file(file: &File) -> Result<(), ActivationKeyStoreError> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o7777 != FILE_MODE
    {
        return Err(ActivationKeyStoreError::Integrity("keyring or lock file must be service-owned regular mode 0600"));
    }
    Ok(())
}

fn to_app_error(error: ActivationKeyStoreError) -> AppError {
    match error {
        ActivationKeyStoreError::Unavailable => AppError::Unauthenticated("activation HMAC key is unavailable".into()),
        ActivationKeyStoreError::Decryption | ActivationKeyStoreError::Encryption => AppError::Upstream("activation key protection provider failed".into()),
        ActivationKeyStoreError::Io(_) | ActivationKeyStoreError::LockTimeout => AppError::Storage("activation key store is unavailable".into()),
        ActivationKeyStoreError::Integrity(_) => AppError::Storage("activation key store failed integrity or permission checks".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct TestSecrets;

    impl SecretsPort for TestSecrets {
        fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, AppError> {
            let mut result = b"test-sealed:".to_vec();
            result.extend(plaintext.iter().map(|byte| byte ^ 0xa5));
            Ok(result)
        }
        fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, AppError> {
            let value = ciphertext.strip_prefix(b"test-sealed:")
                .ok_or_else(|| AppError::Unauthenticated("bad test ciphertext".into()))?;
            Ok(value.iter().map(|byte| byte ^ 0xa5).collect())
        }
        fn master_key_path(&self) -> PathBuf { PathBuf::from("/test/master.key") }
    }

    fn fixture(name: &str) -> (TempDir, ProtectedFileActivationKeyProvider) {
        let dir = tempfile::Builder::new().prefix(name).tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("activation.keys");
        let provider = ProtectedFileActivationKeyProvider::new(path, Arc::new(TestSecrets)).unwrap();
        (dir, provider)
    }

    #[test]
    fn initialize_and_load_are_encrypted_and_zeroizing() {
        let (_dir, provider) = fixture("proxy-keys-init");
        provider.initialize("key-01", [7; 32]).unwrap();
        assert_eq!(provider.generation().unwrap(), 1);
        let active = provider.current_key().unwrap();
        assert_eq!(active.key_id(), "key-01");
        assert_eq!(active.key_bytes(), &[7; 32]);
        let bytes = fs::read(&provider.path).unwrap();
        assert!(!bytes.windows(32).any(|window| window == [7; 32]));
        assert_eq!(fs::metadata(&provider.path).unwrap().permissions().mode() & 0o7777, FILE_MODE);
    }

    #[test]
    fn rotation_accepts_previous_key_only_inside_overlap() {
        let (_dir, provider) = fixture("proxy-keys-rotate");
        provider.initialize("key-01", [1; 32]).unwrap();
        assert_eq!(provider.rotate("key-02", [2; 32], 1_000, 150).unwrap(), 2);
        assert_eq!(provider.current_key().unwrap().key_id(), "key-02");
        assert_eq!(provider.key_by_id("key-01", 1_149).unwrap().key_bytes(), &[1; 32]);
        assert!(provider.key_by_id("key-01", 1_150).is_err());
        assert_eq!(provider.key_by_id("key-02", 1_150).unwrap().key_bytes(), &[2; 32]);
    }

    #[test]
    fn rotation_rejects_reused_ids_and_unbounded_history() {
        let (_dir, provider) = fixture("proxy-keys-history");
        provider.initialize("key-01", [1; 32]).unwrap();
        assert!(provider.rotate("key-01", [2; 32], 1_000, 150).is_err());
        for index in 2..=8 {
            let key_id = format!("key-{index:02}");
            provider.rotate(&key_id, [index as u8; 32], 1_000 + index, 600).unwrap();
        }
        assert!(provider.rotate("key-09", [9; 32], 1_020, 600).is_err());
    }

    #[test]
    fn keyring_rejects_duplicate_live_ids_and_generation_tampering() {
        let duplicate = EncryptedActivationKeyRing {
            schema_version: KEYRING_SCHEMA_VERSION,
            generation: 2,
            active: EncryptedActivationKey { key_id: "key-02".into(), ciphertext_hex: "00".into() },
            previous: vec![PreviousActivationKey {
                key: EncryptedActivationKey { key_id: "key-02".into(), ciphertext_hex: "01".into() },
                accept_until_unix: 2_000,
            }],
            used_key_ids: vec!["key-01".into(), "key-02".into()],
        };
        assert!(validate_ring(&duplicate).is_err());
        let mut tampered_generation = duplicate;
        tampered_generation.previous.clear();
        tampered_generation.generation = 99;
        assert!(validate_ring(&tampered_generation).is_err());
    }

    #[test]
    fn retired_key_ids_remain_tombstoned_after_overlap_expires() {
        let (_dir, provider) = fixture("proxy-keys-tombstones");
        provider.initialize("key-01", [1; 32]).unwrap();
        provider.rotate("key-02", [2; 32], 1_000, 150).unwrap();
        // The original key is no longer in the acceptance window. Its ID must
        // nevertheless remain permanently unavailable for new key material.
        assert!(provider.key_by_id("key-01", 1_150).is_err());
        provider.rotate("key-03", [3; 32], 1_151, 150).unwrap();
        assert!(provider.rotate("key-01", [9; 32], 1_152, 150).is_err());
    }

    #[test]
    fn keyring_refuses_symlink_and_unsafe_parent_permissions() {
        let (_dir, provider) = fixture("proxy-keys-symlink");
        provider.initialize("key-01", [1; 32]).unwrap();
        let target = provider.path.with_extension("target");
        fs::rename(&provider.path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &provider.path).unwrap();
        assert!(provider.current_key().is_err());
    }

    #[test]
    fn key_id_is_not_a_path() {
        let (_dir, provider) = fixture("proxy-keys-path");
        assert!(provider.initialize("../escape", [1; 32]).is_err());
    }

    #[test]
    fn parent_mode_is_rechecked_before_every_read() {
        let (dir, provider) = fixture("proxy-keys-parent");
        provider.initialize("key-01", [1; 32]).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
        assert!(provider.current_key().is_err());
    }
}
