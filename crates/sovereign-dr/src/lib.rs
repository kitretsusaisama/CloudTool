//! `sovereign-dr` — authenticated, encrypted whole-host disaster-recovery bundles.
//!
//! The crate intentionally has no dependency on SQLite, Docker, or the backup
//! sink. It owns only the `.sovdr` container format and its verification rules.
//!
//! Payload format: age scrypt-encrypted `tar.zst`. The manifest is authenticated
//! by the outer age container and every member is independently SHA-256 checked.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

pub use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const FORMAT_SCHEMA: &str = "sovereign-dr/1";
pub const MAX_MEMBER_COUNT: usize = 4096;
pub const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
/// Hard limit for the uncompressed contents of a bundle. Files are staged on
/// disk rather than accumulated in RAM; the limit prevents decompression bombs
/// and unbounded disk consumption on an untrusted input.
pub const MAX_TOTAL_MEMBER_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const MAX_SINGLE_MEMBER_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Maximum encrypted bundle and decrypted tar payload size, including headers.
pub const MAX_BUNDLE_FILE_BYTES: u64 = MAX_TOTAL_MEMBER_BYTES + 128 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum DrError {
    #[error("wrong passphrase")]
    WrongPassphrase,
    #[error("tampered bundle: {0}")]
    Tampered(String),
    #[error("path traversal or non-canonical member path: {0}")]
    PathTraversal(String),
    #[error("unsupported tar entry type for {0}")]
    UnsupportedEntryType(String),
    #[error("duplicate archive member: {0}")]
    DuplicateMember(String),
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    #[error("bundle resource limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("missing manifest in bundle")]
    MissingManifest,
    #[error("unknown schema: {0}")]
    UnknownSchema(String),
    #[error("unlisted member in archive: {0}")]
    UnlistedMember(String),
    #[error("missing declared member: {0}")]
    MissingMember(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("tar error: {0}")]
    Tar(String),
    #[error("zstd error: {0}")]
    Zstd(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberKind {
    State,
    MasterKey,
    Config,
    Backup,
    Volume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub path: String,
    pub kind: MemberKind,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInfo {
    pub version: String,
    pub protocol: u32,
    pub target: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Inventory {
    pub apps: usize,
    pub domains: usize,
    pub servers: usize,
    pub jobs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: String,
    pub created_at: i64,
    pub source: SourceInfo,
    pub schema_version: i64,
    pub data_epoch: i64,
    pub live: bool,
    /// Explicitly records whether a portable master key is included.
    #[serde(default)]
    pub key_present: bool,
    pub members: Vec<Member>,
    pub inventory: Inventory,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MemberSpec {
    pub path: String,
    pub kind: MemberKind,
}

/// File-backed input for the streaming writer. The source must be a regular
/// file; symlinks and special files are refused.
#[derive(Debug, Clone)]
pub struct MemberSource {
    pub path: String,
    pub kind: MemberKind,
    pub source: PathBuf,
}

/// A verified bundle. Member bytes are staged in a private temporary directory
/// and are not returned until the outer age authentication, tar structure,
/// manifest, sizes, and all member hashes have passed verification.
pub struct OpenedBundle {
    pub manifest: Manifest,
    temp_dir: tempfile::TempDir,
    members: HashMap<String, PathBuf>,
}

impl std::fmt::Debug for OpenedBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedBundle")
            .field("manifest", &self.manifest)
            .field("member_count", &self.members.len())
            .finish()
    }
}

impl OpenedBundle {
    /// Resolve a verified member's staging path. The path remains valid for
    /// the lifetime of this `OpenedBundle`.
    pub fn member_path(&self, path: &str) -> Option<&Path> {
        self.members.get(path).map(PathBuf::as_path)
    }

    /// Read a verified member. Callers that process large members should use
    /// `member_path` and stream from disk instead.
    pub fn read_member(&self, path: &str) -> Result<Option<Vec<u8>>, DrError> {
        match self.member_path(path) {
            Some(path) => Ok(Some(fs::read(path)?)),
            None => Ok(None),
        }
    }

    /// Copy a verified member to a new path using a same-directory temporary
    /// file, fsync, and a no-clobber install.
    pub fn extract_member_to_file(&self, path: &str, dest: &Path) -> Result<(), DrError> {
        let source = self
            .member_path(path)
            .ok_or_else(|| DrError::MissingMember(path.to_string()))?;
        atomic_copy_no_clobber(source, dest)
    }

    /// Expose the private staging directory for diagnostics without allowing
    /// it to outlive the verified bundle handle.
    pub fn staging_dir(&self) -> &Path {
        self.temp_dir.path()
    }
}

/// Compatibility writer for small, in-memory members. Production export code
/// should use `write_bundle_from_files` so database and volume data are never
/// duplicated in process memory.
#[allow(clippy::too_many_arguments)]
pub fn write_bundle(
    out: &Path,
    passphrase: &SecretString,
    source: SourceInfo,
    schema_version: i64,
    data_epoch: i64,
    live: bool,
    inventory: Inventory,
    notes: Vec<String>,
    members: Vec<(MemberSpec, Vec<u8>)>,
) -> Result<Manifest, DrError> {
    let staging = tempfile::tempdir()?;
    let mut file_members = Vec::with_capacity(members.len());
    for (index, (spec, bytes)) in members.into_iter().enumerate() {
        let path = staging.path().join(format!("member-{index:04}"));
        let mut file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        file_members.push(MemberSource {
            path: spec.path,
            kind: spec.kind,
            source: path,
        });
    }
    write_bundle_from_files(
        out,
        passphrase,
        source,
        schema_version,
        data_epoch,
        live,
        inventory,
        notes,
        file_members,
    )
}

/// Stream regular files into a tar.zst payload, encrypt it with age scrypt,
/// and atomically publish the final `.sovdr` file.
#[allow(clippy::too_many_arguments)]
pub fn write_bundle_from_files(
    out: &Path,
    passphrase: &SecretString,
    source: SourceInfo,
    schema_version: i64,
    data_epoch: i64,
    live: bool,
    inventory: Inventory,
    notes: Vec<String>,
    members: Vec<MemberSource>,
) -> Result<Manifest, DrError> {
    if out.exists() {
        return Err(DrError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to overwrite existing bundle {}", out.display()),
        )));
    }
    if members.is_empty() || members.len() > MAX_MEMBER_COUNT {
        return Err(DrError::LimitExceeded(format!(
            "member count must be 1..={MAX_MEMBER_COUNT}"
        )));
    }

    let mut seen = BTreeSet::new();
    let mut manifest_members = Vec::with_capacity(members.len());
    let mut total = 0_u64;
    for member in &members {
        validate_member_path(&member.path)?;
        if member.path == "manifest.json" {
            return Err(DrError::InvalidManifest(
                "manifest.json is a reserved member path".into(),
            ));
        }
        if !seen.insert(member.path.clone()) {
            return Err(DrError::DuplicateMember(member.path.clone()));
        }
        let metadata = fs::symlink_metadata(&member.source)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(DrError::UnsupportedEntryType(member.path.clone()));
        }
        let size = metadata.len();
        if size > MAX_SINGLE_MEMBER_BYTES {
            return Err(DrError::LimitExceeded(format!(
                "{} is {} bytes; maximum is {}",
                member.path, size, MAX_SINGLE_MEMBER_BYTES
            )));
        }
        total = total.checked_add(size).ok_or_else(|| {
            DrError::LimitExceeded("total member size overflow".into())
        })?;
        if total > MAX_TOTAL_MEMBER_BYTES {
            return Err(DrError::LimitExceeded(format!(
                "total members exceed {} bytes",
                MAX_TOTAL_MEMBER_BYTES
            )));
        }
        let digest = sha256_file(&member.source)?;
        manifest_members.push(Member {
            path: member.path.clone(),
            kind: member.kind,
            sha256: digest,
            size,
        });
    }

    if !manifest_members
        .iter()
        .any(|m| m.path == "state.db" && matches!(m.kind, MemberKind::State))
    {
        return Err(DrError::InvalidManifest(
            "a state.db member with kind=state is required".into(),
        ));
    }
    if manifest_members.iter().any(|m| m.path == "state.db" && !matches!(m.kind, MemberKind::State)) {
        return Err(DrError::InvalidManifest(
            "state.db must have kind=state".into(),
        ));
    }

    let expected_hashes: HashMap<String, String> = manifest_members
        .iter()
        .map(|member| (member.path.clone(), member.sha256.clone()))
        .collect();
    let manifest = Manifest {
        schema: FORMAT_SCHEMA.to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| DrError::InvalidManifest(format!("system clock: {e}")))?
            .as_secs() as i64,
        source,
        schema_version,
        data_epoch,
        live,
        key_present: manifest_members
            .iter()
            .any(|m| matches!(m.kind, MemberKind::MasterKey)),
        members: manifest_members,
        inventory,
        notes,
    };
    validate_manifest(&manifest)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| DrError::InvalidManifest(e.to_string()))?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(DrError::LimitExceeded("manifest exceeds 4 MiB".into()));
    }

    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    // Keep the compressed staging payload on the same filesystem as the
    // final artifact. The CLI's 2x free-space precheck therefore covers both
    // the intermediate tar.zst and the encrypted .sovdr publication.
    let staging = tempfile::tempdir_in(parent)?;
    let compressed_path = staging.path().join("payload.tar.zst");
    {
        let compressed_file = File::create(&compressed_path)?;
        let encoder = zstd::Encoder::new(compressed_file, 3)
            .map_err(|e| DrError::Zstd(e.to_string()))?;
        let mut archive = tar::Builder::new(encoder);

        let mut manifest_header = tar::Header::new_gnu();
        manifest_header.set_entry_type(tar::EntryType::Regular);
        manifest_header.set_size(manifest_bytes.len() as u64);
        manifest_header.set_mode(0o600);
        manifest_header.set_cksum();
        archive
            .append_data(
                &mut manifest_header,
                "manifest.json",
                manifest_bytes.as_slice(),
            )
            .map_err(|e| DrError::Tar(e.to_string()))?;

        for member in &members {
            let metadata = fs::symlink_metadata(&member.source)?;
            if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                return Err(DrError::UnsupportedEntryType(member.path.clone()));
            }
            let mut source_file = open_regular_file(&member.source)?;
            if source_file.metadata()?.len() != metadata.len() {
                return Err(DrError::Tampered(format!("source member {} changed size while exporting", member.path)));
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(metadata.len());
            header.set_mode(0o600);
            header.set_cksum();
            archive
                .append_data(&mut header, &member.path, &mut source_file)
                .map_err(|e| DrError::Tar(e.to_string()))?;
            // A member can be modified while it is being streamed. Re-hash
            // after append so the writer never publishes a bundle whose
            // manifest describes an earlier file version.
            let post_append_hash = sha256_file(&member.source)?;
            let manifest_hash = expected_hashes
                .get(&member.path)
                .ok_or_else(|| DrError::InvalidManifest(format!("missing writer digest for {}", member.path)))?;
            if &post_append_hash != manifest_hash {
                return Err(DrError::Tampered(format!("source member {} changed while exporting", member.path)));
            }
        }
        archive.finish().map_err(|e| DrError::Tar(e.to_string()))?;
        let encoder = archive
            .into_inner()
            .map_err(|e| DrError::Tar(e.to_string()))?;
        let compressed_file = encoder.finish().map_err(|e| DrError::Zstd(e.to_string()))?;
        compressed_file.sync_all()?;
    }

    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    set_private_permissions(temporary.as_file())?;
    let encrypted_file = temporary.reopen()?;
    let encryptor = age::Encryptor::with_user_passphrase(passphrase.clone());
    let mut encrypted_writer = encryptor
        .wrap_output(encrypted_file)
        .map_err(|e| DrError::Crypto(e.to_string()))?;
    let mut compressed = File::open(&compressed_path)?;
    io::copy(&mut compressed, &mut encrypted_writer)?;
    encrypted_writer
        .finish()
        .map_err(|e| DrError::Crypto(e.to_string()))?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(out)
        .map_err(|e| DrError::Io(e.error))?;
    sync_parent(parent)?;

    Ok(manifest)
}

