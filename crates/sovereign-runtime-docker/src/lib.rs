//! # sovereign-runtime-docker
//!
//! **Docker runtime adapter for Sovereign.**
//!
//! Implements [`RuntimePort`] against the local Docker daemon (or a remote
//! one via `DOCKER_HOST`). Uses bollard for the Docker REST API.
//!
//! ## Features
//!
//! - **Image pull** — Pull images from any registry
//! - **Container lifecycle** — Create, start, stop, remove
//! - **Port mapping** — Bind to 127.0.0.1:$PORT
//! - **Health checks** — HTTP probe against container IP
//! - **Log streaming** — Stream stdout/stderr with follow mode
//!
//! ## Connection
//!
//! ```rust,no_run
//! use sovereign_runtime_docker::DockerRuntime;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Connect from DOCKER_HOST env or platform default
//! let runtime = DockerRuntime::connect_from_env().await?;
//!
//! // Or connect to a specific endpoint
//! use sovereign_core::ports::RuntimeEndpoint;
//! let runtime = DockerRuntime::connect(RuntimeEndpoint::UnixSocket("/var/run/docker.sock".into())).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Container Naming
//!
//! Containers are named `sovereign-{app_id}-{deployment_id}` to avoid
//! collisions during concurrent deploys of the same app.
//!
//! ## Port Binding
//!
//! V0 binds container ports to `127.0.0.1:$PORT` (loopback only).
//! The Caddy reverse proxy handles external traffic.

pub mod network;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bollard::container::{
    Config, CreateContainerOptions, RemoveContainerOptions, StopContainerOptions,
};
use bollard::image::CreateImageOptions;
use bollard::models::{ContainerStateStatusEnum, HostConfig};
use bollard::Docker;
use futures::StreamExt;
use tracing::{debug, info, instrument, warn};

use sovereign_core::error::AppError;
use sovereign_core::ports::{
    ContainerLifecycleState, ContainerObservation, ContainerSpec, HostPortBinding, HealthResult, RuntimeEndpoint,
    RuntimePort, ServiceState,
};


/// Apply the explicitly requested user-namespace mode to a Docker container.
///
/// The adapter can force host namespace mode, but it cannot prove that the
/// connected daemon has a correctly configured per-container remap mapping.
/// Silently leaving `userns_mode` unset for `Remap` would turn a requested
/// security control into a no-op, so the adapter rejects it until it can
/// verify daemon-side remapping. The Sovereign native runtime will implement
/// mapped identities directly in its privileged broker.
fn apply_userns_mode(
    host_config: &mut HostConfig,
    mode: sovereign_core::domain::UsernsMode,
) -> Result<(), AppError> {
    match mode {
        sovereign_core::domain::UsernsMode::Host => {
            host_config.userns_mode = Some("host".to_string());
            Ok(())
        }
        sovereign_core::domain::UsernsMode::Remap => Err(AppError::unsupported(
            "Docker adapter cannot verify a per-container user namespace remap; use the Sovereign native runtime or configure and verify a supported daemon remap profile",
        )),
    }
}

/// The Docker-backed runtime. Cheap to clone (`Arc` inside).
#[derive(Clone)]
pub struct DockerRuntime {
    inner: Arc<Docker>,
}

impl std::fmt::Debug for DockerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DockerRuntime").finish_non_exhaustive()
    }
}

impl DockerRuntime {
    /// Connect to the daemon at the resolved endpoint.
    #[instrument]
    pub async fn connect(endpoint: RuntimeEndpoint) -> Result<Self, AppError> {
        let docker = match endpoint {
            RuntimeEndpoint::UnixSocket(path) => {
                let clean = path.trim_start_matches("unix://");
                Docker::connect_with_socket(clean, 120, bollard::API_DEFAULT_VERSION)
                    .map_err(|e| AppError::Upstream(format!("docker connect (unix): {e}")))?
            }
            RuntimeEndpoint::Tcp(addr) => {
                let clean = addr.trim_start_matches("tcp://");
                Docker::connect_with_http(clean, 120, bollard::API_DEFAULT_VERSION)
                    .map_err(|e| AppError::Upstream(format!("docker connect (tcp): {e}")))?
            }
            RuntimeEndpoint::NamedPipe(path) => {
                let clean = path.trim_start_matches("npipe://");
                Docker::connect_with_named_pipe(clean, 120, bollard::API_DEFAULT_VERSION)
                    .map_err(|e| AppError::Upstream(format!("docker connect (npipe): {e}")))?
            }
        };
        // Ping the daemon. A successful `version` call proves the
        // socket is alive and the version is compatible.
        docker
            .version()
            .await
            .map_err(|e| AppError::Upstream(format!("docker ping failed: {e}")))?;
        info!("docker runtime connected");
        Ok(Self {
            inner: Arc::new(docker),
        })
    }

    /// Connect using `DOCKER_HOST` (or the platform default).
    pub async fn connect_from_env() -> Result<Self, AppError> {
        Self::connect(RuntimeEndpoint::from_env()).await
    }

    /// Access the inner bollard `Docker` handle for operations not
    /// covered by `RuntimePort` (e.g. log streaming).
    pub fn inner_handle(&self) -> &Docker {
        &self.inner
    }

