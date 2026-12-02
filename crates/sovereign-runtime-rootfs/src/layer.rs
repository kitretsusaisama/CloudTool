use crate::path::{open_parent, open_root, LastComponent};
use serde::{Deserialize, Serialize};
use sha2::{Digest as ShaDigest, Sha256};
use std::ffi::CString;
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use crate::{OwnershipMap, OwnershipMapError};

const HASH_BUFFER_BYTES: usize = 256 * 1024;

/// Resource limits applied while decoding and extracting an OCI filesystem layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerLimits {
    /// Maximum compressed blob size.
    pub max_compressed_bytes: u64,
    /// Maximum total decompressed tar stream size, including headers and padding.
    pub max_expanded_bytes: u64,
    /// Maximum number of archive entries.
    pub max_entries: usize,
    /// Maximum logical size of one regular file.
    pub max_single_file_bytes: u64,
    /// Maximum encoded path length in bytes.
    pub max_path_bytes: usize,
    /// Maximum symlink target length in bytes.
    pub max_symlink_bytes: usize,
}

impl Default for LayerLimits {
    fn default() -> Self {
        Self {
            max_compressed_bytes: 2 * 1024 * 1024 * 1024,
            max_expanded_bytes: 16 * 1024 * 1024 * 1024,
            max_entries: 250_000,
            max_single_file_bytes: 8 * 1024 * 1024 * 1024,
            max_path_bytes: 4096,
            max_symlink_bytes: 4096,
        }
    }
}

impl LayerLimits {
    /// Reject zero or internally inconsistent resource limits.
    pub fn validate(&self) -> Result<(), LayerError> {
        if self.max_compressed_bytes == 0 || self.max_expanded_bytes == 0 || self.max_entries == 0
            || self.max_single_file_bytes == 0 || self.max_path_bytes == 0 || self.max_symlink_bytes == 0
        {
            return Err(LayerError::InvalidLimits("all layer limits must be non-zero".into()));
        }
        if self.max_single_file_bytes > self.max_expanded_bytes {
            return Err(LayerError::InvalidLimits("single-file limit cannot exceed total expanded limit".into()));
        }
        Ok(())
    }
}

/// Supported OCI and Docker-compatible layer compression encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerMediaType {
    /// Uncompressed tar archive.
    Tar,
    /// Gzip-compressed tar archive (including Docker schema-2 layers).
    Gzip,
    /// Zstandard-compressed tar archive.
    Zstd,
}

impl LayerMediaType {
    /// Parse an explicitly supported OCI/Docker layer media type.
    pub fn parse(media_type: &str) -> Result<Self, LayerError> {
        match media_type {
            "application/vnd.oci.image.layer.v1.tar"
            | "application/vnd.docker.image.rootfs.diff.tar" => Ok(Self::Tar),
            "application/vnd.oci.image.layer.v1.tar+gzip"
            | "application/vnd.docker.image.rootfs.diff.tar.gzip" => Ok(Self::Gzip),
            "application/vnd.oci.image.layer.v1.tar+zstd" => Ok(Self::Zstd),
            other => Err(LayerError::UnsupportedMediaType(other.to_owned())),
        }
    }
}

/// Evidence emitted after a compressed layer was verified and safely extracted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerUnpackReport {
    /// SHA-256 digest of the compressed blob.
    pub digest: String,
    /// OCI DiffID: SHA-256 digest of the fully decompressed tar stream.
    pub diff_id: String,
    /// Compressed bytes read from the verified input.
    pub compressed_bytes: u64,
    /// Total decompressed tar stream bytes read.
    pub expanded_bytes: u64,
    /// Number of material archive entries processed.
    pub entries: usize,
    /// Number of OCI whiteout markers found in the layer.
    pub whiteouts: usize,
    /// Whiteout operations to apply when composing this layer over its parent.
    pub whiteout_entries: Vec<LayerWhiteout>,
}