/// Open and fully verify a `.sovdr` bundle before exposing any member.
/// Decryption and decompression are streamed into a private temporary folder.
pub fn open_bundle(path: &Path, passphrase: &SecretString) -> Result<OpenedBundle, DrError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(DrError::UnsupportedEntryType(path.display().to_string()));
    }
    if metadata.len() > MAX_BUNDLE_FILE_BYTES {
        return Err(DrError::LimitExceeded(format!(
            "encrypted bundle is {} bytes; maximum is {}", metadata.len(), MAX_BUNDLE_FILE_BYTES
        )));
    }
    let file = open_regular_file(path)?;
    let decryptor = age::Decryptor::new(file).map_err(|e| DrError::Crypto(e.to_string()))?;
    let identity = age::scrypt::Identity::new(passphrase.clone());
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| match e {
            age::DecryptError::DecryptionFailed
            | age::DecryptError::NoMatchingKeys
            | age::DecryptError::KeyDecryptionFailed => DrError::WrongPassphrase,
            other => DrError::Crypto(other.to_string()),
        })?;

    let staging = tempfile::tempdir()?;
    let compressed_path = staging.path().join("decrypted.tar.zst");
    {
        let mut compressed = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&compressed_path)?;
        copy_authenticated_payload(
            &mut reader,
            &mut compressed,
            MAX_BUNDLE_FILE_BYTES,
        )?;
        compressed.sync_all()?;
    }

    let payload_dir = tempfile::tempdir()?;
    let compressed = File::open(&compressed_path)?;
    let decoder = zstd::Decoder::new(compressed).map_err(|e| DrError::Zstd(e.to_string()))?;
    let mut archive = tar::Archive::new(decoder);
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut extracted: HashMap<String, PathBuf> = HashMap::new();
    let mut seen = BTreeSet::new();
    let mut total = 0_u64;
    let mut count = 0_usize;

    let entries = archive.entries().map_err(|e| DrError::Tar(e.to_string()))?;
    for entry_result in entries {
        let mut entry = entry_result.map_err(|e| DrError::Tar(e.to_string()))?;
        let entry_type = entry.header().entry_type();
        let path = entry
            .path()
            .map_err(|e| DrError::Tar(e.to_string()))?
            .into_owned();
        let path_text = path
            .to_str()
            .ok_or_else(|| DrError::PathTraversal("non-UTF-8 archive member".into()))?
            .to_string();
        validate_member_path(&path_text)?;
        if !entry_type.is_file() {
            return Err(DrError::UnsupportedEntryType(path_text));
        }
        if !seen.insert(path_text.clone()) {
            return Err(DrError::DuplicateMember(path_text));
        }
        count += 1;
        if count > MAX_MEMBER_COUNT + 1 {
            return Err(DrError::LimitExceeded(format!(
                "archive contains more than {MAX_MEMBER_COUNT} members"
            )));
        }
        let declared_size = entry
            .header()
            .size()
            .map_err(|e| DrError::Tar(e.to_string()))?;
        if path_text == "manifest.json" {
            if declared_size > MAX_MANIFEST_BYTES {
                return Err(DrError::LimitExceeded("manifest exceeds 4 MiB".into()));
            }
            let mut bytes = Vec::with_capacity(declared_size as usize);
            entry
                .read_to_end(&mut bytes)
                .map_err(|e| DrError::Tar(e.to_string()))?;
            if bytes.len() as u64 != declared_size {
                return Err(DrError::Tampered("manifest size mismatch".into()));
            }
            manifest_bytes = Some(bytes);
            continue;
        }
        if declared_size > MAX_SINGLE_MEMBER_BYTES {
            return Err(DrError::LimitExceeded(format!(
                "member {path_text} exceeds maximum size"
            )));
        }
        total = total.checked_add(declared_size).ok_or_else(|| {
            DrError::LimitExceeded("total member size overflow".into())
        })?;
        if total > MAX_TOTAL_MEMBER_BYTES {
            return Err(DrError::LimitExceeded("total members exceed 16 GiB".into()));
        }
        let destination = safe_join(payload_dir.path(), &path_text)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)?;
        let copied = io::copy(&mut entry, &mut output)
            .map_err(|e| DrError::Tar(e.to_string()))?;
        output.sync_all()?;
        if copied != declared_size {
            return Err(DrError::Tampered(format!(
                "member {path_text} size mismatch: header {declared_size}, actual {copied}"
            )));
        }
        extracted.insert(path_text, destination);
    }

    let manifest_bytes = manifest_bytes.ok_or(DrError::MissingManifest)?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| DrError::InvalidManifest(e.to_string()))?;
    validate_manifest(&manifest)?;

    let declared_paths: BTreeSet<String> = manifest
        .members
        .iter()
        .map(|m| m.path.clone())
        .collect();
    for path_in_tar in extracted.keys() {
        if !declared_paths.contains(path_in_tar) {
            return Err(DrError::UnlistedMember(path_in_tar.clone()));
        }
    }
    for member in &manifest.members {
        let member_path = extracted
            .get(&member.path)
            .ok_or_else(|| DrError::MissingMember(member.path.clone()))?;
        let metadata = fs::metadata(member_path)?;
        if metadata.len() != member.size {
            return Err(DrError::Tampered(format!(
                "member {} size mismatch: expected {}, got {}",
                member.path,
                member.size,
                metadata.len()
            )));
        }
        let actual_hash = sha256_file(member_path)?;
        if actual_hash != member.sha256 {
            return Err(DrError::Tampered(format!(
                "member {} hash mismatch",
                member.path
            )));
        }
    }

    Ok(OpenedBundle {
        manifest,
        temp_dir: payload_dir,
        members: extracted,
    })
}

