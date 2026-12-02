// Archive create/extract for .sov format (tar.zst).
//
// The archive is a zstd-compressed tar stream. Files are written in
// a deterministic order: manifest.json first, checksums.sha256 last.

use crate::error::PackError;
use crate::manifest::SovManifest;
use crate::PackFile;

use sha2::{Digest, Sha256};

/// Create a .sov archive from a manifest and files.
pub fn create_archive(
    manifest: &SovManifest,
    files: &[PackFile],
    output: &std::path::Path,
) -> Result<(), PackError> {
    let manifest_json = serde_json::to_string_pretty(manifest).map_err(PackError::JsonParse)?;

    let mut checksums = std::collections::BTreeMap::new();

    let out_file = std::fs::File::create(output).map_err(PackError::Io)?;
    let encoder = zstd::Encoder::new(out_file, 3).map_err(PackError::ZstdEncode)?;
    let mut archive = tar::Builder::new(encoder);

    // 1. Write manifest.json first
    {
        let manifest_bytes = manifest_json.as_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();

        archive
            .append_data(&mut header, "manifest.json", manifest_bytes)
            .map_err(PackError::TarEntry)?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut &manifest_bytes[..], &mut hasher).map_err(PackError::Io)?;
        let hash = format!("{:x}", hasher.finalize());
        checksums.insert("manifest.json".to_string(), hash);
    }

    // 2. Write each user file
    for file in files {
        let source = std::fs::File::open(&file.path).map_err(PackError::Io)?;
        let metadata = source.metadata().map_err(PackError::Io)?;

        let mut header = tar::Header::new_gnu();
        header.set_size(metadata.len());
        header.set_mode(0o644);
        header.set_cksum();

        archive
            .append_data(&mut header, &file.name, source)
            .map_err(PackError::TarEntry)?;

        // Compute checksum
        let mut hasher = Sha256::new();
        let mut f = std::fs::File::open(&file.path).map_err(PackError::Io)?;
        std::io::copy(&mut f, &mut hasher).map_err(PackError::Io)?;
        let hash = format!("{:x}", hasher.finalize());
        checksums.insert(file.name.clone(), hash);
    }

    // 3. Write checksums.sha256 last
    {
        let checksum_content: String = checksums
            .iter()
            .map(|(name, hash)| format!("{hash}  {name}\n"))
            .collect();

        let checksum_bytes = checksum_content.as_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(checksum_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();

        archive
            .append_data(&mut header, "checksums.sha256", checksum_bytes)
            .map_err(PackError::TarEntry)?;
    }

    // Finish the archive
    archive
        .into_inner()
        .map_err(PackError::ZstdEncode)?
        .finish()
        .map_err(PackError::ZstdEncode)?;

    Ok(())
}