/// OCI layer deletion metadata retained until the layer is composed with its parent.
///
/// Whiteouts are not stored as OverlayFS devices in immutable layer directories:
/// OverlayFS interprets whiteouts in an upper layer, not arbitrary lower directories.
/// Sovereign therefore applies these operations while materializing an image rootfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LayerWhiteout {
    /// Remove a path from all lower layers.
    Remove { path: PathBuf },
    /// Remove every lower-layer child from this directory while retaining the directory.
    Opaque { path: PathBuf },
}

/// Failure validating or extracting an OCI layer.
#[derive(Debug, Error)]
pub enum LayerError {
    /// Layer descriptor metadata is invalid.
    #[error("invalid layer descriptor: {0}")]
    InvalidDescriptor(String),
    /// Limits are invalid.
    #[error("invalid layer limits: {0}")]
    InvalidLimits(String),
    /// Layer compression or media type is not supported.
    #[error("unsupported layer media type: {0}")]
    UnsupportedMediaType(String),
    /// Compressed content fails its descriptor digest or size.
    #[error("compressed layer verification failed: {0}")]
    Verification(String),
    /// Decompression or tar archive processing failed.
    #[error("layer extraction failed: {0}")]
    Archive(#[from] io::Error),
    /// An untrusted archive entry violates the extraction policy.
    #[error("unsafe archive entry: {0}")]
    UnsafeEntry(String),
    /// An archive exceeds the configured resource budget.
    #[error("layer resource limit exceeded: {0}")]
    ResourceLimit(String),
}

/// Verify a compressed blob against its OCI descriptor, then unpack it into
/// an existing private, empty directory using an explicit container-to-host
/// ownership map. The map is mandatory: extracting as a privileged broker and
/// preserving arbitrary archive UIDs/GIDs would create host-owned files using
/// attacker-controlled IDs.
pub fn unpack_verified_layer<R: Read + Seek>(
    reader: &mut R,
    descriptor: &sovereign_runtime_image::OciDescriptor,
    destination: &Path,
    limits: &LayerLimits,
    ownership: &OwnershipMap,
) -> Result<LayerUnpackReport, LayerError> {
    limits.validate()?;
    descriptor.validate().map_err(LayerError::InvalidDescriptor)?;
    if descriptor.size > limits.max_compressed_bytes {
        return Err(LayerError::ResourceLimit(format!("compressed size {} exceeds {}", descriptor.size, limits.max_compressed_bytes)));
    }
    let media_type = LayerMediaType::parse(&descriptor.media_type)?;
    validate_destination(destination)?;
    verify_compressed(reader, descriptor)?;

    // OCI whiteouts are retained as explicit layer metadata. They are applied
    // while composing this diff over its parent, before same-layer files are copied.
    reader.seek(SeekFrom::Start(0))?;
    let whiteouts = scan_whiteouts(decoded_reader(reader, media_type)?, limits)?;

    reader.seek(SeekFrom::Start(0))?;
    let unpacked = unpack_tar(decoded_reader(reader, media_type)?, destination, limits, ownership)?;
    Ok(LayerUnpackReport {
        digest: descriptor.digest.to_string(),
        diff_id: unpacked.diff_id,
        compressed_bytes: descriptor.size,
        expanded_bytes: unpacked.expanded_bytes,
        entries: unpacked.entries,
        whiteouts: whiteouts.len(),
        whiteout_entries: whiteouts,
    })
}

struct Unpacked {
    expanded_bytes: u64,
    entries: usize,
    diff_id: String,
}

struct CappedReader<R> {
    inner: R,
    limit: u64,
    read: u64,
    hasher: Sha256,
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() { return Ok(0); }
        let remaining = self.limit.saturating_sub(self.read);
        let allowed = buffer.len().min(remaining.saturating_add(1).min(usize::MAX as u64) as usize);
        let count = self.inner.read(&mut buffer[..allowed])?;
        if count as u64 > remaining {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "decompressed layer exceeds configured expansion limit"));
        }
        self.read = self.read.saturating_add(count as u64);
        self.hasher.update(&buffer[..count]);
        Ok(count)
    }
}