fn validate_manifest(manifest: &Manifest) -> Result<(), DrError> {
    if manifest.schema != FORMAT_SCHEMA {
        return Err(DrError::UnknownSchema(manifest.schema.clone()));
    }
    if manifest.created_at <= 0 || manifest.schema_version <= 0 || manifest.data_epoch < 0 {
        return Err(DrError::InvalidManifest(
            "created_at, schema_version, and data_epoch must be non-negative (created_at > 0)".into(),
        ));
    }
    if manifest.source.version.trim().is_empty()
        || manifest.source.version.len() > 128
        || manifest.source.target.trim().is_empty()
        || manifest.source.target.len() > 256
        || manifest.source.protocol == 0
    {
        return Err(DrError::InvalidManifest(
            "source version/target must be bounded and protocol must be non-zero".into(),
        ));
    }
    const MAX_INVENTORY_COUNT: usize = 10_000_000;
    if manifest.inventory.apps > MAX_INVENTORY_COUNT
        || manifest.inventory.domains > MAX_INVENTORY_COUNT
        || manifest.inventory.servers > MAX_INVENTORY_COUNT
        || manifest.inventory.jobs > MAX_INVENTORY_COUNT
        || manifest.notes.len() > 128
        || manifest.notes.iter().any(|note| note.len() > 2048)
    {
        return Err(DrError::LimitExceeded("manifest inventory or notes exceed safety bounds".into()));
    }
    if manifest.members.is_empty() || manifest.members.len() > MAX_MEMBER_COUNT {
        return Err(DrError::LimitExceeded(format!(
            "manifest member count must be 1..={MAX_MEMBER_COUNT}"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut total = 0_u64;
    let mut state_ok = false;
    let mut has_key = false;
    for member in &manifest.members {
        validate_member_path(&member.path)?;
        if member.path == "manifest.json" {
            return Err(DrError::InvalidManifest(
                "manifest.json cannot declare itself".into(),
            ));
        }
        if !seen.insert(member.path.clone()) {
            return Err(DrError::DuplicateMember(member.path.clone()));
        }
        if member.sha256.len() != 64
            || !member
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(DrError::InvalidManifest(format!(
                "member {} has an invalid SHA-256 digest",
                member.path
            )));
        }
        if member.size > MAX_SINGLE_MEMBER_BYTES {
            return Err(DrError::LimitExceeded(format!(
                "member {} exceeds maximum size",
                member.path
            )));
        }
        total = total.checked_add(member.size).ok_or_else(|| {
            DrError::LimitExceeded("total member size overflow".into())
        })?;
        if total > MAX_TOTAL_MEMBER_BYTES {
            return Err(DrError::LimitExceeded("total members exceed 16 GiB".into()));
        }
        match member.kind {
            MemberKind::State if member.path == "state.db" => state_ok = true,
            MemberKind::MasterKey if member.path == "master.key" && member.size <= 1024 => has_key = true,
            MemberKind::Config if member.path == "config/sovereign.toml" && member.size <= 4 * 1024 * 1024 => {}
            MemberKind::Backup if valid_backup_member_path(&member.path) => {}
            MemberKind::Volume if valid_volume_member_path(&member.path) => {}
            _ => {
                return Err(DrError::InvalidManifest(format!(
                    "member path {} does not match kind {:?}",
                    member.path, member.kind
                )))
            }
        }
    }
    if !state_ok {
        return Err(DrError::InvalidManifest(
            "state.db with kind=state is required".into(),
        ));
    }
    if manifest.key_present != has_key {
        return Err(DrError::InvalidManifest(
            "key_present does not match the master.key member".into(),
        ));
    }
    Ok(())
}

fn validate_member_path(path: &str) -> Result<(), DrError> {
    if path.len() > 4096 || path.split('/').any(|part| part.len() > 255) {
        return Err(DrError::PathTraversal(path.to_string()));
    }
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
    {
        return Err(DrError::PathTraversal(path.to_string()));
    }
    let parsed = Path::new(path);
    for component in parsed.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(DrError::PathTraversal(path.to_string()));
        }
    }
    if path.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err(DrError::PathTraversal(path.to_string()));
    }
    Ok(())
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, DrError> {
    validate_member_path(relative)?;
    let mut result = root.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(value) => result.push(value),
            _ => return Err(DrError::PathTraversal(relative.to_string())),
        }
    }
    Ok(result)
}