    /// Stream container logs. Returns a pinned stream of log lines.
    /// Each line is a `(is_stderr, message_bytes)` tuple.
    pub fn logs(
        &self,
        container_name: &str,
        tail: &str,
        follow: bool,
    ) -> impl futures::Stream<Item = Result<(bool, Vec<u8>), AppError>> {
        let opts = bollard::container::LogsOptions::<String> {
            stdout: true,
            stderr: true,
            tail: tail.to_string(),
            follow,
            ..Default::default()
        };
        let stream = self.inner.logs(container_name, Some(opts));
        stream.map(|chunk| {
            chunk
                .map(|output| match output {
                    bollard::container::LogOutput::StdOut { message } => (false, message.to_vec()),
                    bollard::container::LogOutput::StdErr { message } => (true, message.to_vec()),
                    bollard::container::LogOutput::Console { message } => (false, message.to_vec()),
                    _ => (false, Vec::new()),
                })
                .map_err(|e| AppError::Upstream(format!("log stream: {e}")))
        })
    }
}

/// The Docker port key and host binding for a container spec.
///
/// Returns the `PortMap` key (`"<port>/tcp"`) and the binding that
/// publishes it.
///
/// The binding is always on `127.0.0.1`: the container is reachable
/// from the loopback only, and the reverse proxy is what exposes it
/// to the world.
///
/// `spec.host_port`:
///   * `Some(p)` — publish on exactly `p`.
///   * `None`    — publish on an ephemeral port the daemon picks.
///     This is the default, and it is what lets two versions of the
///     same app run at once (blue-green). Pinning every container to
///     the same port meant the second deploy failed with "port is
///     already allocated".
///
/// Pure, so the port semantics are unit-testable without a Docker
/// daemon.
pub fn port_binding(spec: &ContainerSpec) -> (String, bollard::models::PortBinding) {
    let port_key = format!("{}/tcp", spec.port);
    let host_binding = bollard::models::PortBinding {
        host_ip: Some("127.0.0.1".into()),
        host_port: spec.host_port.map(|p| p.to_string()),
    };
    (port_key, host_binding)
}

/// Resolve the digest-pinned form of `image` from its
/// `RepoDigests` (`"<registry-host>/<path>@sha256:…"`, one per pushed
/// registry).
///
/// Preference order:
///   1. the entry whose repo matches the requested ref's repo — the
///      full `registry-host[:port]/path` identity with any tag or
///      digest stripped;
///   2. the first entry (the ambiguity is logged by the caller);
///   3. the input unchanged, when there are no digests at all
///      (locally built image / digest-less cache).
///
/// Pure, so the pinning rules are unit-testable without a Docker
/// daemon.
pub fn pin_from_repo_digests(image: &str, repo_digests: &[String]) -> String {
    if repo_digests.is_empty() {
        return image.to_string();
    }
    /// A ref's repo identity: everything before the `@digest`, with a
    /// trailing `:tag` on the final path segment removed. A `:` in the
    /// final segment is always a tag — a registry-port colon lives in
    /// an earlier component — so the strip is unambiguous.
    fn repo_of(r: &str) -> String {
        let stem = r.split('@').next().unwrap_or(r);
        match stem.rsplit_once('/') {
            Some((dir, last)) => match last.split_once(':') {
                Some((name, _)) => format!("{dir}/{name}"),
                None => stem.to_string(),
            },
            None => match stem.split_once(':') {
                Some((name, _)) => name.to_string(),
                None => stem.to_string(),
            },
        }
    }
    let repo = repo_of(image);
    match repo_digests.iter().find(|d| repo_of(d) == repo) {
        Some(d) => d.clone(),
        None => {
            tracing::warn!(
                image,
                ?repo_digests,
                "no RepoDigests entry matches the requested image's repo; \
                 pinning to the first reported digest"
            );
            repo_digests[0].clone()
        }
    }
}

/// The host port a container's `container_port` was published on, read
/// from an inspect response.
///
/// Returns `None` when the daemon reports no binding for that port —
/// the container was created without publishing it, or the daemon
/// has not assigned one yet. Callers turn that into an error rather
/// than guessing: routing traffic at the wrong port is worse than a
/// loud failure.
///
/// Pure, so the resolution is unit-testable without a Docker daemon.
pub fn host_port_from_inspect(
    inspect: &bollard::models::ContainerInspectResponse,
    container_port: u16,
) -> Option<u16> {
    let key = format!("{container_port}/tcp");
    inspect
        .network_settings
        .as_ref()
        .and_then(|ns| ns.ports.as_ref())
        .and_then(|ports| ports.get(&key))
        .and_then(|entries| entries.as_ref())
        .and_then(|entries| entries.first())
        .and_then(|b| b.host_port.as_deref())
        .and_then(|s| s.parse::<u16>().ok())
}

/// Parse Docker's `State.StartedAt` into unix epoch seconds.
///
/// The daemon reports `0001-01-01T00:00:00Z` for a container that has
/// never started, which is not a timestamp but a blank — `None` is the
/// honest answer, and a caller that computed an uptime from the zero
/// value would report a service as billions of seconds old.
///
/// Pure, so the parsing is unit-testable without a Docker daemon.
pub fn parse_docker_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("0001-01-01") {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.timestamp())
        .ok()
}

const EXEC_ENV_BINARY: &str = "/usr/bin/env";
const EXEC_TIMEOUT_BINARY: &str = "/usr/bin/timeout";
const EXEC_SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Build a shell-free, environment-scrubbed exec argv. Docker inherits the
/// container's configured environment for exec sessions; an `Env: []` API
/// field does not clear that inherited environment. `env -i` is deliberately
/// the outermost process so even the timeout supervisor receives only the
/// minimal environment. `timeout` escalates TERM to KILL after one second.
/// The image must provide coreutils-compatible binaries at `/usr/bin/env` and
/// `/usr/bin/timeout`; fixed paths prevent container-controlled PATH substitution.
/// Otherwise the requested command is not run and exec fails closed.
fn build_isolated_exec_argv(argv: &[String], timeout: std::time::Duration) -> Vec<String> {
    let mut command = vec![
        EXEC_ENV_BINARY.to_string(),
        "-i".to_string(),
        format!("PATH={EXEC_SAFE_PATH}"),
        "HOME=/tmp".to_string(),
        "TMPDIR=/tmp".to_string(),
        "LC_ALL=C".to_string(),
        EXEC_TIMEOUT_BINARY.to_string(),
        "--signal=TERM".to_string(),
        "--kill-after=1s".to_string(),
        format!("{}s", timeout.as_secs().max(1)),
    ];
    command.extend(argv.iter().cloned());
    command
}

