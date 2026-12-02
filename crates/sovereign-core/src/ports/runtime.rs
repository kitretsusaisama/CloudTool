// The runtime port. Implemented by `sovereign-runtime-docker` (bollard)
// and any future adapter (e.g. containerd, podman, firecracker).
//
// Per `docs/architecture.md` §1.3, the runtime owns: image pull,
// container create/start/stop/remove, log streaming, and healthcheck.
// The runtime MUST be a pure port — it does not know about storage,
// audit, or the CLI. A use case composes the runtime with storage.

use std::time::Duration;
use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// The result of a single health probe. Reported in the deployment
/// payload so the operator can see latency + cause on failure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthResult {
    /// `true` if the probe returned 2xx (HTTP) or the TCP port was open.
    pub ok: bool,
    /// Wall-clock latency from probe start to first response byte.
    pub latency_ms: u64,
    /// On failure, the cause (timeout, 5xx, refused, dns, etc.).
    pub error: Option<String>,
}

/// The container spec the deploy use case hands to the runtime. The
/// runtime is free to extend it (network mode, cgroup limits, etc.) —
/// the use case only needs the minimum to get a container serving.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerSpec {
    /// Image ref to run (e.g. `ghcr.io/me/api:v1`).
    pub image: String,
    /// Container name. Always build this with [`container_name`]; the
    /// format must not be inlined (see that function for why).
    pub name: String,
    /// Port the app listens on inside the container. Mapped to a
    /// host port by the runtime.
    pub port: u16,
    /// Pin the container's port to this exact host port.
    ///
    /// `None` (the default) lets the runtime pick an ephemeral host
    /// port. That is what makes blue-green possible: the new version
    /// binds a *different* host port than the version still serving,
    /// so both can be up simultaneously and the proxy can shift
    /// traffic only once the new one is healthy.
    ///
    /// `Some(p)` is for the cases where the host port is already
    /// known and must be stable (a pre-provisioned firewall rule, an
    /// externally-configured reverse proxy).
    #[serde(default)]
    pub host_port: Option<u16>,
    /// Env vars for the workload.
    ///
    /// Runtime adapters must deliver these out-of-band: containers get
    /// them via the Docker API's `Env` (never argv), systemd natives
    /// via a 0600 `EnvironmentFile`. Never render values into unit
    /// files, command lines or logs — they are process-visible.
    pub env: Vec<(String, String)>,
    /// Volume mounts. Use sparingly; sovereign's F7 encrypted-secret
    /// path avoids mounts entirely.
    pub mounts: Vec<MountSpec>,
    /// Optional app runtime isolation config (resource limits, network isolation, mounts).
    #[serde(default)]
    pub isolation: Option<crate::domain::AppRuntimeConfig>,
    /// App ID owning this container. Used for per-app isolated network name.
    #[serde(default)]
    pub app_id: Option<crate::domain::AppId>,
    /// Control-plane-owned labels used to prove exact deployment ownership
    /// during remote observation and crash recovery. Callers must not copy
    /// arbitrary tenant-provided labels into this map.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// The canonical container name for a deployment.
///
/// **This is the single source of the container-naming contract.**
/// Format: `sovereign-<app_id>-<deployment_id>`.
///
/// Deploy creates the container under this name; rollback, the
/// auto-rollback prober and `sovereign logs` all look it up again
/// afterwards. When the format was inlined at each of those sites
/// independently, a drift in any one of them produced a container the
/// others could not find -- deploy would "succeed" while logs and
/// rollback failed against a name nobody else agreed on. Worse, the
/// integration tests embedded their own copy of the format, so they
/// drifted in lockstep with the code instead of catching it.
///
/// Callers should treat this as the only way to obtain a container
/// name, and never assemble one by hand.
pub fn container_name(
    app_id: impl std::fmt::Display,
    deployment_id: impl std::fmt::Display,
) -> String {
    format!("sovereign-{app_id}-{deployment_id}")
}

/// A single bind mount.
pub use crate::domain::app_runtime_config::MountSpec;

/// Lifecycle state returned by an authoritative container inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerLifecycleState {
    Created,
    Running,
    Paused,
    Restarting,
    Removing,
    Exited,
    Dead,
    Unknown,
}

