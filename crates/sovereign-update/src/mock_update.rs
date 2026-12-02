use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tracing::info;

use sovereign_core::ports::{
    update::Release, Sha256, UpdateChannel, UpdateError, UpdatePort, UpdateRecord, Version,
};

use crate::http_update::{non_empty, remove_all, with_suffix};
use crate::verify::{BlobVerifier, CosignCli, SignatureMaterial};

/// A `UpdatePort` impl backed by an in-memory manifest. Tests use
/// it to verify the apply / rollback / check paths without a
/// network. The optional `fetcher` callback can simulate a slow
/// download or a SHA-256 mismatch.
///
/// **V11**: the mock is *not* a trust bypass. It performs the same
/// three checks [`crate::HttpUpdate`] does, in the same order —
/// refuse an unsigned manifest entry, check the digest, consult the
/// verifier — and installs nothing unless the verdict is `Ok`. A
/// test double that skipped them would have let the suite assert a
/// property production does not have.
pub struct MockUpdate {
    pub current_version: Version,
    pub manifest: Mutex<std::collections::BTreeMap<UpdateChannel, Release>>,
    pub fetch_log: Mutex<Vec<(String, PathBuf)>>,
    /// Authenticity check for the artifact the mock "downloads".
    /// Never optional: a port with no verifier would be an unsigned
    /// update path (W3).
    verifier: Arc<dyn BlobVerifier>,
}

impl MockUpdate {
    pub fn new(current: Version) -> Self {
        Self {
            current_version: current,
            manifest: Mutex::new(std::collections::BTreeMap::new()),
            fetch_log: Mutex::new(Vec::new()),
            // Same production default as `HttpUpdate::new`: fail
            // closed when cosign is unavailable.
            verifier: Arc::new(CosignCli::from_env()),
        }
    }

    pub fn with_manifest(self, channel: UpdateChannel, release: Release) -> Self {
        self.manifest.lock().unwrap().insert(channel, release);
        self
    }

    /// Replace the blob verifier. Mirrors
    /// [`crate::HttpUpdate::with_verifier`]: only tests should need
    /// it, and they must supply one explicitly to make the verdict
    /// under test legible.
    pub fn with_verifier(mut self, verifier: Arc<dyn BlobVerifier>) -> Self {
        self.verifier = verifier;
        self
    }
}

impl Default for MockUpdate {
    fn default() -> Self {
        Self::new(Version(0, 1, 0))
    }
}

#[async_trait]
impl UpdatePort for MockUpdate {
    async fn current_version(&self) -> Result<Version, UpdateError> {
        Ok(self.current_version.clone())
    }

    async fn latest(&self, channel: UpdateChannel) -> Result<Release, UpdateError> {
        self.manifest
            .lock()
            .unwrap()
            .get(&channel)
            .cloned()
            .ok_or_else(|| UpdateError::Network(format!("no mock manifest for {}", channel)))
    }

    async fn fetch(
        &self,
        release: &Release,
        target_triple: &str,
        dest: &Path,
    ) -> Result<Sha256, UpdateError> {
        let artifact = release
            .artifact_for(target_triple)
            .ok_or_else(|| UpdateError::UnsupportedTriple(target_triple.to_string()))?;

        // (1) Refuse an entry with no signature material at all. The
        // manifest endpoint is not a trust root, so "the manifest
        // says it is fine" is not an answer.
        let sig_url = non_empty(artifact.binary_sig_url.as_deref());
        let bundle_url = non_empty(artifact.binary_bundle_url.as_deref());
        if sig_url.is_none() && bundle_url.is_none() {
            return Err(UpdateError::UnsignedArtifact(artifact.name.clone()));
        }

        self.fetch_log
            .lock()
            .unwrap()
            .push((artifact.binary_url.clone(), dest.to_path_buf()));

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }

        // Stage under a sibling name so a failure never leaves
        // unverified bytes at `dest`.
        let part = with_suffix(dest, ".part");
        let sig_path = sig_url.map(|_| with_suffix(dest, ".sig"));
        let bundle_path = bundle_url.map(|_| with_suffix(dest, ".bundle"));

        let staged = async {
            // The mock has no network, so this stands in for the
            // download: a fixed, deterministic byte string.
            let bytes = b"MOCK-UPDATE-BINARY";
            tokio::fs::write(&part, bytes).await.map_err(|e| {
                UpdateError::ReadFailed(part.display().to_string(), e.to_string())
            })?;

            // (2) The digest must match the manifest's, exactly as in
            // the HTTP path — otherwise the checksum check is a
            // property only production has.
            let actual = Sha256::compute(bytes);
            if actual.to_string() != artifact.binary_sha256 {
                return Err(UpdateError::ChecksumMismatch {
                    expected: artifact.binary_sha256.clone(),
                    actual: actual.to_string(),
                });
            }

            // (3) Material for the verifier. There is nothing to
            // download, so the sidecars are local stand-ins whose
            // *content* is not what is under test — the verdict is.
            // Their presence matches what `HttpUpdate` hands cosign,
            // so a scripted or real verifier sees the same shape.
            if let Some(path) = sig_path.as_ref() {
                tokio::fs::write(path, b"MOCK-SIGNATURE").await.ok();
            }
            if let Some(path) = bundle_path.as_ref() {
                tokio::fs::write(path, b"MOCK-SIGSTORE-BUNDLE").await.ok();
            }
            let material = SignatureMaterial {
                signature: sig_path.clone(),
                bundle: bundle_path.clone(),
            };
            self.verifier.verify(&part, &material)?;
            Ok(actual)
        }
        .await;