fn decoded_reader<'a, R: Read + 'a>(reader: &'a mut R, media_type: LayerMediaType) -> Result<Box<dyn Read + 'a>, LayerError> {
    let buffered = BufReader::with_capacity(256 * 1024, reader);
    match media_type {
        LayerMediaType::Tar => Ok(Box::new(buffered)),
        LayerMediaType::Gzip => Ok(Box::new(flate2::read::MultiGzDecoder::new(buffered))),
        LayerMediaType::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(buffered)
                .map_err(|error| LayerError::Archive(io::Error::new(io::ErrorKind::InvalidData, format!("zstd decoder initialization failed: {error}"))))?;
            Ok(Box::new(decoder))
        }
    }
}

fn verify_compressed<R: Read + Seek>(reader: &mut R, descriptor: &sovereign_runtime_image::OciDescriptor) -> Result<(), LayerError> {
    reader.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut count = 0u64;
    let mut buffer = vec![0u8; HASH_BUFFER_BYTES];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 { break; }
        count = count.checked_add(read as u64).ok_or_else(|| LayerError::ResourceLimit("compressed byte count overflow".into()))?;
        if count > descriptor.size {
            return Err(LayerError::Verification("input contains more bytes than descriptor size".into()));
        }
        hasher.update(&buffer[..read]);
    }
    let actual = sovereign_runtime_image::Digest::from_bytes(&hasher.finalize());
    if count != descriptor.size || actual != descriptor.digest {
        return Err(LayerError::Verification(format!("descriptor={} size={}, actual={} size={count}", descriptor.digest, descriptor.size, actual)));
    }
    Ok(())
}

/// Reject xattrs and POSIX ACL metadata until Sovereign has an explicit
/// security-reviewed allowlist and namespace translation policy. Silently
/// dropping file capabilities or ACLs changes the image's execution semantics.
fn reject_unhandled_xattrs<R: Read>(entry: &mut tar::Entry<'_, R>, path: &Path) -> Result<(), LayerError> {
    let Some(extensions) = entry.pax_extensions()? else { return Ok(()); };
    for extension in extensions {
        let extension = extension?;
        let key = extension.key_bytes();
        if is_xattr_extension(key) {
            return Err(LayerError::UnsafeEntry(format!(
                "{} carries unsupported xattr/ACL metadata ({})",
                path.display(),
                String::from_utf8_lossy(key),
            )));
        }
    }
    Ok(())
}

fn is_xattr_extension(key: &[u8]) -> bool {
    key.starts_with(b"SCHILY.xattr.")
        || key.starts_with(b"LIBARCHIVE.xattr.")
        || key.starts_with(b"SCHILY.acl.")
        || key.starts_with(b"LIBARCHIVE.acl.")
}

fn scan_whiteouts<R: Read>(reader: R, limits: &LayerLimits) -> Result<Vec<LayerWhiteout>, LayerError> {
    let mut capped = CappedReader { inner: reader, limit: limits.max_expanded_bytes, read: 0, hasher: Sha256::new() };
    let mut archive = tar::Archive::new(&mut capped);
    let mut whiteouts = Vec::new();
    let mut entry_count = 0usize;
    {
        for entry_result in archive.entries()? {
            let mut entry = entry_result?;
            entry_count = entry_count.checked_add(1).ok_or_else(|| LayerError::ResourceLimit("archive entry count overflow".into()))?;
            if entry_count > limits.max_entries {
                return Err(LayerError::ResourceLimit(format!("archive exceeds {} entries", limits.max_entries)));
            }
            let path = entry.path()?.into_owned();
            validate_archive_path(&path, limits.max_path_bytes)?;
            reject_unhandled_xattrs(&mut entry, &path)?;
            let Some(name) = path.file_name() else { continue };
            let name = name.as_bytes();
            if let Some(hidden) = name.strip_prefix(b".wh.") {
                if hidden.is_empty() || hidden == b"." || hidden == b".." {
                    return Err(LayerError::UnsafeEntry(format!("invalid whiteout marker {}", path.display())));
                }
                if !entry.header().entry_type().is_file() || entry.size() != 0 {
                    return Err(LayerError::UnsafeEntry(format!("OCI whiteout {} must be an empty regular file", path.display())));
                }
                let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
                if hidden == b".wh..opq" {
                    whiteouts.push(LayerWhiteout::Opaque { path: parent });
                } else {
                    let target = parent.join(std::ffi::OsStr::from_bytes(hidden));
                    validate_archive_path(&target, limits.max_path_bytes)?;
                    whiteouts.push(LayerWhiteout::Remove { path: target });
                }
            } else if entry.header().entry_type().is_character_special() {
                let major = entry.header().device_major()?.unwrap_or(u32::MAX);
                let minor = entry.header().device_minor()?.unwrap_or(u32::MAX);
                if major != 0 || minor != 0 || entry.size() != 0 {
                    return Err(LayerError::UnsafeEntry(format!("unsupported character device in image layer: {} ({major}:{minor})", path.display())));
                }
                whiteouts.push(LayerWhiteout::Remove { path });
            }
            if whiteouts.len() > limits.max_entries {
                return Err(LayerError::ResourceLimit("whiteout count exceeds archive entry limit".into()));
            }
        }
    }
    let mut capped = archive.into_inner();
    drain_zero_padding(&mut capped)?;
    Ok(whiteouts)
}