/// One daemon-reported host binding for a container TCP port. The host IP is
/// retained verbatim: callers must not infer loopback from a port number or
/// from the requested spec. An empty host IP is unknown and must fail closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPortBinding {
    pub host_ip: String,
    pub host_port: u16,
}

/// Identity-bound observation of one exact runtime container. Unlike
/// `ServiceState`, this includes the daemon identity, configured image,
/// ownership labels and every published host binding required to reconcile
/// an ambiguous remote create/start effect. Multiple bindings are preserved;
/// callers must reject unexpected or non-loopback bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerObservation {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: ContainerLifecycleState,
    pub restart_count: u32,
    pub host_port_bindings: BTreeMap<u16, Vec<HostPortBinding>>,
    pub labels: BTreeMap<String, String>,
}

/// What the runtime observes about a running container or native unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceState {
    /// True if the workload is actively running.
    pub running: bool,
    /// When the current process/container started, if available (unix timestamp in seconds).
    pub started_at: Option<i64>,
    /// Number of times the workload restarted since first install/launch.
    pub restart_count: u32,
    /// The health path the unit or container declares, if any.
    pub health_path: Option<String>,
}

/// Log output stream source (stdout or stderr).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

impl std::fmt::Display for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdout => write!(f, "stdout"),
            Self::Stderr => write!(f, "stderr"),
        }
    }
}

/// A single structured log line from a container or native journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<i64>,
    pub stream: Stream,
    pub line: String,
}

/// Options controlling log tailing and streaming.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogOptions {
    pub tail: usize,
    pub follow: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grep: Option<String>,
}

impl Default for LogOptions {
    fn default() -> Self {
        Self {
            tail: 100,
            follow: false,
            since: None,
            grep: None,
        }
    }
}

/// Type alias for an asynchronous stream of log lines.
pub type LogStream = std::pin::Pin<Box<dyn futures::Stream<Item = Result<LogLine, AppError>> + Send>>;

/// Execution bounds and limits for running a command in a workload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOptions {
    pub timeout: Duration,
    pub max_output: usize,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_output: 64 * 1024,
        }
    }
}

/// The outcome of executing a non-interactive command inside a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u64,
}

/// Where the runtime finds its daemon. The CLI flag/env is resolved
/// into one of these values in the runtime adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEndpoint {
    /// Unix socket: `/var/run/docker.sock`, `/run/podman/podman.sock`, etc.
    UnixSocket(String),
    /// TCP endpoint (e.g. `tcp://docker:2375` on a remote host).
    Tcp(String),
    /// Named pipe (Windows): `//./pipe/docker_engine`.
    NamedPipe(String),
}

impl RuntimeEndpoint {
    /// String representation of the endpoint path or address.
    pub fn as_str(&self) -> &str {
        match self {
            Self::UnixSocket(s) | Self::Tcp(s) | Self::NamedPipe(s) => s,
        }
    }

    /// Whether this endpoint points to a Podman socket.
    pub fn is_podman(&self) -> bool {
        self.as_str().contains("podman")
    }

    /// Resolve an endpoint from a URI or file path string.
    pub fn parse(val: &str) -> Option<Self> {
        let trimmed = val.trim();
        if let Some(path) = trimmed.strip_prefix("unix://") {
            Some(Self::UnixSocket(path.to_string()))
        } else if let Some(addr) = trimmed.strip_prefix("tcp://") {
            Some(Self::Tcp(addr.to_string()))
        } else if let Some(path) = trimmed.strip_prefix("npipe://") {
            Some(Self::NamedPipe(path.to_string()))
        } else if trimmed.starts_with('/') {
            Some(Self::UnixSocket(trimmed.to_string()))
        } else if trimmed.starts_with(r"\\.\pipe\") {
            Some(Self::NamedPipe(trimmed.to_string()))
        } else {
            None
        }
    }

