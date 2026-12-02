use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::domain::AppId;
use crate::error::AppError;

/// Secret reference passed into build args, resolved just-in-time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRef {
    pub key: String,
}

/// Network sandbox profile for on-host image build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BuildNetwork {
    /// `--network=none` — hermetic builds with vendored dependencies.
    None,
    /// Build runs on a dedicated network whose only egress is an allowlisted proxy.
    #[default]
    Registry,
    /// Full egress — explicitly opted in per app and recorded in build row.
    Open,
}

impl BuildNetwork {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Registry => "registry",
            Self::Open => "open",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "registry" => Some(Self::Registry),
            "open" => Some(Self::Open),
            _ => None,
        }
    }
}

/// Resource caps enforced for build process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildResources {
    pub memory_bytes: Option<i64>,
    pub cpus: Option<f32>,
    pub pids_limit: Option<i64>,
    pub disk_quota_bytes: Option<i64>,
}

impl Default for BuildResources {
    fn default() -> Self {
        Self {
            memory_bytes: Some(2 * 1024 * 1024 * 1024), // 2 GiB
            cpus: Some(2.0),
            pids_limit: Some(1024),
            disk_quota_bytes: Some(10 * 1024 * 1024 * 1024), // 10 GiB
        }
    }
}

/// OCI Image digest (e.g. `sha256:4f5a...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageDigest(pub String);

impl ImageDigest {
    /// Construct a digest from trusted, already-validated storage.
    ///
    /// New untrusted values should use [`ImageDigest::parse`]. This
    /// constructor remains for source compatibility with persisted records;
    /// callers crossing an external boundary must validate before use.
    pub fn new(digest: impl Into<String>) -> Self {
        Self(digest.into())
    }

    /// Parse a SHA-256 OCI digest, or a repository-qualified digest such as
    /// `ghcr.io/acme/service@sha256:<64 lowercase hex chars>`.
    ///
    /// The returned value is always the canonical digest-only form
    /// `sha256:<hex>`. Tags, image IDs without a digest algorithm, malformed
    /// encodings and truncated digests are rejected.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, String> {
        let raw = value.as_ref();
        if raw.is_empty() || raw == "<none>" || raw == "<no value>" {
            return Err("image digest is empty".to_string());
        }
        if raw.chars().any(char::is_whitespace) || raw.chars().any(char::is_control) {
            return Err("image digest contains whitespace or control characters".to_string());
        }

        let digest = if let Some((repository, digest)) = raw.rsplit_once('@') {
            if repository.is_empty() || repository.contains('@') {
                return Err("repository-qualified image digest has an invalid repository".to_string());
            }
            digest
        } else {
            raw
        };

        let (algorithm, encoded) = digest
            .split_once(':')
            .ok_or_else(|| "image digest must contain an algorithm separator".to_string())?;
        if algorithm != "sha256" {
            return Err(format!("unsupported image digest algorithm: {algorithm}"));
        }
        if encoded.len() != 64 || !encoded.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err("sha256 image digest must contain exactly 64 lowercase hexadecimal characters".to_string());
        }

        Ok(Self(format!("sha256:{encoded}")))
    }

    /// Validate a value that may have come from an older serialized record.
    pub fn validate(&self) -> Result<(), String> {
        Self::parse(&self.0).map(|_| ())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ImageDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Supported OCI builder engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildEngineKind {
    Docker,
    Podman,
    Nerdctl,
    Buildah,
}

impl BuildEngineKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
            Self::Nerdctl => "nerdctl",
            Self::Buildah => "buildah",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "docker" => Some(Self::Docker),
            "podman" => Some(Self::Podman),
            "nerdctl" => Some(Self::Nerdctl),
            "buildah" => Some(Self::Buildah),
            _ => None,
        }
    }
}

/// Information gathered from probing the detected on-host build engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildEngineInfo {
    pub kind: BuildEngineKind,
    pub version: String,
    pub rootless: bool,
    pub supports_buildkit: bool,
}

/// Inbound build request handed to `BuildPort`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRequest {
    pub app_id: AppId,
    pub context_dir: PathBuf,
    pub dockerfile: String,
    pub build_args: BTreeMap<String, SecretRef>,
    pub target: Option<String>,
    pub network: BuildNetwork,
    pub resources: BuildResources,
    pub labels: BTreeMap<String, String>,
    pub image_tag: String,
}

/// Successful outcome of an on-host build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildOutcome {
    pub digest: ImageDigest,
    pub image_ref: String,
    pub log_excerpt: String,
    pub duration: Duration,
    pub cached_layers: u32,
}

/// Port for on-host sandboxed OCI builds.
#[async_trait]
pub trait BuildPort: Send + Sync {
    /// Probe builder availability, kind, version and capabilities.
    async fn probe(&self) -> Result<BuildEngineInfo, AppError>;

    /// Execute a sandboxed build and return the built image digest.
    async fn build(&self, req: &BuildRequest) -> Result<BuildOutcome, AppError>;

    /// Check if an image digest exists locally in the builder storage.
    async fn image_digest(&self, image_ref: &str) -> Result<Option<ImageDigest>, AppError>;
}


#[cfg(test)]
mod tests {
    use super::ImageDigest;

    #[test]
    fn image_digest_rejects_surrounding_whitespace() {
        let digest = format!("sha256:{}", "a".repeat(64));
        assert!(ImageDigest::parse(format!(" {digest}")).is_err());
        assert!(ImageDigest::parse(format!("{digest}\n")).is_err());
    }
}