/// Extract a .sov archive to a directory. Returns the parsed manifest.
pub fn extract_archive(data: &[u8], dest: &std::path::Path) -> Result<SovManifest, PackError> {
    // First pass: extract all files and compute checksums
    let cursor = std::io::Cursor::new(data);
    let decoder = zstd::Decoder::new(cursor).map_err(PackError::ZstdDecode)?;
    let mut archive = tar::Archive::new(decoder);

    let mut manifest_data = None;
    let mut checksum_data = None;
    let mut extracted_files = Vec::new();

    for entry in archive.entries().map_err(PackError::TarRead)? {
        let mut entry = entry.map_err(PackError::TarEntry)?;
        let path = entry
            .path()
            .map_err(PackError::TarEntry)?
            .to_string_lossy()
            .to_string();

        // Reject path traversal
        if path.contains("..") || path.starts_with('/') {
            return Err(PackError::PathTraversal(path));
        }

        // Reject symlinks
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() {
            return Err(PackError::SymlinkDetected(path));
        }

        if path == "manifest.json" {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut buf).map_err(PackError::Io)?;
            manifest_data = Some(buf);
        } else if path == "checksums.sha256" {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut buf).map_err(PackError::Io)?;
            checksum_data = Some(buf);
        } else {
            // Extract to dest
            let out_path = dest.join(&path);
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(PackError::Io)?;
            }
            let mut out_file = std::fs::File::create(&out_path).map_err(PackError::Io)?;
            std::io::copy(&mut entry, &mut out_file).map_err(PackError::Io)?;

            // Compute checksum
            let mut hasher = Sha256::new();
            let mut f = std::fs::File::open(&out_path).map_err(PackError::Io)?;
            std::io::copy(&mut f, &mut hasher).map_err(PackError::Io)?;
            let hash = format!("{:x}", hasher.finalize());
            extracted_files.push((path, hash));
        }
    }

    // Parse manifest
    let manifest_bytes = manifest_data.ok_or(PackError::MissingManifest)?;
    let manifest: SovManifest =
        serde_json::from_slice(&manifest_bytes).map_err(PackError::JsonParse)?;

    // `checksums.sha256` is part of the format, not an optional extra: the
    // format spec at the top of lib.rs lists it as "required, last file",
    // and `validate_archive` already refuses an archive that lacks one.
    // Treating it as optional here meant an archive stripped of its
    // checksums — or never issued with any — would extract cleanly, and the
    // deploy path reaches `extract` without ever calling `validate` first.
    let checksum_bytes = checksum_data.ok_or(PackError::MissingChecksumFile)?;
    let expected = parse_checksums(&checksum_bytes)?;
    for (name, actual_hash) in &extracted_files {
        if let Some(expected_hash) = expected.get(name) {
            if expected_hash != actual_hash {
                return Err(PackError::ChecksumMismatch {
                    file: name.clone(),
                    expected: expected_hash.clone(),
                    actual: actual_hash.clone(),
                });
            }
        }
    }

    // The loop above can only visit entries that survived into the archive,
    // so it cannot notice one that was *deleted* from it. Everything listed
    // has to be present, or a truncated archive extracts as if it were
    // complete.
    let present: std::collections::HashSet<&str> = extracted_files
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    for name in expected.keys() {
        // manifest.json is required above and hashed below, so it is the
        // one listed entry deliberately absent from `extracted_files`.
        if name == "manifest.json" {
            continue;
        }
        if !present.contains(name.as_str()) {
            return Err(PackError::MissingArchiveFile { file: name.clone() });
        }
    }

    // Verify manifest checksum too
    let mut hasher = Sha256::new();
    hasher.update(&manifest_bytes);
    let manifest_hash = format!("{:x}", hasher.finalize());
    if let Some(expected_hash) = expected.get("manifest.json") {
        if expected_hash != &manifest_hash {
            return Err(PackError::ChecksumMismatch {
                file: "manifest.json".into(),
                expected: expected_hash.clone(),
                actual: manifest_hash,
            });
        }
    }

    Ok(manifest)
}