    /// Resolve runtime endpoint by probing environment variables and well-known sockets.
    ///
    /// Probe order:
    /// 1. `SOVEREIGN_CONTAINER_ENGINE` (explicit override)
    /// 2. `DOCKER_HOST`
    /// 3. `CONTAINER_HOST` (Podman convention)
    /// 4. Rootless Podman (`/run/user/<uid>/podman/podman.sock` or `$XDG_RUNTIME_DIR/podman/podman.sock`)
    /// 5. Rootful Podman (`/run/podman/podman.sock`)
    /// 6. Docker socket (`/var/run/docker.sock` on Unix, `\\.\pipe\docker_engine` on Windows)
    pub fn from_env() -> Self {
        // 1. SOVEREIGN_CONTAINER_ENGINE
        if let Ok(val) = std::env::var("SOVEREIGN_CONTAINER_ENGINE") {
            let trimmed = val.trim();
            if trimmed.eq_ignore_ascii_case("podman") {
                #[cfg(unix)]
                {
                    if let Some(rootless) = Self::probe_rootless_podman() {
                        return rootless;
                    }
                    if std::path::Path::new("/run/podman/podman.sock").exists() {
                        return Self::UnixSocket("/run/podman/podman.sock".to_string());
                    }
                    return Self::UnixSocket("/run/podman/podman.sock".to_string());
                }
                #[cfg(windows)]
                return Self::NamedPipe(r"\\.\pipe\docker_engine".to_string());
            } else if trimmed.eq_ignore_ascii_case("docker") {
                if let Ok(host) = std::env::var("DOCKER_HOST") {
                    if let Some(ep) = Self::parse(&host) {
                        return ep;
                    }
                }
                #[cfg(unix)]
                return Self::UnixSocket("/var/run/docker.sock".to_string());
                #[cfg(windows)]
                return Self::NamedPipe(r"\\.\pipe\docker_engine".to_string());
            } else if let Some(ep) = Self::parse(trimmed) {
                return ep;
            }
        }

        // 2. DOCKER_HOST
        if let Ok(host) = std::env::var("DOCKER_HOST") {
            if let Some(ep) = Self::parse(&host) {
                return ep;
            }
        }

        // 3. CONTAINER_HOST
        if let Ok(host) = std::env::var("CONTAINER_HOST") {
            if let Some(ep) = Self::parse(&host) {
                return ep;
            }
        }

        // 4. Rootless Podman
        #[cfg(unix)]
        if let Some(rootless) = Self::probe_rootless_podman() {
            return rootless;
        }

        // 5. Rootful Podman
        #[cfg(unix)]
        if std::path::Path::new("/run/podman/podman.sock").exists() {
            return Self::UnixSocket("/run/podman/podman.sock".to_string());
        }

        // 6. Docker default
        #[cfg(unix)]
        return Self::UnixSocket("/var/run/docker.sock".to_string());
        #[cfg(windows)]
        return Self::NamedPipe(r"\\.\pipe\docker_engine".to_string());
    }

    #[cfg(unix)]
    fn probe_rootless_podman() -> Option<Self> {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            let candidate = format!("{xdg}/podman/podman.sock");
            if std::path::Path::new(&candidate).exists() {
                return Some(Self::UnixSocket(candidate));
            }
        }
        let uid = unsafe {
            extern "C" {
                fn getuid() -> u32;
            }
            getuid()
        };
        let candidate = format!("/run/user/{uid}/podman/podman.sock");
        if std::path::Path::new(&candidate).exists() {
            return Some(Self::UnixSocket(candidate));
        }
        None
    }
}

/// The runtime port. All methods return `AppError::Upstream` on
/// daemon errors and `AppError::Validation` on bad inputs.
#[async_trait]
pub trait RuntimePort: Send + Sync {
    /// Pull the image into the local daemon's image cache and return
    /// the **pinned reference** the pull resolved to.
    ///
    /// Pinning: when the registry exposes a digest for the pulled
    /// image, the returned ref is `<repo>@sha256:<digest>`. A release
    /// is identified by what was actually pulled, not by a mutable tag
    /// — deploy records the pinned ref on its row and rollback reuses
    /// that exact string, so a re-pulled tag can never shift the bits
    /// between "what ran" and "what rolls back".
    ///
    /// When no digest is available (e.g. a locally built image), the
    /// implementation returns the input unchanged; that is an honest
    /// downgrade, and the gap is logged.
    async fn pull_image(&self, image: &str) -> Result<String, AppError>;

