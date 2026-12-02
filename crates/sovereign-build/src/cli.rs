use std::path::Path;
use sovereign_core::error::AppError;
use sovereign_core::ports::build::{BuildEngineKind, BuildNetwork, BuildRequest};

/// Builder CLI invocation arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliInvocation {
    pub program: String,
    pub args: Vec<String>,
}

/// Validate a network policy before creating a workspace or spawning a builder.
///
/// The legacy CLI adapter cannot create and enforce an allowlisted egress
/// proxy network. Returning an error here prevents work on a request whose
/// security contract cannot be met.
fn registry_egress_not_supported() -> AppError {
    AppError::unsupported(
        "registry-only build egress is not implemented by the CLI builder; refusing unsafe host networking",
    )
}

pub fn validate_build_network(network: BuildNetwork) -> Result<(), AppError> {
    match network {
        BuildNetwork::None | BuildNetwork::Open => Ok(()),
        BuildNetwork::Registry => Err(registry_egress_not_supported()),
    }
}

/// Validate security/resource promises before the legacy CLI adapter performs
/// any build-side effect. This adapter must not claim that a requested policy
/// is enforced when the command line cannot express it.
pub fn validate_cli_build_policy(req: &BuildRequest) -> Result<(), AppError> {
    validate_build_network(req.network)?;

    if req.resources.disk_quota_bytes.is_some() {
        return Err(AppError::unsupported(
            "per-build disk quota is not enforced by the legacy CLI builder; use the Sovereign native build worker",
        ));
    }
    if req.resources.memory_bytes.is_some_and(|value| value <= 0) {
        return Err(AppError::validation("build memory limit must be positive"));
    }
    if req.resources.cpus.is_some_and(|value| !value.is_finite() || value <= 0.0) {
        return Err(AppError::validation("build CPU limit must be finite and positive"));
    }
    if req.resources.pids_limit.is_some_and(|value| value <= 0) {
        return Err(AppError::validation("build PID limit must be positive"));
    }

    Ok(())
}

/// Construct CLI arguments for building an image across OCI engines.
pub fn build_cli_args(
    kind: BuildEngineKind,
    req: &BuildRequest,
    context_path: &Path,
    resolved_secrets: &[(String, String)],
) -> Result<CliInvocation, AppError> {
    validate_cli_build_policy(req)?;

    let program = kind.as_str().to_string();
    let mut args = Vec::new();

    match kind {
        BuildEngineKind::Docker => {
            args.push("build".to_string());
        }
        BuildEngineKind::Podman => {
            args.push("build".to_string());
        }
        BuildEngineKind::Nerdctl => {
            args.push("build".to_string());
        }
        BuildEngineKind::Buildah => {
            args.push("bud".to_string());
        }
    }

    // Tag
    args.push("-t".to_string());
    args.push(req.image_tag.clone());

    // Dockerfile path
    args.push("-f".to_string());
    let dockerfile_path = context_path.join(&req.dockerfile);
    args.push(dockerfile_path.to_string_lossy().to_string());

    // Target stage
    if let Some(target) = &req.target {
        args.push("--target".to_string());
        args.push(target.clone());
    }

    // Network policy
    match req.network {
        BuildNetwork::None => {
            args.push("--network=none".to_string());
        }
        BuildNetwork::Registry => return Err(registry_egress_not_supported()),
        BuildNetwork::Open => {
            // Explicit open egress
        }
    }

    // Resources
    if let Some(mem) = req.resources.memory_bytes {
        args.push(format!("--memory={mem}"));
        args.push(format!("--memory-swap={mem}"));
    }
    if let Some(cpus) = req.resources.cpus {
        args.push(format!("--cpus={cpus}"));
    }
    if let Some(pids) = req.resources.pids_limit {
        args.push(format!("--pids-limit={pids}"));
    }

    // Security options for rootful builders
    if kind == BuildEngineKind::Docker {
        args.push("--security-opt=no-new-privileges".to_string());
        args.push("--cap-drop=ALL".to_string());
    }

    // Labels
    for (k, v) in &req.labels {
        args.push(format!("--label={k}={v}"));
    }

    // Build args (resolved)
    for (k, v) in resolved_secrets {
        args.push(format!("--build-arg={k}={v}"));
    }

    // Context path (positional last argument)
    args.push(context_path.to_string_lossy().to_string());

    Ok(CliInvocation { program, args })
}