fn unpack_tar<R: Read>(
    reader: R,
    destination: &Path,
    limits: &LayerLimits,
    ownership: &OwnershipMap,
) -> Result<Unpacked, LayerError> {
    let mut capped = CappedReader { inner: reader, limit: limits.max_expanded_bytes, read: 0, hasher: Sha256::new() };
    let mut archive = tar::Archive::new(&mut capped);
    // Permissions and ownership are applied after the archive is fully unpacked.
    // This prevents a hostile directory mode (000/0555) from blocking extraction
    // of later children and avoids chowning a directory before it is populated.
    archive.set_preserve_permissions(false);
    // Never let the tar crate chown files to archive-provided host IDs. It first
    // creates files as the broker identity; we then translate UID/GID through
    // the fixed, validated runtime mapping using descriptor-relative fchownat.
    archive.set_preserve_ownerships(false);
    archive.set_preserve_mtime(false);
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(true);

    let root = open_root(destination)?;
    let mut entry_count = 0usize;
    let mut logical_bytes = 0u64;
    let mut metadata = std::collections::BTreeMap::<PathBuf, EntryMetadata>::new();
    {
        let entries = archive.entries()?;
        for entry_result in entries {
            let mut entry = entry_result?;
            entry_count = entry_count.checked_add(1).ok_or_else(|| LayerError::ResourceLimit("archive entry count overflow".into()))?;
            if entry_count > limits.max_entries {
                return Err(LayerError::ResourceLimit(format!("archive exceeds {} entries", limits.max_entries)));
            }
            let path = entry.path()?.into_owned();
            validate_archive_path(&path, limits.max_path_bytes)?;
            reject_unhandled_xattrs(&mut entry, &path)?;
            if path.as_os_str().is_empty() || !path.components().any(|component| matches!(component, Component::Normal(_))) { continue; }
            let entry_type = entry.header().entry_type();
            let name = path.file_name().map(|name| name.as_bytes()).unwrap_or_default();

            // Whiteout records were applied before this pass. They are metadata,
            // not visible files in the extracted layer.
            if name.starts_with(b".wh.") {
                if !entry_type.is_file() || entry.size() != 0 {
                    return Err(LayerError::UnsafeEntry(format!("malformed whiteout marker {}", path.display())));
                }
                continue;
            }
            if entry_type.is_character_special() {
                let major = entry.header().device_major()?.unwrap_or(u32::MAX);
                let minor = entry.header().device_minor()?.unwrap_or(u32::MAX);
                if major == 0 && minor == 0 && entry.size() == 0 { continue; }
                return Err(LayerError::UnsafeEntry(format!("image layer contains unsupported device node {} ({major}:{minor})", path.display())));
            }
            if entry_type.is_block_special() || entry_type.is_fifo() {
                return Err(LayerError::UnsafeEntry(format!("image layer contains a device or FIFO node at {}", path.display())));
            }

            let size = entry.size();
            if size > limits.max_single_file_bytes {
                return Err(LayerError::ResourceLimit(format!("entry {} is {size} bytes; per-file limit is {}", path.display(), limits.max_single_file_bytes)));
            }
            logical_bytes = logical_bytes.checked_add(size)
                .ok_or_else(|| LayerError::ResourceLimit("logical layer byte count overflow".into()))?;
            if logical_bytes > limits.max_expanded_bytes {
                return Err(LayerError::ResourceLimit("sum of file payload sizes exceeds expanded-byte limit".into()));
            }
            if entry_type.is_symlink() {
                if let Some(target) = entry.link_name()? {
                    if target.as_os_str().as_bytes().len() > limits.max_symlink_bytes {
                        return Err(LayerError::ResourceLimit(format!("symlink target at {} exceeds limit", path.display())));
                    }
                }
            }

            let archive_uid = entry.header().uid()?;
            let archive_gid = entry.header().gid()?;
            let host_uid = ownership.host_uid(archive_uid)?;
            let host_gid = ownership.host_gid(archive_gid)?;

            if entry_type.is_hard_link() {
                let source = entry.link_name()?.ok_or_else(|| LayerError::UnsafeEntry(format!("hard link at {} has no target", path.display())))?;
                validate_archive_path(&source, limits.max_path_bytes)?;
                ensure_hardlink_owner(root.as_fd(), &source, host_uid, host_gid)?;
                link_inside_root(root.as_fd(), &source, &path)?;
                continue;
            }
            if !(entry_type.is_file() || entry_type.is_dir() || entry_type.is_symlink() || entry_type.is_contiguous()) {
                return Err(LayerError::UnsafeEntry(format!("unsupported tar entry type at {}", path.display())));
            }

            let unpacked = entry.unpack_in(destination)?;
            if !unpacked {
                return Err(LayerError::UnsafeEntry(format!("tar library rejected path {} as escaping extraction root", path.display())));
            }
            metadata.insert(path.clone(), EntryMetadata {
                uid: host_uid,
                gid: host_gid,
                mode: entry.header().mode()?,
                mtime: entry.header().mtime()?,
                directory: entry_type.is_dir(),
                symlink: entry_type.is_symlink(),
            });
        }
    }
    let mut capped = archive.into_inner();
    drain_zero_padding(&mut capped)?;
    apply_entry_metadata(root.as_fd(), metadata)?;
    let diff_id = sovereign_runtime_image::Digest::from_bytes(&capped.hasher.clone().finalize()).to_string();
    Ok(Unpacked { expanded_bytes: capped.read, entries: entry_count, diff_id })
}