fn append_bounded_bytes(target: &mut Vec<u8>, value: &[u8], max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(target.len());
    let copied = value.len().min(remaining);
    target.extend_from_slice(&value[..copied]);
    copied < value.len()
}

fn parse_docker_log_line(line: &str) -> (Option<i64>, &str) {
    if line.len() > 30 && (line.starts_with("19") || line.starts_with("20")) {
        if let Some((ts_str, msg)) = line.split_once(' ') {
            if let Some(ts) = parse_docker_timestamp(ts_str) {
                return (Some(ts), msg);
            }
        }
    }
    (None, line)
}

const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

/// Append a Docker frame to one stream buffer and emit only complete lines.
/// A frame boundary is not a line boundary, so redaction must not see fragments.
fn append_docker_log_frame(
    buffer: &mut Vec<u8>,
    bytes: &[u8],
    source: sovereign_core::ports::Stream,
) -> Result<Vec<sovereign_core::ports::LogLine>, AppError> {
    let mut lines = Vec::new();
    for part in bytes.split_inclusive(|byte| *byte == b'\n') {
        let has_newline = part.last() == Some(&b'\n');
        let content = if has_newline { &part[..part.len() - 1] } else { part };
        if buffer.len().saturating_add(content.len()) > MAX_LOG_LINE_BYTES {
            return Err(AppError::Upstream("Docker log line exceeds the 64 KiB safety limit".to_string()));
        }
        buffer.extend_from_slice(content);
        if has_newline {
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            if !buffer.is_empty() {
                let raw = std::mem::take(buffer);
                let text = String::from_utf8_lossy(&raw);
                let (ts, line) = parse_docker_log_line(&text);
                lines.push(sovereign_core::ports::LogLine { ts, stream: source, line: line.to_string() });
            } else {
                buffer.clear();
            }
        }
    }
    Ok(lines)
}

fn finish_docker_log_buffer(
    buffer: &mut Vec<u8>,
    source: sovereign_core::ports::Stream,
) -> Result<Option<sovereign_core::ports::LogLine>, AppError> {
    if buffer.is_empty() {
        return Ok(None);
    }
    if buffer.len() > MAX_LOG_LINE_BYTES {
        return Err(AppError::Upstream("Docker log line exceeds the 64 KiB safety limit".to_string()));
    }
    let raw = std::mem::take(buffer);
    let text = String::from_utf8_lossy(&raw);
    let (ts, line) = parse_docker_log_line(&text);
    Ok(Some(sovereign_core::ports::LogLine { ts, stream: source, line: line.to_string() }))
}

