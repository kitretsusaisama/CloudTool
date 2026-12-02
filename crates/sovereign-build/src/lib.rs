pub mod cli;
pub mod detect;
pub mod logs;
pub mod sandbox;

use std::sync::Arc;
use std::time::{Duration, Instant};
use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, BufReader};

use sovereign_core::error::AppError;
use sovereign_core::ports::build::{
    BuildEngineInfo, BuildOutcome, BuildPort, BuildRequest, ImageDigest,
};

pub use detect::detect_build_engine;
pub use logs::RedactedLogRing;
pub use sandbox::EphemeralWorkspace;

/// Maximum duration allowed for a single build step before timeout kill.
pub const DEFAULT_BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Maximum ring buffer for captured and redacted build logs (8 MiB).
pub const DEFAULT_MAX_LOG_BYTES: usize = 8 * 1024 * 1024;

/// Concrete on-host builder implementing `BuildPort`.
pub struct OciBuildEngine {
    info: BuildEngineInfo,
    timeout: Duration,
    max_log_bytes: usize,
}

impl OciBuildEngine {
    pub fn new(info: BuildEngineInfo) -> Self {
        Self {
            info,
            timeout: DEFAULT_BUILD_TIMEOUT,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait]
impl BuildPort for OciBuildEngine {
    async fn probe(&self) -> Result<BuildEngineInfo, AppError> {
        Ok(self.info.clone())
    }

    async fn build(&self, req: &BuildRequest) -> Result<BuildOutcome, AppError> {
        // Reject policies the current CLI adapter cannot enforce before any
        // workspace copy, process spawn or other build-side effect.
        cli::validate_cli_build_policy(req)?;
        let start_time = Instant::now();

        // 1. Create ephemeral workspace (RAII auto-cleanup)
        let workspace = EphemeralWorkspace::create()?;
        let context_path = workspace.copy_context_from(&req.context_dir, None)?;

        // 2. Build CLI invocation
        let invocation = cli::build_cli_args(self.info.kind, req, &context_path, &[])?;

        let mut child = tokio::process::Command::new(&invocation.program)
            .args(&invocation.args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| AppError::Upstream(format!("failed to spawn {}: {e}", invocation.program)))?;

        let stdout = child.stdout.take().ok_or_else(|| AppError::internal("missing child stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| AppError::internal("missing child stderr"))?;

        let ring = Arc::new(tokio::sync::Mutex::new(RedactedLogRing::new(self.max_log_bytes)));
        let ring_out = Arc::clone(&ring);
        let ring_err = Arc::clone(&ring);

        let out_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                ring_out.lock().await.push_line(&line);
            }
        });

        let err_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                ring_err.lock().await.push_line(&line);
            }
        });

        // 3. Await completion bounded by hard timeout
        let status = match tokio::time::timeout(self.timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(e)) => return Err(AppError::Upstream(format!("build process error: {e}"))),
            Err(_) => {
                let _ = child.kill().await;
                return Err(AppError::Upstream(format!(
                    "build timed out after {}s",
                    self.timeout.as_secs()
                )));
            }
        };

        let _ = out_task.await;
        let _ = err_task.await;

        let log_excerpt = ring.lock().await.excerpt();

        if !status.success() {
            return Err(AppError::Upstream(format!(
                "build failed with exit status {status}: {log_excerpt}"
            )));
        }

        // 4. Resolve image digest
        let digest = self.image_digest(&req.image_tag).await?.ok_or_else(|| {
            AppError::Upstream(format!(
                "build completed but the builder did not expose a verifiable immutable SHA-256 image digest for {}; refusing to create a release record",
                req.image_tag
            ))
        })?;

        Ok(BuildOutcome {
            digest,
            image_ref: req.image_tag.clone(),
            log_excerpt,
            duration: start_time.elapsed(),
            cached_layers: 0,
        })
    }

    async fn image_digest(&self, image_ref: &str) -> Result<Option<ImageDigest>, AppError> {
        let invocation = cli::image_digest_args(self.info.kind, image_ref);

        let output = tokio::process::Command::new(&invocation.program)
            .args(&invocation.args)
            .output()
            .await
            .map_err(|e| AppError::Upstream(format!("failed to inspect image digest: {e}")))?;

        if !output.status.success() {
            return Ok(None);
        }

        let raw = String::from_utf8_lossy(&output.stdout);
        let raw = raw.trim();
        if raw.is_empty() || raw == "<none>" || raw == "<no value>" {
            return Ok(None);
        }

        let digest = ImageDigest::parse(raw).map_err(|reason| {
            AppError::Upstream(format!(
                "builder returned an invalid immutable image digest for {image_ref}: {reason}"
            ))
        })?;
        Ok(Some(digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn image_digest_accepts_canonical_sha256() {
        let parsed = ImageDigest::parse(format!("sha256:{VALID_HEX}")).unwrap();
        assert_eq!(parsed.as_str(), format!("sha256:{VALID_HEX}"));
    }

    #[test]
    fn image_digest_strips_repository_qualifier() {
        let parsed = ImageDigest::parse(format!("ghcr.io/acme/service@sha256:{VALID_HEX}")).unwrap();
        assert_eq!(parsed.as_str(), format!("sha256:{VALID_HEX}"));
    }

    #[test]
    fn image_digest_rejects_tags_and_truncated_values() {
        assert!(ImageDigest::parse("service:latest").is_err());
        assert!(ImageDigest::parse("sha256:deadbeef").is_err());
        assert!(ImageDigest::parse("<none>").is_err());
    }

    #[test]
    fn image_digest_rejects_non_sha256_algorithms_and_uppercase_hex() {
        assert!(ImageDigest::parse(format!("sha512:{VALID_HEX}")).is_err());
        assert!(ImageDigest::parse(format!("sha256:{}", "A".repeat(64))).is_err());
    }
}

