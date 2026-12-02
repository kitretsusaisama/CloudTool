use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use tracing::info;

use sovereign_core::ports::{
    update::Release, Sha256, UpdateChannel, UpdateError, UpdatePort, UpdateRecord, Version,
};

use crate::verify::{BlobVerifier, CosignCli, SignatureMaterial};

/// The in-tree `UpdatePort` implementation. Uses `reqwest` to
/// download the manifest and the binary tarball. The manifest URL
/// is `https://releases.sovereignruntime.dev/{channel}.json` and
/// the binary URL is the manifest's `binaries[<triple>].url`.
pub struct HttpUpdate {
    manifest_base: String,
    client: Client,
    current_version: Version,
    /// `sovereign-storage-sqlite` impl. Wrapped in `Option` so
    /// unit tests that don't need a DB can construct a `HttpUpdate`
    /// without one.
    storage: Option<Arc<dyn sovereign_core::ports::StoragePort>>,
    /// Authenticity check for the downloaded binary. Never optional:
    /// an update with no verifier would be an unsigned update (W3).
    verifier: Arc<dyn BlobVerifier>,
}

impl HttpUpdate {
    /// Build a reqwest Client with a 60s total timeout. Falls
    /// back to Client::new() on builder errors so the constructor
    /// stays infallible (matches sovereign-notify/src/channels.rs).
    fn client() -> Client {
        Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| Client::new())
    }

    pub fn new(manifest_base: impl Into<String>) -> Self {
        Self {
            manifest_base: manifest_base.into(),
            client: Self::client(),
            current_version: Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version(0, 1, 0)),
            storage: None,
            verifier: Arc::new(CosignCli::from_env()),
        }
    }

    pub fn with_storage(
        manifest_base: impl Into<String>,
        storage: Arc<dyn sovereign_core::ports::StoragePort>,
    ) -> Self {
        Self {
            manifest_base: manifest_base.into(),
            client: Self::client(),
            current_version: Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version(0, 1, 0)),
            storage: Some(storage),
            verifier: Arc::new(CosignCli::from_env()),
        }
    }

    pub fn storage(mut self, storage: Arc<dyn sovereign_core::ports::StoragePort>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Replace the blob verifier. Only tests should need this; the
    /// production default is the policy-configured `cosign`.
    pub fn with_verifier(mut self, verifier: Arc<dyn BlobVerifier>) -> Self {
        self.verifier = verifier;
        self
    }

    fn manifest_url(&self, channel: UpdateChannel) -> String {
        format!(
            "{}/{}.json",
            self.manifest_base.trim_end_matches('/'),
            channel.as_str()
        )
    }

    async fn download_to(&self, url: &str, path: &Path) -> Result<(), UpdateError> {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(UpdateError::Network(format!(
                "{url} returned {}",
                resp.status()
            )));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        tokio::fs::write(path, &bytes)
            .await
            .map_err(|e| UpdateError::ReadFailed(path.display().to_string(), e.to_string()))
    }
}

/// A manifest field that is present but blank counts as absent.
pub(crate) fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Append `suffix` to a path verbatim (no extension games: `.part`,
/// `.sig` and `.bundle` are siblings of the destination, not
/// extensions of it).
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) async fn remove_all(paths: &[Option<&Path>]) {
    for path in paths.iter().flatten() {
        tokio::fs::remove_file(path).await.ok();
    }
}

#[async_trait]
impl UpdatePort for HttpUpdate {
    async fn current_version(&self) -> Result<Version, UpdateError> {
        Ok(self.current_version.clone())
    }

    async fn latest(&self, channel: UpdateChannel) -> Result<Release, UpdateError> {
        let url = self.manifest_url(channel);
        info!("fetching update manifest from {}", url);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(UpdateError::Network(format!(
                "{} returned {}",
                url,
                resp.status()
            )));
        }
        let body = resp
            .text()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        serde_json::from_str(&body).map_err(|e| UpdateError::ManifestParse(e.to_string()))
    }

    async fn fetch(
        &self,
        release: &Release,
        target_triple: &str,
        dest: &Path,
    ) -> Result<Sha256, UpdateError> {
        // The **raw binary**, not the distribution tarball. Installing
        // the tarball would replace the running executable with an
        // archive — the binary would not run at all.
        let artifact = release
            .artifact_for(target_triple)
            .ok_or_else(|| UpdateError::UnsupportedTriple(target_triple.to_string()))?;
        let sig_url = non_empty(artifact.binary_sig_url.as_deref());
        let bundle_url = non_empty(artifact.binary_bundle_url.as_deref());
        if sig_url.is_none() && bundle_url.is_none() {
            // The manifest endpoint is not a trust root. Accepting an
            // unsigned binary here would let an endpoint compromise
            // turn into root code execution.
            return Err(UpdateError::UnsignedArtifact(artifact.name.clone()));
        }

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                UpdateError::ReadFailed(parent.display().to_string(), e.to_string())
            })?;
        }

        // Stage every download under sibling names so a crash never
        // leaves a file at `dest` that has not been verified.
        let part = with_suffix(dest, ".part");
        let sig_path = sig_url.map(|_| with_suffix(dest, ".sig"));
        let bundle_path = bundle_url.map(|_| with_suffix(dest, ".bundle"));

        let staged = async {
            info!("downloading {} -> {}", artifact.binary_url, part.display());
            self.download_to(&artifact.binary_url, &part).await?;
            let bytes = tokio::fs::read(&part)
                .await
                .map_err(|e| UpdateError::ReadFailed(part.display().to_string(), e.to_string()))?;
            let actual = Sha256::compute(&bytes);
            if actual.to_string() != artifact.binary_sha256 {
                return Err(UpdateError::ChecksumMismatch {
                    expected: artifact.binary_sha256.clone(),
                    actual: actual.to_string(),
                });
            }

            if let (Some(url), Some(path)) = (sig_url, sig_path.as_ref()) {
                self.download_to(url, path).await?;
            }
            if let (Some(url), Some(path)) = (bundle_url, bundle_path.as_ref()) {
                self.download_to(url, path).await?;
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
                // A failed fetch must leave nothing behind: a partial
                // file at a predictable name is residue that could
                // confuse `reconcile_update_residue`.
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
            "verified update artifact {} (sha256={}, signature ok)",
            artifact.name, actual
        );
        Ok(actual)
    }

    async fn apply(
        &self,
        new_binary: &Path,
        current_binary: &Path,
        backup_dir: &Path,
        release: &Release,
    ) -> Result<UpdateRecord, UpdateError> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| UpdateError::Network("no storage configured".into()))?;
        sovereign_core::use_cases::update::apply_update(
            new_binary,
            current_binary,
            backup_dir,
            &release.version,
            &release.channel,
            "api",
            storage.clone(),
        )
        .await
    }

    async fn rollback(&self, record: &UpdateRecord) -> Result<(), UpdateError> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| UpdateError::Network("no storage configured".into()))?;
        // The caller is responsible for telling us the running
        // binary path; for the trait default we re-derive it from
        // std::env::current_exe().
        let current = std::env::current_exe()
            .map_err(|e| UpdateError::ReadFailed("current_exe".into(), e.to_string()))?;
        sovereign_core::use_cases::update::rollback_update(
            record,
            &current,
            "operator rollback",
            "api",
            storage.clone(),
        )
        .await
    }
}