    /// Create the container per the spec. Returns the daemon-assigned
    /// container id. The container is NOT yet started.
    async fn create_container(&self, spec: ContainerSpec) -> Result<String, AppError>;

    /// Start a previously-created container.
    async fn start_container(&self, id: &str) -> Result<(), AppError>;

    /// Graceful stop with a timeout. SIGTERM, then SIGKILL after the
    /// grace period. The runtime MUST honour the timeout — V0 deploy
    /// hangs are the #1 user pain.
    async fn stop_container(&self, id: &str, timeout: Duration) -> Result<(), AppError>;

    /// Remove the container (and its anonymous volumes). Must be called
    /// after `stop_container` returns; bollard will force-stop if not.
    async fn remove_container(&self, id: &str) -> Result<(), AppError>;

    /// Probe the container's health. HTTP if `path` starts with `/`,
    /// TCP otherwise. Retries per the runtime's policy (V0: 3 retries,
    /// exponential backoff up to 5s total).
    async fn healthcheck(
        &self,
        id: &str,
        port: u16,
        path: &str,
        timeout: Duration,
    ) -> Result<HealthResult, AppError>;

    /// Inspect a container by its exact runtime name. `Ok(None)` means the
    /// daemon authoritatively returned not-found; transport, permission and
    /// daemon errors must remain errors and must never be collapsed into
    /// absence. The default is fail-closed for adapters without this contract.
    async fn inspect_container(&self, _container_name: &str) -> Result<Option<ContainerObservation>, AppError> {
        Err(AppError::unsupported("this runtime does not support identity-bound container inspection"))
    }

    /// Report what the daemon observes about the container: `State`,
    /// `RestartCount`, `StartedAt`.
    async fn describe_service(&self, container_name: &str) -> Result<ServiceState, AppError>;

    /// Stream container logs.
    async fn logs(&self, _id: &str, _opts: &LogOptions) -> Result<LogStream, AppError> {
        Err(AppError::unsupported("this runtime does not support logs"))
    }

    /// Execute a command in the container.
    async fn exec(&self, _id: &str, _argv: &[String], _opts: &ExecOptions) -> Result<ExecResult, AppError> {
        Err(AppError::upstream("this runtime does not support exec"))
    }

    /// The digest the runtime has locally for `image`, if any.
    async fn image_digest(&self, _image: &str) -> Result<Option<String>, AppError> {
        Ok(None)
    }

    /// The **host** port the container's `container_port` is published
    /// on, as the runtime actually bound it.
    ///
    /// This is the port a health probe, a log tail, and the reverse
    /// proxy must target. It is not necessarily the container port:
    /// when [`ContainerSpec::host_port`] is `None` the runtime picks
    /// an ephemeral host port, and the caller has to ask which one.
    ///
    /// Implementations that cannot report the binding (a runtime
    /// without port publishing) return an `Upstream` error rather
    /// than guessing — a wrong port here sends traffic to the wrong
    /// container, which is worse than a loud failure.
    async fn container_host_port(&self, id: &str, container_port: u16) -> Result<u16, AppError>;
}

/// Spec for a native (systemd-managed) app. Used by the native runtime
/// adapter to generate systemd unit files and manage the app lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeUnitSpec {
    /// App name (DNS-label safe).
    pub name: String,
    /// Absolute path to the binary.
    pub bin_path: String,
    /// systemd `ExecStart` template. Supports `{port}` substitution.
    pub exec_start: String,
    /// Port the app listens on.
    pub port: u16,
    /// Environment variables.
    pub env: Vec<(String, String)>,
    /// HTTP health check path (e.g. `/health`).
    pub health_path: String,
    /// System user to run as (e.g. `sovereign-myapp`).
    pub user: String,
    /// App data directory (e.g. `/opt/sovereign/apps/myapp/data`).
    pub data_dir: String,
    /// Optional app runtime isolation config (resource limits, network isolation, mounts).
    #[serde(default)]
    pub isolation: Option<crate::domain::AppRuntimeConfig>,
}

/// The systemd-native runtime port. Manages systemd units for native
/// (non-container) apps.
#[async_trait]
pub trait SystemdNativePort: Send + Sync {
    /// Install and start a native app's systemd unit.
    async fn install_unit(&self, spec: &NativeUnitSpec) -> Result<(), AppError>;