#[derive(Debug, Clone)]
struct EntryMetadata {
    uid: u32,
    gid: u32,
    mode: u32,
    mtime: u64,
    directory: bool,
    symlink: bool,
}

fn apply_entry_metadata(
    root: BorrowedFd<'_>,
    metadata: std::collections::BTreeMap<PathBuf, EntryMetadata>,
) -> Result<(), LayerError> {
    let mut entries: Vec<_> = metadata.into_iter().collect();
    // Apply regular files/symlinks first, then directories deepest-first. Directory
    // ownership/modes are last so extraction never loses traversal permission.
    entries.sort_by(|(left_path, left), (right_path, right)| {
        left.directory.cmp(&right.directory).then_with(|| {
            if left.directory && right.directory {
                right_path.components().count().cmp(&left_path.components().count())
            } else {
                left_path.cmp(right_path)
            }
        })
    });
    for (path, entry) in entries {
        let (parent, name) = open_parent(root, &path)?;
        // SAFETY: parent is descriptor-resolved under the private extraction root.
        let chown = unsafe { libc::fchownat(parent.as_raw_fd(), name.as_ptr(), entry.uid, entry.gid, libc::AT_SYMLINK_NOFOLLOW) };
        if chown != 0 { return Err(LayerError::Archive(io::Error::last_os_error())); }
        let times = [
            libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
            libc::timespec { tv_sec: entry.mtime as libc::time_t, tv_nsec: 0 },
        ];
        if entry.symlink {
            // SAFETY: timestamps are valid and AT_SYMLINK_NOFOLLOW keeps the link itself addressed.
            let result = unsafe { libc::utimensat(parent.as_raw_fd(), name.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
            if result != 0 { return Err(LayerError::Archive(io::Error::last_os_error())); }
        } else {
            let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
            if entry.directory { flags |= libc::O_DIRECTORY; }
            // SAFETY: parent/name identify the entry under the private root.
            let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
            if raw < 0 { return Err(LayerError::Archive(io::Error::last_os_error())); }
            // SAFETY: raw is a newly opened descriptor.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
            // SAFETY: fd remains live for fchmod/futimens.
            if unsafe { libc::fchmod(fd.as_raw_fd(), entry.mode & 0o7777) } != 0 {
                return Err(LayerError::Archive(io::Error::last_os_error()));
            }
            if unsafe { libc::futimens(fd.as_raw_fd(), times.as_ptr()) } != 0 {
                return Err(LayerError::Archive(io::Error::last_os_error()));
            }
        }
    }
    Ok(())
}

fn ensure_hardlink_owner(root: BorrowedFd<'_>, source: &Path, expected_uid: u32, expected_gid: u32) -> Result<(), LayerError> {
    let (parent, name) = open_parent(root, source)?;
    // SAFETY: stat is an output struct and parent/name are valid confined handles.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::fstatat(parent.as_raw_fd(), name.as_ptr(), &mut status, libc::AT_SYMLINK_NOFOLLOW) };
    if result != 0 { return Err(LayerError::Archive(io::Error::last_os_error())); }
    if (status.st_mode & libc::S_IFMT) != libc::S_IFREG || status.st_uid != expected_uid || status.st_gid != expected_gid {
        return Err(LayerError::UnsafeEntry(format!("hard-link target {} is not a regular file with matching mapped ownership", source.display())));
    }
    Ok(())
}

fn link_inside_root(root: BorrowedFd<'_>, source: &Path, destination: &Path) -> Result<(), LayerError> {
    let (source_parent, source_name) = open_parent(root, source)?;
    let (destination_parent, destination_name) = open_parent(root, destination)?;
    remove_at(destination_parent.as_fd(), &destination_name)?;
    // SAFETY: both parents are confined directory descriptors; flags 0 links
    // the source directory entry itself and does not follow a symlink target.
    let result = unsafe {
        libc::linkat(source_parent.as_raw_fd(), source_name.as_ptr(), destination_parent.as_raw_fd(), destination_name.as_ptr(), 0)
    };
    if result != 0 { return Err(LayerError::Archive(io::Error::last_os_error())); }
    Ok(())
}

fn drain_zero_padding<R: Read>(reader: &mut R) -> Result<(), LayerError> {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 { return Ok(()); }
        if buffer[..count].iter().any(|byte| *byte != 0) {
            return Err(LayerError::UnsafeEntry("non-zero data follows the tar end marker".into()));
        }
    }
}

fn validate_archive_path(path: &Path, max_bytes: usize) -> Result<(), LayerError> {
    let encoded = path.as_os_str().as_bytes();
    if encoded.len() > max_bytes { return Err(LayerError::ResourceLimit(format!("archive path length {} exceeds {max_bytes}", encoded.len()))); }
    if encoded.contains(&0) { return Err(LayerError::UnsafeEntry("archive path contains NUL".into())); }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::RootDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(LayerError::UnsafeEntry(format!("archive path is not relative and normalized: {}", path.display())));
            }
        }
    }
    Ok(())
}