/// Parse a checksums.sha256 file. Format: "<hex>  <filename>\n"
fn parse_checksums(data: &[u8]) -> Result<std::collections::HashMap<String, String>, PackError> {
    let content = std::str::from_utf8(data).map_err(|e| PackError::ChecksumParse(e.to_string()))?;
    let mut result = std::collections::HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.splitn(2, "  ").collect();
        if parts.len() != 2 {
            return Err(PackError::ChecksumParse(format!("invalid line: `{line}`")));
        }
        result.insert(parts[1].to_string(), parts[0].to_string());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::RuntimeKind;
    use std::io::Write;

    fn test_manifest() -> SovManifest {
        SovManifest {
            app: "test-app".into(),
            version: "0.1.0".into(),
            runtime: RuntimeKind::Container,
            image_ref: Some("alpine:3.20".into()),
            binary_path: None,
            systemd_exec: None,
            health_path: Some("/health".into()),
            port: 8080,
            env: std::collections::HashMap::new(),
            created_at: 1717785600,
            built_by: "test".into(),
        }
    }

    #[test]
    fn create_and_extract_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = test_manifest();

        let dummy_path = dir.path().join("dummy.txt");
        let mut f = std::fs::File::create(&dummy_path).unwrap();
        f.write_all(b"hello world").unwrap();
        drop(f);

        let files = vec![PackFile {
            path: dummy_path,
            name: "dummy.txt".into(),
        }];

        let output = dir.path().join("test.sov");
        create_archive(&manifest, &files, &output).unwrap();

        let data = std::fs::read(&output).unwrap();
        let extract_dir = dir.path().join("extracted");
        std::fs::create_dir(&extract_dir).unwrap();

        let restored = extract_archive(&data, &extract_dir).unwrap();
        assert_eq!(restored.app, "test-app");

        let extracted_file = extract_dir.join("dummy.txt");
        let content = std::fs::read_to_string(extracted_file).unwrap();
        assert_eq!(content, "hello world");
    }

    #[test]
    fn rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = test_manifest();

        let dummy_path = dir.path().join("dummy.txt");
        std::fs::write(&dummy_path, b"evil").unwrap();

        let files = vec![PackFile {
            path: dummy_path,
            name: "../../etc/passwd".into(),
        }];

        let output = dir.path().join("evil.sov");
        let result = create_archive(&manifest, &files, &output);
        assert!(
            result.is_err(),
            "archive creation should reject traversal paths"
        );
    }

    /// Build an archive whose entry names are ones no legitimate creator
    /// emits.
    ///
    /// The test above is weaker than it looks: `create_archive` hands the
    /// name to `tar::Builder::append_data`, and `Header::set_path` already
    /// refuses `..` and absolute paths on its own. So that test passes on
    /// the strength of the tar crate, not of our code.
    ///
    /// The extract-side check is ours, and it is the one that matters —
    /// `extract_archive` reads untrusted bytes. Reaching it requires
    /// writing the name straight into the header, which is exactly how a
    /// hostile archive is built.
    fn archive_with_raw_paths(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = zstd::Encoder::new(std::io::Cursor::new(Vec::new()), 3).unwrap();
        let mut builder = tar::Builder::new(encoder);
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            {
                let gnu = header.as_gnu_mut().expect("new_gnu() makes a GNU header");
                let bytes = path.as_bytes();
                gnu.name[..bytes.len()].copy_from_slice(bytes);
            }
            // Checksum last: it covers the name field we just wrote.
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap().into_inner()
    }

    /// A `..` path with no leading slash. Only the left half of
    /// `path.contains("..") || path.starts_with('/')` fires for this
    /// input, so this is the case that pins the two halves together.
    #[test]
    fn extract_rejects_relative_traversal() {
        let data = archive_with_raw_paths(&[("../evil.txt", b"evil")]);
        let dir = tempfile::tempdir().unwrap();
        let err = extract_archive(&data, dir.path()).unwrap_err();
        assert!(
            matches!(err, PackError::PathTraversal(_)),
            "expected PathTraversal, got {err:?}"
        );
    }

    /// The mirror case: an absolute path contains no `..`, so only the
    /// right half of the same condition fires.
    #[test]
    fn extract_rejects_absolute_path() {
        let data = archive_with_raw_paths(&[("/etc/passwd", b"evil")]);
        let dir = tempfile::tempdir().unwrap();
        let err = extract_archive(&data, dir.path()).unwrap_err();
        assert!(
            matches!(err, PackError::PathTraversal(_)),
            "expected PathTraversal, got {err:?}"
        );
    }

    /// A traversal entry must be rejected *before* anything is written to
    /// disk, not merely reported after the fact. Assert the destination
    /// directory is still empty.
    #[test]
    fn extract_does_not_write_files_from_a_rejected_archive() {
        let data = archive_with_raw_paths(&[("../escape.txt", b"evil")]);
        let dir = tempfile::tempdir().unwrap();
        assert!(extract_archive(&data, dir.path()).is_err());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(
            leftovers.is_empty(),
            "rejected archive wrote {} entries",
            leftovers.len()
        );
    }

    /// Build an archive whose `checksums.sha256` names a file the archive
    /// does not contain — the shape a truncated or hand-stripped archive
    /// has.
    fn archive_with_dangling_checksum() -> Vec<u8> {
        let manifest_json = serde_json::to_string_pretty(&test_manifest()).unwrap();
        // Claims `payload.bin`, which is deliberately never written below.
        let checksums = format!("{}  payload.bin\n", "0".repeat(64));

        let encoder = zstd::Encoder::new(std::io::Cursor::new(Vec::new()), 3).unwrap();
        let mut builder = tar::Builder::new(encoder);
        for (path, data) in [
            ("manifest.json", manifest_json.as_bytes()),
            ("checksums.sha256", checksums.as_bytes()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap().into_inner()
    }

    /// The format spec marks `checksums.sha256` as required, and this is
    /// where that has to hold: the deploy path reaches `extract` without
    /// calling `validate()` first, so an archive stripped of its checksums
    /// would otherwise extract with no integrity check at all.
    #[test]
    fn extract_requires_checksums() {
        let manifest_json = serde_json::to_string_pretty(&test_manifest()).unwrap();

        let encoder = zstd::Encoder::new(std::io::Cursor::new(Vec::new()), 3).unwrap();
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest_json.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "manifest.json", manifest_json.as_bytes())
            .unwrap();

        let data = builder.into_inner().unwrap().finish().unwrap().into_inner();
        let dir = tempfile::tempdir().unwrap();
        let err = extract_archive(&data, dir.path()).unwrap_err();
        assert!(
            matches!(err, PackError::MissingChecksumFile),
            "expected MissingChecksumFile, got {err:?}"
        );
    }

    /// A truncated archive: `checksums.sha256` still lists `payload.bin`,
    /// but the entry itself is gone. Both verification loops walk the
    /// archive's own entries, so without the reverse check this extracts
    /// as if it were complete.
    #[test]
    fn extract_rejects_archive_missing_a_listed_file() {
        let data = archive_with_dangling_checksum();
        let dir = tempfile::tempdir().unwrap();
        let err = extract_archive(&data, dir.path()).unwrap_err();
        assert!(
            matches!(&err, PackError::MissingArchiveFile { file } if file == "payload.bin"),
            "expected MissingArchiveFile(\"payload.bin\"), got {err:?}"
        );
    }
}