#[async_trait]
impl RuntimePort for DockerRuntime {
    #[instrument(skip(self))]
    async fn pull_image(&self, image: &str) -> Result<String, AppError> {
        let opts: CreateImageOptions<'_, String> = CreateImageOptions {
            from_image: image.to_string(),
            ..Default::default()
        };
        // `create_image` returns a Stream (synchronous fn, not async).
        // We don't `.await` the call itself; we await the inner
        // `StreamExt::next` futures to drain progress events.
        let mut stream = self.inner.create_image(Some(opts), None, None);
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(_info) => debug!("pull chunk: ok"),
                Err(e) => {
                    return Err(AppError::Upstream(format!(
                        "pull_image({image}) stream: {e}"
                    )));
                }
            }
        }

        // Pin the pulled image by digest. A release is identified by
        // what actually ran, not by a mutable tag: the deploy use case
        // records the returned ref on its row, and a later rollback
        // reuses that exact string (`<repo>@sha256:<digest>`). When the
        // registry exposes no digests at all (locally built image,
        // some caches), the input ref is returned unchanged and the
        // downgrade is logged — never silently rebased on a tag.
        match self.inner.inspect_image(image).await {
            Ok(inspect) => {
                let digests = inspect.repo_digests.unwrap_or_default();
                let pinned = pin_from_repo_digests(image, &digests);
                if pinned != image {
                    Ok(pinned)
                } else {
                    warn!(
                        image,
                        repo_digests = digests.len(),
                        "pull_image: no digest available; pinning is off for this release"
                    );
                    Ok(image.to_string())
                }
            }
            Err(e) => {
                warn!(
                    image,
                    error = %e,
                    "pull_image: image inspect failed; pinning is off for this release"
                );
                Ok(image.to_string())
            }
        }
    }

    #[instrument(skip(self, spec))]
    async fn create_container(&self, spec: ContainerSpec) -> Result<String, AppError> {
        let opts: CreateContainerOptions<String> = CreateContainerOptions {
            name: spec.name.clone(),
            platform: None,
        };
        // The container's port (`spec.port`) is what the app listens
        // on *inside* the container. The host port it is published on
        // is a separate question:
        //
        //   - `spec.host_port == Some(p)` pins it to exactly `p`.
        //   - `spec.host_port == None` lets the daemon pick an
        //     ephemeral loopback port.
        //
        // The second case is the default, and it is what makes
        // blue-green possible: the new version binds a *different*
        // host port than the version still serving, so both run at
        // once and the proxy shifts traffic only after the new one
        // passes its health check. The pre-0.2 behaviour — always
        // pin to `spec.port` — meant a second deploy of the same app
        // failed with "port is already allocated".
        let (port_key, host_binding) = port_binding(&spec);
        let port_bindings: bollard::models::PortMap =
            [(port_key.clone(), Some(vec![host_binding]))]
                .into_iter()
                .collect();

        let network_name = if let Some(app_id) = spec.app_id {
            let policy = spec
                .isolation
                .as_ref()
                .map(|i| &i.network)
                .unwrap_or(&sovereign_core::domain::NetworkPolicy::Isolated);
            network::ensure_app_network(&self.inner, app_id, policy).await?
        } else {
            "bridge".to_string()
        };

        let mut host_config = HostConfig {
            port_bindings: Some(port_bindings),
            network_mode: Some(network_name),
            cap_drop: Some(vec!["ALL".to_string()]),
            security_opt: Some(vec!["no-new-privileges".to_string()]),
            ..Default::default()
        };

        if spec.port < 1024 {
            host_config.cap_add = Some(vec!["NET_BIND_SERVICE".to_string()]);
        }

        let mut binds = Vec::new();
        for m in &spec.mounts {
            let mode = if m.read_only { "ro" } else { "rw" };
            binds.push(format!("{}:{}:{}", m.source, m.target, mode));
        }

        if let Some(ref iso) = spec.isolation {
            for m in &iso.mounts {
                let mode = if m.read_only { "ro" } else { "rw" };
                let b = format!("{}:{}:{}", m.source, m.target, mode);
                if !binds.contains(&b) {
                    binds.push(b);
                }
            }

            if let Some(ref mem) = iso.memory_max {
                let bytes = mem.as_bytes() as i64;
                host_config.memory = Some(bytes);
                host_config.memory_swap = Some(bytes); // swap equal to memory disables swap escapes
            }

            if let Some(ref cpu) = iso.cpu_quota {
                host_config.nano_cpus = Some(cpu.as_nanos());
            }

            if let Some(pids) = iso.pids_max {
                host_config.pids_limit = Some(pids as i64);
            }

            if iso.read_only_root {
                host_config.readonly_rootfs = Some(true);
                let mut tmpfs = std::collections::HashMap::new();
                tmpfs.insert("/tmp".to_string(), "rw,noexec,nosuid,size=65536k".to_string());
                host_config.tmpfs = Some(tmpfs);
            }

            apply_userns_mode(&mut host_config, iso.userns)?;
        }

        if !binds.is_empty() {
            host_config.binds = Some(binds);
        }
        let env: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        // `ExposedPorts` is `Option<HashMap<T, HashMap<(), ()>>>`.
        let mut exposed: std::collections::HashMap<String, std::collections::HashMap<(), ()>> =
            std::collections::HashMap::new();
        exposed.insert(port_key, std::collections::HashMap::new());
        let config: Config<String> = Config {
            image: Some(spec.image.clone()),
            env: Some(env),
            exposed_ports: Some(exposed),
            host_config: Some(host_config),
            labels: if spec.labels.is_empty() { None } else { Some(spec.labels.clone().into_iter().collect()) },
            ..Default::default()
        };
        let resp = self
            .inner
            .create_container(Some(opts), config)
            .await
            .map_err(|e| AppError::Upstream(format!("create_container: {e}")))?;
        Ok(resp.id)
    }

    #[instrument(skip(self))]
    async fn start_container(&self, id: &str) -> Result<(), AppError> {
        self.inner
            .start_container::<String>(id, None)
            .await
            .map_err(|e| AppError::Upstream(format!("start_container({id}): {e}")))?;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn stop_container(&self, id: &str, timeout: Duration) -> Result<(), AppError> {
        let opts = StopContainerOptions {
            // bollard treats `t` as the SIGTERM grace in seconds.
            t: timeout.as_secs() as i64,
        };
        self.inner
            .stop_container(id, Some(opts))
            .await
            .map_err(|e| AppError::Upstream(format!("stop_container({id}): {e}")))?;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn remove_container(&self, id: &str) -> Result<(), AppError> {
        let opts = RemoveContainerOptions {
            force: true,
            ..Default::default()
        };
        self.inner
            .remove_container(id, Some(opts))
            .await
            .map_err(|e| AppError::Upstream(format!("remove_container({id}): {e}")))?;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn healthcheck(
        &self,
        id: &str,
        port: u16,
        path: &str,
        timeout: Duration,
    ) -> Result<HealthResult, AppError> {
        // Resolve the container's IP via inspect. V0 assumes the
        // default bridge network; the F6 proxy adapter will route
        // by container name once Caddy is wired in.
        let inspect = self
            .inner
            .inspect_container(id, None)
            .await
            .map_err(|e| AppError::Upstream(format!("inspect_container({id}): {e}")))?;
        let ip = inspect
            .network_settings
            .as_ref()
            .and_then(|ns| ns.networks.as_ref())
            .and_then(|nets| {
                nets.iter()
                    .find(|(name, ep)| name.as_str() != "bridge" && ep.ip_address.as_ref().is_some_and(|s| !s.is_empty()))
                    .map(|(_, ep)| ep)
                    .or_else(|| nets.get("bridge"))
                    .and_then(|ep| ep.ip_address.clone())
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::Upstream(format!("no IP for container {id} on any network"))
            })?;
        let probe_timeout = timeout / 3; // 3 retries
        let r = sovereign_core::use_cases::health::probe_http(&ip, port, path, probe_timeout).await;
        Ok(r)
    }

    #[instrument(skip(self))]
    async fn inspect_container(
        &self,
        name: &str,
    ) -> Result<Option<ContainerObservation>, AppError> {
        if name.is_empty()
            || name.len() > 128
            || name.starts_with('/')
            || name.bytes().any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        {
            return Err(AppError::validation(
                "container name is not a canonical runtime name",
            ));
        }

        let inspect = match self.inner.inspect_container(name, None).await {
            Ok(inspect) => inspect,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            }) => return Ok(None),
            Err(error) => {
                return Err(AppError::Upstream(format!(
                    "inspect_container({name}): {error}"
                )))
            }
        };

        let id = inspect
            .id
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AppError::Upstream("runtime inspection omitted container ID".into())
            })?;
        let raw_name = inspect.name.as_deref().unwrap_or("");
        let observed_name = raw_name.strip_prefix('/').unwrap_or(raw_name);
        if observed_name != name {
            return Err(AppError::Upstream(
                "runtime returned a different container name than requested".into(),
            ));
        }

        let config = inspect.config.as_ref();
        let image = config
            .and_then(|value| value.image.clone())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AppError::Upstream("runtime inspection omitted configured image reference".into())
            })?;
        let labels = config
            .and_then(|value| value.labels.clone())
            .unwrap_or_default()
            .into_iter()
            .collect();
        let state_name = inspect
            .state
            .as_ref()
            .and_then(|value| value.status.as_ref())
            .map(|status| format!("{status:?}"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let state = match state_name.as_str() {
            "created" => ContainerLifecycleState::Created,
            "running" => ContainerLifecycleState::Running,
            "paused" => ContainerLifecycleState::Paused,
            "restarting" => ContainerLifecycleState::Restarting,
            "removing" => ContainerLifecycleState::Removing,
            "exited" => ContainerLifecycleState::Exited,
            "dead" => ContainerLifecycleState::Dead,
            _ => ContainerLifecycleState::Unknown,
        };

        let mut host_port_bindings = std::collections::BTreeMap::new();
        if let Some(ports) = inspect
            .network_settings
            .as_ref()
            .and_then(|settings| settings.ports.as_ref())
        {
            for (container_port_key, bindings) in ports {
                let Some((port_text, protocol)) = container_port_key.split_once('/') else {
                    continue;
                };
                if protocol != "tcp" {
                    continue;
                }
                let Ok(container_port) = port_text.parse::<u16>() else {
                    continue;
                };
                let Some(bindings) = bindings.as_ref() else {
                    continue;
                };
                let observed_bindings = bindings
                    .iter()
                    .filter_map(|binding| {
                        let host_port = binding
                            .host_port
                            .as_deref()
                            .and_then(|value| value.parse::<u16>().ok())
                            .filter(|port| *port > 0)?;
                        Some(HostPortBinding {
                            // Keep the daemon's exact address. Missing/blank is
                            // not silently normalized to loopback.
                            host_ip: binding.host_ip.clone().unwrap_or_default(),
                            host_port,
                        })
                    })
                    .collect::<Vec<_>>();
                if !observed_bindings.is_empty() {
                    host_port_bindings.insert(container_port, observed_bindings);
                }
            }
        }

        Ok(Some(ContainerObservation {
            id,
            name: observed_name.to_string(),
            image,
            state,
            restart_count: inspect.restart_count.unwrap_or(0).max(0) as u32,
            host_port_bindings,
            labels,
        }))
    }

    #[instrument(skip(self))]
    async fn describe_service(&self, id: &str) -> Result<ServiceState, AppError> {
        // Liveness comes from the daemon's own bookkeeping, never from a
        // probe: ask `inspect` what the container *is* doing before
        // deciding whether it is worth probing what it *serves*.
        let inspect = self
            .inner
            .inspect_container(id, None)
            .await
            .map_err(|e| AppError::Upstream(format!("inspect_container({id}): {e}")))?;
        let state = inspect.state.as_ref();
        let running = state.and_then(|s| s.running).unwrap_or_else(|| {
            matches!(
                state.and_then(|s| s.status.as_ref()),
                Some(ContainerStateStatusEnum::RUNNING)
            )
        });
        Ok(ServiceState {
            running,
            started_at: state
                .and_then(|s| s.started_at.as_deref())
                .and_then(parse_docker_timestamp),
            restart_count: inspect.restart_count.unwrap_or(0).max(0) as u32,
            // Docker has no notion of an application health path — an
            // image `HEALTHCHECK` is a shell command, not a URL. The
            // path is the app's registration's business, so report that
            // the runtime genuinely does not declare one.
            health_path: None,
        })
    }

    #[instrument(skip(self))]
    async fn container_host_port(&self, id: &str, container_port: u16) -> Result<u16, AppError> {
        // Ask the daemon where it actually published the port. When
        // `ContainerSpec::host_port` is `None` the daemon picked an
        // ephemeral port, so this is the only way to learn it.
        let inspect = self
            .inner
            .inspect_container(id, None)
            .await
            .map_err(|e| AppError::Upstream(format!("inspect_container({id}): {e}")))?;
        host_port_from_inspect(&inspect, container_port).ok_or_else(|| {
            AppError::Upstream(format!(
                "container {id} does not publish {container_port}/tcp on the host; \
                 the daemon reported no host binding"
            ))
        })
    }

    #[instrument(skip(self))]
    async fn logs(
        &self,
        id: &str,
        opts: &sovereign_core::ports::LogOptions,
    ) -> Result<sovereign_core::ports::LogStream, AppError> {
        let tail_str = if opts.tail > 10_000 {
            "10000".to_string()
        } else {
            opts.tail.to_string()
        };
        let docker_opts = bollard::container::LogsOptions::<String> {
            stdout: true,
            stderr: true,
            tail: tail_str,
            follow: opts.follow,
            timestamps: true,
            since: opts.since.unwrap_or(0),
            ..Default::default()
        };
        let stream = self.inner.logs(id, Some(docker_opts));
        // Docker frames are byte chunks, not line boundaries. Keep independent
        // stdout/stderr buffers so a secret split across frames is reassembled
        // before the core redactor sees the line. The pending line is bounded.
        let mapped = futures::stream::unfold(
            (stream, Vec::new(), Vec::new(), VecDeque::new(), false),
            |(mut stream, mut stdout, mut stderr, mut ready, mut ended)| async move {
                loop {
                    if let Some(line) = ready.pop_front() {
                        return Some((Ok(line), (stream, stdout, stderr, ready, ended)));
                    }
                    if ended {
                        return None;
                    }

                    match stream.next().await {
                        Some(Ok(output)) => {
                            let (source, bytes) = match output {
                                bollard::container::LogOutput::StdOut { message } =>
                                    (sovereign_core::ports::Stream::Stdout, message),
                                bollard::container::LogOutput::StdErr { message } =>
                                    (sovereign_core::ports::Stream::Stderr, message),
                                bollard::container::LogOutput::Console { message } =>
                                    (sovereign_core::ports::Stream::Stdout, message),
                                _ => continue,
                            };
                            let buffer = match source {
                                sovereign_core::ports::Stream::Stdout => &mut stdout,
                                sovereign_core::ports::Stream::Stderr => &mut stderr,
                            };
                            match append_docker_log_frame(buffer, &bytes, source) {
                                Ok(lines) => ready.extend(lines),
                                Err(error) => {
                                    ended = true;
                                    return Some((Err(error), (stream, stdout, stderr, ready, ended)));
                                }
                            }
                        }
                        Some(Err(error)) => {
                            ended = true;
                            return Some((
                                Err(AppError::Upstream(format!("log stream: {error}"))),
                                (stream, stdout, stderr, ready, ended),
                            ));
                        }
                        None => {
                            match finish_docker_log_buffer(&mut stdout, sovereign_core::ports::Stream::Stdout) {
                                Ok(Some(line)) => ready.push_back(line),
                                Ok(None) => {}
                                Err(error) => {
                                    ended = true;
                                    return Some((Err(error), (stream, stdout, stderr, ready, ended)));
                                }
                            }
                            match finish_docker_log_buffer(&mut stderr, sovereign_core::ports::Stream::Stderr) {
                                Ok(Some(line)) => ready.push_back(line),
                                Ok(None) => {}
                                Err(error) => {
                                    ended = true;
                                    return Some((Err(error), (stream, stdout, stderr, ready, ended)));
                                }
                            }
                            ended = true;
                        }
                    }
                }
            },
        );
        Ok(Box::pin(mapped))
    }

    #[instrument(skip(self))]
    async fn exec(
        &self,
        id: &str,
        argv: &[String],
        opts: &sovereign_core::ports::ExecOptions,
    ) -> Result<sovereign_core::ports::ExecResult, AppError> {
        let timeout_dur = opts.timeout.min(Duration::from_secs(300));
        let create_opts = bollard::exec::CreateExecOptions {
            cmd: Some(build_isolated_exec_argv(argv, timeout_dur)),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            tty: Some(false),
            env: Some(vec![]),
            ..Default::default()
        };
        let exec_inst = self
            .inner
            .create_exec(id, create_opts)
            .await
            .map_err(|e| AppError::Upstream(format!("create_exec: {e}")))?;

        let start_res = self
            .inner
            .start_exec(&exec_inst.id, None)
            .await
            .map_err(|e| AppError::Upstream(format!("start_exec: {e}")))?;

        let start_time = std::time::Instant::now();
        let max_output = opts.max_output.min(256 * 1024);

        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        let mut stdout_truncated = false;
        let mut stderr_truncated = false;

        let read_future = async {
            if let bollard::exec::StartExecResults::Attached { mut output, .. } = start_res {
                while let Some(msg_res) = output.next().await {
                    match msg_res {
                        Ok(bollard::container::LogOutput::StdOut { message }) => {
                            stdout_truncated |= append_bounded_bytes(&mut stdout_bytes, &message, max_output);
                        }
                        Ok(bollard::container::LogOutput::StdErr { message }) => {
                            stderr_truncated |= append_bounded_bytes(&mut stderr_bytes, &message, max_output);
                        }
                        Ok(_) => {}
                        Err(e) => return Err(AppError::Upstream(format!("exec output: {e}"))),
                    }
                }
            }
            Ok::<(), AppError>(())
        };

        // The in-container supervisor owns TERM/KILL. Give its one-second
        // escalation grace time to finish before treating a stalled attach as
        // an unknown result.
        let attach_deadline = timeout_dur.saturating_add(Duration::from_secs(3));
        match tokio::time::timeout(attach_deadline, read_future).await {
            Err(_) => {
                return Err(AppError::Upstream(format!(
                    "exec supervisor did not close the stream within {}s after its command deadline",
                    attach_deadline.as_secs()
                )));
            }
            Ok(Err(error)) => return Err(error),
            Ok(Ok(())) => {}
        }

        let duration_ms = start_time.elapsed().as_millis() as u64;

        let inspect = self
            .inner
            .inspect_exec(&exec_inst.id)
            .await
            .map_err(|e| AppError::Upstream(format!("inspect_exec: {e}")))?;

        let exit_code = inspect.exit_code.unwrap_or(0) as i32;
        // GNU/coreutils timeout reserves 124 for its timeout path. It has
        // already signalled the command process group and escalated to KILL
        // after the configured grace; never return partial command output.
        if exit_code == 124 {
            return Err(AppError::Upstream(format!(
                "exec timed out after {}s; supervised process group was terminated",
                timeout_dur.as_secs()
            )));
        }

        // Decode only after all Docker frames have been concatenated. This
        // preserves valid multi-byte secret sequences that straddle frame
        // boundaries so the core redactor can still match them.
        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

        Ok(sovereign_core::ports::ExecResult {
            exit_code,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            duration_ms,
        })
    }

    #[instrument(skip(self))]
    async fn image_digest(&self, image: &str) -> Result<Option<String>, AppError> {
        match self.inner.inspect_image(image).await {
            Ok(inspect) => {
                if let Some(digests) = inspect.repo_digests {
                    for d in digests {
                        if let Some((_, hash)) = d.split_once("@sha256:") {
                            return Ok(Some(hash.to_string()));
                        }
                    }
                }
                if let Some(id) = inspect.id {
                    if let Some(hash) = id.strip_prefix("sha256:") {
                        return Ok(Some(hash.to_string()));
                    }
                }
                Ok(None)
            }
            Err(_) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::ports::ContainerSpec;

    #[test]
    fn explicit_host_user_namespace_is_applied() {
        let mut host_config = HostConfig::default();
        apply_userns_mode(&mut host_config, sovereign_core::domain::UsernsMode::Host).unwrap();
        assert_eq!(host_config.userns_mode.as_deref(), Some("host"));
    }

    #[test]
    fn remap_request_is_rejected_instead_of_silently_ignored() {
        let mut host_config = HostConfig::default();
        let error = apply_userns_mode(
            &mut host_config,
            sovereign_core::domain::UsernsMode::Remap,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cannot verify a per-container user namespace remap"));
        assert!(host_config.userns_mode.is_none());
    }

    fn spec(port: u16, host_port: Option<u16>) -> ContainerSpec {
        ContainerSpec {
            image: "nginx:alpine".into(),
            name: "sovereign-app-dep".into(),
            port,
            host_port,
            env: Vec::new(),
            mounts: Vec::new(),
            isolation: None,
            app_id: None,
            labels: std::collections::BTreeMap::new(),
        }
    }

    /// A digest entry whose repo matches the requested ref wins.
    /// Entries are `"<registry-host>/<path>@sha256:…"`, and the request
    /// my be a bare name, a namespaced path, or `host:port/path`.
    #[test]
    fn pinning_prefers_the_matching_repo() {
        let digests = vec![
            "ghcr.io/other/app@sha256:aaaa".to_string(),
            "ghcr.io/you/app@sha256:bbbb".to_string(),
            "nginx@sha256:cccc".to_string(),
        ];
        assert_eq!(
            pin_from_repo_digests("ghcr.io/you/app:v1.2.3", &digests),
            "ghcr.io/you/app@sha256:bbbb"
        );
        assert_eq!(
            pin_from_repo_digests("nginx:alpine", &digests),
            "nginx@sha256:cccc"
        );
    }

    /// `host:port/path` refs search by the *last* path segment, which
    /// survives registry-host port suffixes.
    #[test]
    fn pinning_handles_the_registry_port() {
        let digests = vec!["registry.local:5000/team/api@sha256:dddd".to_string()];
        assert_eq!(
            pin_from_repo_digests("registry.local:5000/team/api:latest", &digests),
            "registry.local:5000/team/api@sha256:dddd"
        );
    }

    /// No digests at all (locally built, cache-only): the input ref is
    /// returned untouched — the deploy use case records it as-is so
    /// rollback restarts exactly what it can reproduce.
    #[test]
    fn pinning_without_digests_is_a_noop() {
        assert_eq!(pin_from_repo_digests("nginx:alpine", &[]), "nginx:alpine");
    }

    /// Unrelated digests: first entry wins rather than fabricating a
    /// repo that never existed (the adapter logs the ambiguity).
    #[test]
    fn pinning_falls_back_to_the_first_digest() {
        let digests = vec!["ghcr.io/other/app@sha256:eeee".to_string()];
        assert_eq!(
            pin_from_repo_digests("nginx:alpine", &digests),
            "ghcr.io/other/app@sha256:eeee"
        );
    }

    /// The container port is published under the `<port>/tcp` key.
    #[test]
    fn port_binding_uses_the_container_port_key() {
        let (key, _) = port_binding(&spec(8000, None));
        assert_eq!(key, "8000/tcp");
    }

    /// The binding is loopback-only: the container is reachable from
    /// the host's loopback and the reverse proxy is what exposes it.
    #[test]
    fn port_binding_is_loopback_only() {
        let (_, binding) = port_binding(&spec(8000, None));
        assert_eq!(binding.host_ip.as_deref(), Some("127.0.0.1"));
    }

    /// `host_port: None` leaves the host port unset, which is how the
    /// daemon is told to pick an ephemeral port.
    ///
    /// This is the behaviour that makes blue-green possible: two
    /// versions of the same app must be able to run at once, so they
    /// cannot share a host port. Pinning every container to the same
    /// port meant the second deploy failed with "port is already
    /// allocated".
    #[test]
    fn port_binding_leaves_the_host_port_unset_by_default() {
        let (_, binding) = port_binding(&spec(8000, None));
        assert_eq!(
            binding.host_port, None,
            "the daemon must pick the host port, not the app's container port"
        );
    }

    /// An explicit `host_port` is honoured.
    #[test]
    fn port_binding_honours_an_explicit_host_port() {
        let (_, binding) = port_binding(&spec(8000, Some(49152)));
        assert_eq!(binding.host_port.as_deref(), Some("49152"));
    }

    /// The container port and the host port are different numbers.
    /// Pinning the host port to the container port is the bug that
    /// made a second deploy of the same app impossible.
    #[test]
    fn the_host_port_is_not_the_container_port() {
        let (_, binding) = port_binding(&spec(8000, None));
        assert_ne!(
            binding.host_port.as_deref(),
            Some("8000"),
            "the host port must not default to the container port"
        );
    }

    /// A minimal inspect response with a published port.
    ///
    /// The network-settings type is generated by bollard from the
    /// Docker API spec, so it is not named here: the field is
    /// populated through inference instead.
    fn inspect_with_port(key: &str, host_port: &str) -> bollard::models::ContainerInspectResponse {
        use bollard::models::PortBinding;
        use std::collections::HashMap;

        let mut ports: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
        ports.insert(
            key.to_string(),
            Some(vec![PortBinding {
                host_ip: Some("127.0.0.1".into()),
                host_port: Some(host_port.to_string()),
            }]),
        );

        let mut inspect = bollard::models::ContainerInspectResponse::default();
        let mut ns = inspect.network_settings.take().unwrap_or_default();
        ns.ports = Some(ports);
        inspect.network_settings = Some(ns);
        inspect
    }

    /// The host port is read back from the daemon's inspect response.
    #[test]
    fn host_port_is_read_from_the_inspect_response() {
        let inspect = inspect_with_port("8000/tcp", "49153");
        assert_eq!(host_port_from_inspect(&inspect, 8000), Some(49153));
    }

    /// A different container port must not pick up another port's
    /// binding — the lookup is by the exact `<port>/tcp` key.
    #[test]
    fn host_port_lookup_is_by_the_exact_port() {
        let inspect = inspect_with_port("8000/tcp", "49153");
        assert_eq!(
            host_port_from_inspect(&inspect, 8080),
            None,
            "an unpublished port must not resolve to another port's binding"
        );
    }

    /// No binding at all means `None`, not a guess. The caller turns
    /// that into an error — routing traffic at the wrong port is
    /// worse than a loud failure.
    #[test]
    fn a_missing_binding_resolves_to_none() {
        let inspect = inspect_with_port("8000/tcp", "49153");
        assert_eq!(host_port_from_inspect(&inspect, 9999), None);

        let empty = bollard::models::ContainerInspectResponse::default();
        assert_eq!(host_port_from_inspect(&empty, 8000), None);
    }

    /// A daemon that reports a port the host cannot use must not be
    /// trusted with a number we would then route traffic to.
    #[test]
    fn an_unparseable_host_port_resolves_to_none() {
        let inspect = inspect_with_port("8000/tcp", "not-a-port");
        assert_eq!(host_port_from_inspect(&inspect, 8000), None);
    }

    /// `State.StartedAt` carries Docker's "never started" placeholder as
    /// a real timestamp at the zero instant. Reading it as an instant
    /// would report a container that has not begun as billions of seconds
    /// old; the honest answer is that the daemon said nothing.
    #[test]
    fn the_zero_start_time_is_none_not_an_instant() {
        assert_eq!(parse_docker_timestamp("0001-01-01T00:00:00Z"), None);
        assert_eq!(
            parse_docker_timestamp("0001-01-01T00:00:00.123456789Z"),
            None
        );
        assert_eq!(parse_docker_timestamp(""), None);
        assert_eq!(parse_docker_timestamp("not a time"), None);
        assert!(
            parse_docker_timestamp("2026-01-01T12:00:00.123456789Z").is_some(),
            "a real start instant must survive the nanosecond field"
        );
    }

    #[test]
    fn docker_log_lines_are_reassembled_before_redaction() {
        let mut buffer = Vec::new();
        let first = append_docker_log_frame(
            &mut buffer,
            b"token=secret-",
            sovereign_core::ports::Stream::Stdout,
        ).unwrap();
        assert!(first.is_empty());
        let second = append_docker_log_frame(
            &mut buffer,
            b"value\n",
            sovereign_core::ports::Stream::Stdout,
        ).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].line, "token=secret-value");
    }

    #[test]
    fn exec_argv_clears_container_environment_and_never_uses_a_shell() {
        let argv = vec!["printenv".to_string(), "API_SECRET".to_string()];
        let wrapped = build_isolated_exec_argv(&argv, Duration::from_secs(30));
        assert_eq!(wrapped[0], EXEC_ENV_BINARY);
        assert_eq!(wrapped[1], "-i");
        assert_eq!(wrapped[2], format!("PATH={EXEC_SAFE_PATH}"));
        assert_eq!(wrapped[6], EXEC_TIMEOUT_BINARY);
        assert_eq!(wrapped[7], "--signal=TERM");
        assert_eq!(wrapped[8], "--kill-after=1s");
        assert_eq!(wrapped[9], "30s");
        assert_eq!(wrapped[10], "printenv");
        assert_eq!(wrapped[11], "API_SECRET");
        assert!(!wrapped.iter().any(|value| value == "sh" || value == "-c"));
    }

    #[test]
    fn bounded_output_caps_raw_bytes_and_reports_truncation() {
        let mut output = Vec::new();
        assert!(append_bounded_bytes(&mut output, "a界z".as_bytes(), 2));
        assert_eq!(output, b"a\xe7");
        let mut exact = Vec::new();
        assert!(!append_bounded_bytes(&mut exact, b"safe", 4));
        assert_eq!(exact, b"safe");
    }

}