/// Construct CLI arguments for probing image digest.
pub fn image_digest_args(kind: BuildEngineKind, image_ref: &str) -> CliInvocation {
    let program = kind.as_str().to_string();
    let args = match kind {
        BuildEngineKind::Docker | BuildEngineKind::Podman | BuildEngineKind::Nerdctl => {
            vec![
                "image".to_string(),
                "inspect".to_string(),
                "--format".to_string(),
                "{{index .RepoDigests 0}}".to_string(),
                image_ref.to_string(),
            ]
        }
        BuildEngineKind::Buildah => {
            vec![
                "inspect".to_string(),
                "--format".to_string(),
                "{{.FromImageDigest}}".to_string(),
                image_ref.to_string(),
            ]
        }
    };
    CliInvocation { program, args }
    #[test]
    fn legacy_cli_builder_rejects_invalid_resource_limits() {
        let mut req = BuildRequest {
            app_id: AppId::new(),
            context_dir: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            build_args: BTreeMap::new(),
            target: None,
            network: BuildNetwork::None,
            resources: BuildResources {
                disk_quota_bytes: None,
                ..BuildResources::default()
            },
            labels: BTreeMap::new(),
            image_tag: "my-app:test".into(),
        };

        req.resources.memory_bytes = Some(0);
        assert!(validate_cli_build_policy(&req).is_err());

        req.resources.memory_bytes = None;
        req.resources.cpus = Some(f32::NAN);
        assert!(validate_cli_build_policy(&req).is_err());

        req.resources.cpus = None;
        req.resources.pids_limit = Some(-1);
        assert!(validate_cli_build_policy(&req).is_err());
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use sovereign_core::domain::AppId;
    use sovereign_core::ports::build::BuildResources;

    #[test]
    fn test_docker_cli_args_generation() {
        let req = BuildRequest {
            app_id: AppId::new(),
            context_dir: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            build_args: BTreeMap::new(),
            target: Some("runner".into()),
            network: BuildNetwork::None,
            resources: BuildResources {
                disk_quota_bytes: None,
                ..BuildResources::default()
            },
            labels: BTreeMap::new(),
            image_tag: "my-app:v1".into(),
        };

        let cli = build_cli_args(
            BuildEngineKind::Docker,
            &req,
            Path::new("/tmp/build-ctx"),
            &[],
        ).unwrap();

        assert_eq!(cli.program, "docker");
        assert!(cli.args.contains(&"build".to_string()));
        assert!(cli.args.contains(&"-t".to_string()));
        assert!(cli.args.contains(&"my-app:v1".to_string()));
        assert!(cli.args.contains(&"--network=none".to_string()));
        assert!(cli.args.contains(&"--target".to_string()));
        assert!(cli.args.contains(&"runner".to_string()));
    }
    #[test]
    fn legacy_cli_builder_rejects_unenforced_disk_quota() {
        let req = BuildRequest {
            app_id: AppId::new(),
            context_dir: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            build_args: BTreeMap::new(),
            target: None,
            network: BuildNetwork::None,
            resources: BuildResources::default(),
            labels: BTreeMap::new(),
            image_tag: "my-app:test".into(),
        };

        let error = validate_cli_build_policy(&req).unwrap_err();
        assert!(error.to_string().contains("per-build disk quota is not enforced"));
    }

    #[test]
    fn registry_only_network_never_falls_back_to_host_networking() {
        let req = BuildRequest {
            app_id: AppId::new(),
            context_dir: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            build_args: BTreeMap::new(),
            target: None,
            network: BuildNetwork::Registry,
            resources: BuildResources::default(),
            labels: BTreeMap::new(),
            image_tag: "my-app:test".into(),
        };

        let error = build_cli_args(
            BuildEngineKind::Docker,
            &req,
            Path::new("/tmp/build-ctx"),
            &[],
        )
        .unwrap_err();

        assert!(error.to_string().contains("refusing unsafe host networking"));
    }

}