fn validate_destination(destination: &Path) -> Result<(), LayerError> {
    let metadata = fs::symlink_metadata(destination)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(LayerError::UnsafeEntry("layer extraction target must be a real directory".into()));
    }
    let canonical = destination.canonicalize()?;
    if canonical != destination {
        return Err(LayerError::UnsafeEntry("layer extraction target must be canonical".into()));
    }
    if fs::read_dir(destination)?.next().is_some() {
        return Err(LayerError::UnsafeEntry("layer extraction target must be empty".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};
    use std::io::Cursor;
    use sovereign_runtime_api::{IdMapping, SetgroupsPolicy, UserNamespaceMapping};

    fn test_ownership() -> OwnershipMap {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        OwnershipMap::new(UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: if uid == 0 { 100_000 } else { uid }, length: 1 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: if gid == 0 { 200_000 } else { gid }, length: 1 }],
            setgroups: SetgroupsPolicy::Deny,
        }).unwrap()
    }

    fn header(size: u64, mode: u32) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        header
    }

    fn descriptor(bytes: &[u8], media_type: &str) -> sovereign_runtime_image::OciDescriptor {
        use std::collections::BTreeMap;
        sovereign_runtime_image::OciDescriptor {
            media_type: media_type.into(),
            digest: sovereign_runtime_image::Digest::from_bytes(&Sha256::digest(bytes)),
            size: bytes.len() as u64,
            platform: None,
            annotations: BTreeMap::new(),
            urls: Vec::new(),
        }
    }

    fn make_tar(entries: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        entries(&mut builder);
        builder.finish().unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn xattr_and_acl_pax_extensions_are_explicitly_rejected() {
        assert!(is_xattr_extension(b"SCHILY.xattr.security.capability"));
        assert!(is_xattr_extension(b"LIBARCHIVE.xattr.user.comment"));
        assert!(is_xattr_extension(b"SCHILY.acl.access"));
        assert!(is_xattr_extension(b"LIBARCHIVE.acl.default"));
        assert!(!is_xattr_extension(b"path"));
        assert!(!is_xattr_extension(b"mtime"));
    }

    #[test]
    fn rejects_archives_that_carry_xattr_metadata_in_pax_headers() {
        let tar_bytes = make_tar(|builder| {
            builder.append_pax_extensions([("SCHILY.xattr.security.capability", b"capability-payload".as_slice())]).unwrap();
            builder.append_data(&mut header(1, 0o755), "bin/tool", &b"x"[..]).unwrap();
        });
        let desc = descriptor(&tar_bytes, "application/vnd.oci.image.layer.v1.tar");
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();
        let result = unpack_verified_layer(
            &mut Cursor::new(tar_bytes),
            &desc,
            &destination,
            &LayerLimits::default(),
            &test_ownership(),
        );
        assert!(matches!(result, Err(LayerError::UnsafeEntry(message)) if message.contains("security.capability")));
        assert!(fs::read_dir(destination).unwrap().next().is_none());
    }

    #[test]
    fn verifies_digest_and_extracts_regular_files() {
        let tar_bytes = make_tar(|builder| {
            builder.append_data(&mut header(5, 0o644), "app.txt", &b"hello"[..]).unwrap();
        });
        let desc = descriptor(&tar_bytes, "application/vnd.oci.image.layer.v1.tar");
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();
        let report = unpack_verified_layer(&mut Cursor::new(tar_bytes.clone()), &desc, &destination, &LayerLimits::default(), &test_ownership()).unwrap();
        assert_eq!(fs::read(destination.join("app.txt")).unwrap(), b"hello");
        assert_eq!(report.entries, 1);
        let mut wrong = desc.clone();
        wrong.digest = sovereign_runtime_image::Digest::parse(&format!("sha256:{}", "0".repeat(64))).unwrap();
        let second = temp.path().join("second");
        fs::create_dir(&second).unwrap();
        assert!(unpack_verified_layer(&mut Cursor::new(tar_bytes), &wrong, &second, &LayerLimits::default(), &test_ownership()).is_err());
    }

    #[test]
    fn rejects_path_traversal_and_symlink_parent_escape() {
        let mut traversal = make_tar(|builder| {
            let mut h = header(4, 0o644);
            h.as_mut_bytes()[..12].copy_from_slice(b"../../pwn\0\0\0");
            h.set_cksum();
            builder.append(&h, &b"evil"[..]).unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();
        let desc = descriptor(&traversal, "application/vnd.oci.image.layer.v1.tar");
        assert!(unpack_verified_layer(&mut Cursor::new(std::mem::take(&mut traversal)), &desc, &destination, &LayerLimits::default(), &test_ownership()).is_err());

        let tar_bytes = make_tar(|builder| {
            let mut link = header(0, 0o777);
            link.set_entry_type(tar::EntryType::Symlink);
            builder.append_link(&mut link, "pivot", "../../outside").unwrap();
            builder.append_data(&mut header(4, 0o644), "pivot/pwn", &b"evil"[..]).unwrap();
        });
        let second = temp.path().join("second");
        fs::create_dir(&second).unwrap();
        let desc = descriptor(&tar_bytes, "application/vnd.oci.image.layer.v1.tar");
        assert!(unpack_verified_layer(&mut Cursor::new(tar_bytes), &desc, &second, &LayerLimits::default(), &test_ownership()).is_err());
        assert!(!temp.path().join("outside/pwn").exists());
    }

    #[test]
    fn whiteouts_are_recorded_as_metadata_even_when_marker_follows_same_layer_file() {
        let tar_bytes = make_tar(|builder| {
            builder.append_data(&mut header(5, 0o644), "etc/remove", &b"fresh"[..]).unwrap();
            builder.append_data(&mut header(0, 0o000), "etc/.wh.remove", &b""[..]).unwrap();
        });
        let desc = descriptor(&tar_bytes, "application/vnd.oci.image.layer.v1.tar");
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();

        let report = unpack_verified_layer(
            &mut Cursor::new(tar_bytes),
            &desc,
            &destination,
            &LayerLimits::default(),
            &test_ownership(),
        ).unwrap();

        assert_eq!(report.whiteouts, 1);
        assert_eq!(report.whiteout_entries, vec![LayerWhiteout::Remove { path: PathBuf::from("etc/remove") }]);
        // A whiteout removes lower-layer content, never an ordinary entry in its own layer.
        assert_eq!(fs::read(destination.join("etc/remove")).unwrap(), b"fresh");
        assert!(!destination.join("etc/.wh.remove").exists());
    }

    #[test]
    fn opaque_whiteout_is_preserved_as_directory_composition_metadata() {
        let tar_bytes = make_tar(|builder| {
            builder.append_data(&mut header(4, 0o644), "etc/new", &b"new!"[..]).unwrap();
            builder.append_data(&mut header(0, 0o000), "etc/.wh..wh..opq", &b""[..]).unwrap();
        });
        let desc = descriptor(&tar_bytes, "application/vnd.oci.image.layer.v1.tar");
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();

        let report = unpack_verified_layer(
            &mut Cursor::new(tar_bytes),
            &desc,
            &destination,
            &LayerLimits::default(),
            &test_ownership(),
        ).unwrap();

        assert_eq!(report.whiteouts, 1);
        assert_eq!(report.whiteout_entries, vec![LayerWhiteout::Opaque { path: PathBuf::from("etc") }]);
        assert_eq!(fs::read(destination.join("etc/new")).unwrap(), b"new!");
        assert!(!destination.join("etc/.wh..wh..opq").exists());
    }

    #[test]
    fn expansion_limit_stops_compression_bombs() {
        let raw = make_tar(|builder| {
            builder.append_data(&mut header(4096, 0o644), "large", &vec![b'x'; 4096][..]).unwrap();
        });
        let desc = descriptor(&raw, "application/vnd.oci.image.layer.v1.tar");
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();
        let mut limits = LayerLimits::default();
        limits.max_expanded_bytes = 512;
        limits.max_single_file_bytes = 512;
        assert!(matches!(unpack_verified_layer(&mut Cursor::new(raw), &desc, &destination, &limits, &test_ownership()), Err(LayerError::Archive(_)) | Err(LayerError::ResourceLimit(_))));
    }

    #[test]
    fn supports_gzip_layers() {
        let raw = make_tar(|builder| {
            builder.append_data(&mut header(2, 0o644), "ok", &b"ok"[..]).unwrap();
        });
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        use std::io::Write;
        encoder.write_all(&raw).unwrap();
        let compressed = encoder.finish().unwrap();
        let desc = descriptor(&compressed, "application/vnd.oci.image.layer.v1.tar+gzip");
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("layer");
        fs::create_dir(&destination).unwrap();
        unpack_verified_layer(&mut Cursor::new(compressed), &desc, &destination, &LayerLimits::default(), &test_ownership()).unwrap();
        assert_eq!(fs::read(destination.join("ok")).unwrap(), b"ok");
    }
}
