use std::time::Duration;
use sovereign_core::error::AppError;
use sovereign_core::ports::build::{BuildEngineInfo, BuildEngineKind};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Detect available on-host OCI builder engine in priority order:
/// 1. `SOVEREIGN_BUILD_ENGINE` env override (`docker|podman|nerdctl|buildah`)
/// 2. Probe order: `podman`, `docker`, `nerdctl`, `buildah`
/// 3. Prefer rootless when available
pub async fn detect_build_engine() -> Result<BuildEngineInfo, AppError> {
    if let Ok(override_val) = std::env::var("SOVEREIGN_BUILD_ENGINE") {
        if let Some(kind) = BuildEngineKind::parse(&override_val.to_lowercase()) {
            return probe_engine(kind).await;
        } else {
            return Err(AppError::validation(format!(
                "invalid SOVEREIGN_BUILD_ENGINE: {override_val}; expected docker|podman|nerdctl|buildah"
            )));
        }
    }

    let candidates = [
        BuildEngineKind::Podman,
        BuildEngineKind::Docker,
        BuildEngineKind::Nerdctl,
        BuildEngineKind::Buildah,
    ];

    for &kind in &candidates {
        if let Ok(info) = probe_engine(kind).await {
            return Ok(info);
        }
    }

    Err(AppError::not_found(
        "no on-host build engine available (probed podman, docker, nerdctl, buildah); configure SOVEREIGN_BUILD_ENGINE or use deploy_mode: pull",
    ))
}

pub async fn probe_engine(kind: BuildEngineKind) -> Result<BuildEngineInfo, AppError> {
    let prog = kind.as_str();

    let output = tokio::time::timeout(
        PROBE_TIMEOUT,
        tokio::process::Command::new(prog)
            .arg("version")
            .output(),
    )
    .await
    .map_err(|_| AppError::Upstream(format!("probe timeout for {prog}")))?
    .map_err(|e| AppError::Upstream(format!("failed to execute {prog}: {e}")))?;

    if !output.status.success() {
        return Err(AppError::Upstream(format!(
            "{prog} returned status {}",
            output.status
        )));
    }

    let version_str = String::from_utf8_lossy(&output.stdout);
    let version = version_str
        .lines()
        .next()
        .unwrap_or("unknown")
        .trim()
        .to_string();

    let rootless = matches!(kind, BuildEngineKind::Podman | BuildEngineKind::Buildah);

    Ok(BuildEngineInfo {
        kind,
        version,
        rootless,
        supports_buildkit: matches!(kind, BuildEngineKind::Docker | BuildEngineKind::Podman),
    })
}