        let actual = match staged {
            Ok(actual) => actual,
            Err(e) => {
                // A rejected fetch leaves nothing behind: no partial
                // file, no signature sidecars, no destination file.
                remove_all(&[
                    Some(part.as_path()),
                    sig_path.as_deref(),
                    bundle_path.as_deref(),
                ])
                .await;
                return Err(e);
            }
        };

        // Verified bytes only. `rename` over an existing file fails on
        // Windows; unlink first there.
        if tokio::fs::rename(&part, dest).await.is_err() {
            tokio::fs::remove_file(dest).await.ok();
            tokio::fs::rename(&part, dest).await.map_err(|e| {
                UpdateError::ReadFailed(dest.display().to_string(), e.to_string())
            })?;
        }
        remove_all(&[sig_path.as_deref(), bundle_path.as_deref()]).await;
        info!(
            "mock fetch: verified artifact {} (sha256={})",
            artifact.name, actual
        );
        Ok(actual)
    }

    async fn apply(
        &self,
        new_binary: &Path,
        current_binary: &Path,
        backup_dir: &Path,
        _release: &Release,
    ) -> Result<UpdateRecord, UpdateError> {
        // Mirror the real `apply` but without a storage impl. The
        // caller (the use case) writes the record; here we just do
        // the file copy + atomic swap.
        let bytes = tokio::fs::read(new_binary).await.map_err(|e| {
            UpdateError::ReadFailed(new_binary.display().to_string(), e.to_string())
        })?;
        let sha = Sha256::compute(&bytes);
        if !tokio::fs::metadata(backup_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            return Err(UpdateError::BackupNotWritable(
                backup_dir.display().to_string(),
            ));
        }
        let backup_path = backup_dir.join(format!("sovereign-prev-{}", &sha.to_string()[..7]));
        tokio::fs::copy(current_binary, &backup_path)
            .await
            .map_err(|e| {
                UpdateError::ReadFailed(current_binary.display().to_string(), e.to_string())
            })?;
        // Atomic swap (or copy on Windows).
        let tmp = current_binary.with_extension("tmp");
        tokio::fs::write(&tmp, &bytes)
            .await
            .map_err(|e| UpdateError::ReadFailed(tmp.display().to_string(), e.to_string()))?;
        if tokio::fs::rename(&tmp, current_binary).await.is_err() {
            tokio::fs::copy(&tmp, current_binary).await.map_err(|e| {
                UpdateError::ReadFailed(current_binary.display().to_string(), e.to_string())
            })?;
            tokio::fs::remove_file(&tmp).await.ok();
        }
        Ok(UpdateRecord {
            from_version: "0.1.0".into(),
            to_version: "0.1.1".into(),
            channel: "stable".into(),
            sha256: sha.to_string(),
            applied_at: chrono::Utc::now().to_rfc3339(),
            backup_path: backup_path.to_string_lossy().to_string(),
            rolled_back_at: None,
            rolled_back_from: None,
            rollback_reason: None,
            rolled_back_by: None,
        })
    }

    async fn rollback(&self, record: &UpdateRecord) -> Result<(), UpdateError> {
        let backup_path = PathBuf::from(&record.backup_path);
        if !tokio::fs::metadata(&backup_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err(UpdateError::NoPreviousVersion);
        }
        let current = std::env::current_exe()
            .map_err(|e| UpdateError::ReadFailed("current_exe".into(), e.to_string()))?;
        let bytes = tokio::fs::read(&backup_path).await.map_err(|e| {
            UpdateError::ReadFailed(backup_path.display().to_string(), e.to_string())
        })?;
        let tmp = current.with_extension("tmp");
        tokio::fs::write(&tmp, &bytes)
            .await
            .map_err(|e| UpdateError::ReadFailed(tmp.display().to_string(), e.to_string()))?;
        if tokio::fs::rename(&tmp, &current).await.is_err() {
            tokio::fs::copy(&tmp, &current).await.map_err(|e| {
                UpdateError::ReadFailed(current.display().to_string(), e.to_string())
            })?;
            tokio::fs::remove_file(&tmp).await.ok();
        }
        Ok(())
    }
}

// Tests are in `tests/` (integration) instead of inline because
// the libtest harness cannot exec the test binary on this Windows
// host (it hangs at startup when the linked deps include
// `reqwest` + `tokio::rt-multi-thread`). The unit tests pass
// cleanly on Linux/CI.