fn open_regular_file(path: &Path) -> Result<File, DrError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(DrError::UnsupportedEntryType(path.display().to_string()));
    }
    Ok(file)
}

fn copy_authenticated_payload<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    limit: u64,
) -> Result<u64, DrError> {
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)
            .map_err(|error| DrError::Tampered(format!("age payload authentication failed: {error}")))?;
        if count == 0 {
            break;
        }
        total = total.checked_add(count as u64)
            .ok_or_else(|| DrError::LimitExceeded("decrypted payload size overflow".into()))?;
        if total > limit {
            return Err(DrError::LimitExceeded(format!("decrypted tar.zst payload exceeds {limit} bytes")));
        }
        writer.write_all(&buffer[..count])?;
    }
    Ok(total)
}

fn valid_backup_member_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix("backups/") else { return false; };
    name.strip_suffix(".db")
        .is_some_and(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
}

fn valid_volume_member_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    parts.len() == 3
        && parts[0] == "volumes"
        && !parts[1].is_empty()
        && parts[1] != "."
        && parts[1] != ".."
        && parts[1].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && parts[2].len() == 8
        && parts[2].ends_with(".tar")
        && parts[2][..4].bytes().all(|b| b.is_ascii_digit())
}

fn sha256_file(path: &Path) -> Result<String, DrError> {
    let mut file = open_regular_file(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn atomic_copy_no_clobber(source: &Path, destination: &Path) -> Result<(), DrError> {
    if destination.exists() {
        return Err(DrError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to overwrite {}", destination.display()),
        )));
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    set_private_permissions(temp.as_file())?;
    let mut input = open_regular_file(source)?;
    io::copy(&mut input, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(destination)
        .map_err(|e| DrError::Io(e.error))?;
    sync_parent(parent)
}

fn set_private_permissions(file: &File) -> Result<(), DrError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn sync_parent(path: &Path) -> Result<(), DrError> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_source() -> SourceInfo {
        SourceInfo {
            version: "0.9.2".into(),
            protocol: 3,
            target: "x86_64-unknown-linux-musl".into(),
        }
    }

    fn make_bundle(dir: &Path, bytes: Vec<u8>) -> (PathBuf, SecretString) {
        let out = dir.join("fixture.sovdr");
        let pass = SecretString::from("test-only-passphrase-very-long".to_string());
        write_bundle(
            &out,
            &pass,
            test_source(),
            61,
            17,
            false,
            Inventory::default(),
            vec![],
            vec![(
                MemberSpec {
                    path: "state.db".into(),
                    kind: MemberKind::State,
                },
                bytes,
            )],
        )
        .unwrap();
        (out, pass)
    }

    #[test]
    fn ten_megabyte_member_roundtrips_byte_identically() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = (0..10 * 1024 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let (path, pass) = make_bundle(dir.path(), bytes.clone());
        let opened = open_bundle(&path, &pass).unwrap();
        assert_eq!(opened.read_member("state.db").unwrap().unwrap(), bytes);
    }

    #[test]
    fn wrong_passphrase_is_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = make_bundle(dir.path(), b"sqlite fixture".to_vec());
        let wrong = SecretString::from("wrong-passphrase-is-still-long".to_string());
        assert!(matches!(open_bundle(&path, &wrong), Err(DrError::WrongPassphrase)));
    }

    #[test]
    fn writer_rejects_path_traversal_and_duplicate_members() {
        let dir = tempfile::tempdir().unwrap();
        let pass = SecretString::from("test-only-passphrase-very-long".to_string());
        let bytes = b"data".to_vec();
        let traversal = write_bundle(
            &dir.path().join("bad.sovdr"),
            &pass,
            test_source(),
            61,
            0,
            false,
            Inventory::default(),
            vec![],
            vec![(MemberSpec { path: "../escape".into(), kind: MemberKind::State }, bytes.clone())],
        );
        assert!(matches!(traversal, Err(DrError::PathTraversal(_))));
        let duplicate = write_bundle(
            &dir.path().join("duplicate.sovdr"),
            &pass,
            test_source(),
            61,
            0,
            false,
            Inventory::default(),
            vec![],
            vec![
                (MemberSpec { path: "state.db".into(), kind: MemberKind::State }, bytes.clone()),
                (MemberSpec { path: "state.db".into(), kind: MemberKind::State }, bytes),
            ],
        );
        assert!(matches!(duplicate, Err(DrError::DuplicateMember(_))));
    }

    #[test]
    fn encrypted_payload_tamper_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (path, pass) = make_bundle(dir.path(), b"state".to_vec());
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x40;
        fs::write(&path, bytes).unwrap();
        assert!(matches!(open_bundle(&path, &pass), Err(DrError::Tampered(_)) | Err(DrError::Crypto(_))));
    }

    #[test]
    fn volume_member_paths_are_strictly_bounded() {
        assert!(valid_volume_member_path("volumes/shop/0000.tar"));
        assert!(!valid_volume_member_path("volumes/../0000.tar"));
        assert!(!valid_volume_member_path("volumes/shop/sub/0000.tar"));
        assert!(!valid_volume_member_path("volumes/shop/00000.tar"));
        assert!(valid_backup_member_path("backups/abc-123.db"));
        assert!(!valid_backup_member_path("backups/../state.db"));
        assert!(!valid_backup_member_path("backups/nested/abc.db"));
    }

    #[cfg(unix)]
    #[test]
    fn writer_refuses_symlink_sources() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.db");
        fs::write(&real, b"state").unwrap();
        let link = dir.path().join("link.db");
        symlink(&real, &link).unwrap();
        let pass = SecretString::from("test-only-passphrase-very-long".to_string());
        let result = write_bundle_from_files(
            &dir.path().join("symlink.sovdr"),
            &pass,
            test_source(),
            61,
            0,
            false,
            Inventory::default(),
            vec![],
            vec![MemberSource { path: "state.db".into(), kind: MemberKind::State, source: link }],
        );
        assert!(matches!(result, Err(DrError::UnsupportedEntryType(_))));
    }

    #[test]
    fn output_never_overwrites_existing_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let (path, pass) = make_bundle(dir.path(), b"first".to_vec());
        let before = fs::read(&path).unwrap();
        let result = write_bundle(
            &path,
            &pass,
            test_source(),
            61,
            0,
            false,
            Inventory::default(),
            vec![],
            vec![(MemberSpec { path: "state.db".into(), kind: MemberKind::State }, b"second".to_vec())],
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