    /// Stop and remove a native app's systemd unit.
    async fn remove_unit(&self, app_name: &str) -> Result<(), AppError>;

    /// Restart a native app's systemd unit.
    async fn restart_unit(&self, app_name: &str) -> Result<(), AppError>;

    /// Check if a native app's systemd unit is active.
    async fn is_active(&self, app_name: &str) -> Result<bool, AppError>;

    /// Read native service logs via journalctl.
    async fn journal(&self, _app_name: &str, _opts: &LogOptions) -> Result<LogStream, AppError> {
        Err(AppError::unsupported("this systemd native port does not support journal logs"))
    }

    /// Report what systemd observes about the unit: `ActiveState`,
    /// `ExecMainStartTimestamp`, `NRestarts`.
    async fn describe_service(&self, app_name: &str) -> Result<ServiceState, AppError>;

    /// Allocate an available port in the ephemeral range.
    async fn allocate_port(&self) -> Result<u16, AppError>;

    /// Release a previously allocated port.
    async fn release_port(&self, port: u16) -> Result<(), AppError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_endpoint_parse_schemes() {
        assert_eq!(
            RuntimeEndpoint::parse("unix:///run/podman/podman.sock"),
            Some(RuntimeEndpoint::UnixSocket("/run/podman/podman.sock".to_string()))
        );
        assert_eq!(
            RuntimeEndpoint::parse("tcp://127.0.0.1:2375"),
            Some(RuntimeEndpoint::Tcp("127.0.0.1:2375".to_string()))
        );
        assert_eq!(
            RuntimeEndpoint::parse(r"npipe://\\.\pipe\docker_engine"),
            Some(RuntimeEndpoint::NamedPipe(r"\\.\pipe\docker_engine".to_string()))
        );
        assert_eq!(
            RuntimeEndpoint::parse("/var/run/docker.sock"),
            Some(RuntimeEndpoint::UnixSocket("/var/run/docker.sock".to_string()))
        );
    }

    #[test]
    fn runtime_endpoint_is_podman() {
        assert!(RuntimeEndpoint::UnixSocket("/run/user/1000/podman/podman.sock".to_string()).is_podman());
        assert!(RuntimeEndpoint::UnixSocket("/run/podman/podman.sock".to_string()).is_podman());
        assert!(!RuntimeEndpoint::UnixSocket("/var/run/docker.sock".to_string()).is_podman());
    }

    #[test]
    fn container_observation_has_stable_serialized_lifecycle_names() {
        assert_eq!(
            serde_json::to_string(&ContainerLifecycleState::Running).unwrap(),
            "\"running\"",
        );
        assert_eq!(
            serde_json::from_str::<ContainerLifecycleState>("\"exited\"").unwrap(),
            ContainerLifecycleState::Exited,
        );
    }

    #[test]
    fn container_observation_preserves_owner_labels_and_port_bindings() {
        let observation = ContainerObservation {
            id: "container-id".into(),
            name: "sovereign-app-deployment".into(),
            image: "registry.example/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            state: ContainerLifecycleState::Running,
            restart_count: 2,
            host_port_bindings: [(
                8080,
                vec![
                    HostPortBinding { host_ip: "127.0.0.1".into(), host_port: 49152 },
                    HostPortBinding { host_ip: "0.0.0.0".into(), host_port: 49153 },
                ],
            )].into_iter().collect(),
            labels: [("io.sovereign.deployment-id".into(), "deployment".into())]
                .into_iter()
                .collect(),
        };
        let encoded = serde_json::to_value(&observation).unwrap();
        assert_eq!(encoded["host_port_bindings"]["8080"][0]["host_ip"], "127.0.0.1");
        assert_eq!(encoded["host_port_bindings"]["8080"][0]["host_port"], 49152);
        assert_eq!(encoded["host_port_bindings"]["8080"][1]["host_ip"], "0.0.0.0");
        assert_eq!(encoded["host_port_bindings"]["8080"][1]["host_port"], 49153);
        assert_eq!(encoded["labels"]["io.sovereign.deployment-id"], "deployment");
        let decoded: ContainerObservation = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, observation);
    }
}
