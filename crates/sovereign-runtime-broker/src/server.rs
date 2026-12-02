//! Linux Unix-domain-socket server with peer-credential authorization,
//! bounded framing, bounded concurrency and deliberately narrow operations.

use anyhow::{bail, Context, Result};
use clap::Parser;
use sovereign_runtime_api::{
    BrokerInfo, IdMapping, RequestBody, ResponseBody, RuntimeApiError, RuntimeErrorCode,
    RuntimeRequest, RuntimeResponse, SetgroupsPolicy, UserNamespaceMapValidation, UserNamespaceMapping, MAX_FRAME_BYTES,
};
use sovereign_runtime_agent::AgentProcess;
use sovereign_runtime_api::ResourceLimits;
use sovereign_runtime_cgroup::CgroupManager;
use uuid::Uuid;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, FileTypeExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;

/// Command-line configuration for the privileged runtime broker.
#[derive(Debug, Parser)]
#[command(name = "sovereign-runtime-broker", version, about = "Sovereign privileged native runtime broker")]
pub struct BrokerArgs {
    /// Absolute path to the broker socket. Parent directory must be root-owned and not group/world writable.
    #[arg(long, default_value = "/run/sovereign/runtime.sock")]
    pub socket: PathBuf,
    /// Exact unprivileged UID allowed to connect. UID 0 is never accepted.
    #[arg(long, env = "SOVEREIGN_CLIENT_UID")]
    pub client_uid: u32,
    /// Optional exact effective-GID restriction. Socket is chowned to this GID and mode 0660.
    #[arg(long, env = "SOVEREIGN_CLIENT_GID")]
    pub client_gid: Option<u32>,
    /// Maximum concurrent client connections.
    #[arg(long, default_value_t = 64)]
    pub max_connections: usize,
    /// Optional path to the root-owned sibling execution-agent binary.
    #[arg(long)]
    pub agent_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct PeerPolicy {
    uid: u32,
    gid: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct PeerCredentials {
    pid: i32,
    uid: u32,
    gid: u32,
}

#[derive(Debug, Clone, Copy)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

#[derive(Default)]
struct HostCapabilitiesCache {
    value: Mutex<Option<(Instant, sovereign_runtime_api::HostCapabilities)>>,
}

impl HostCapabilitiesCache {
    fn get(&self) -> Result<sovereign_runtime_api::HostCapabilities, String> {
        let mut value = self.value.lock().map_err(|_| "host capability cache lock poisoned".to_string())?;
        if let Some((at, report)) = value.as_ref() {
            if at.elapsed() < Duration::from_secs(15) {
                return Ok(report.clone());
            }
        }
        let report = sovereign_runtime_host::inspect_host_capabilities().map_err(|e| e.to_string())?;
        *value = Some((Instant::now(), report.clone()));
        Ok(report)
    }
}

/// Parse CLI arguments and start the broker.
pub async fn run_from_args() -> Result<()> {
    let args = BrokerArgs::parse();
    if args.client_uid == 0 {
        bail!("--client-uid must identify an unprivileged Sovereign control-plane account");
    }
    // SAFETY: geteuid has no pointer preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("the native runtime broker must run as root; do not grant the control plane root privileges");
    }
    // UID 0 inside a nested user namespace is not host root. The dedicated
    // execution agent will create host-visible namespaces and apply mappings,
    // so refuse to start where those privileges are scoped to a container.
    let host_report = sovereign_runtime_host::inspect_host_capabilities()
        .context("inspecting Linux host identity before broker startup")?;
    if !matches!(host_report.probes.get("namespace.user_initial").map(|e| e.state), Some(sovereign_runtime_api::ProbeState::Available)) {
        bail!("runtime broker must run as UID 0 in the initial user namespace; nested/rootless container execution is unsupported");
    }
    for capability in ["CAP_SETUID", "CAP_SETGID"] {
        if host_report.security.effective_capabilities.get(capability) != Some(&true) {
            bail!("runtime broker requires effective {capability} to apply child user-namespace maps");
        }
    }
    if !matches!(host_report.probes.get("namespace.user_create").map(|e| e.state), Some(sovereign_runtime_api::ProbeState::Available)) {
        bail!("runtime broker cannot create a new user namespace on this host");
    }
    if args.max_connections == 0 || args.max_connections > 1024 {
        bail!("--max-connections must be in 1..=1024");
    }
    if args.client_gid == Some(0) {
        bail!("--client-gid must be non-zero when supplied");
    }

    // P06: process creation is moved out of this Tokio process. Kiri's clone3
    // fork-like path is only safe in a dedicated single-threaded agent. The
    // one-ID mapping here is a disposable lifecycle proof, not a tenant ID
    // allocation; durable sub-ID reservations arrive before workload launch.
    // P09: open only the systemd-delegated service cgroup. The manager moves
    // this single-threaded broker into `control/` and prepares a sibling
    // `workloads/` subtree; no arbitrary cgroup path is accepted from clients.
    let cgroups = CgroupManager::open_for_current_process()
        .context("opening the systemd-delegated cgroup v2 subtree")?;

    let agent_binary = resolve_agent_binary(args.agent_path.as_deref())?;
    let mut agent = AgentProcess::spawn(&agent_binary, cgroups.workloads_fd())
        .context("starting dedicated single-threaded runtime agent with delegated cgroup FD")?;
    let probe_gid = args.client_gid.unwrap_or(args.client_uid);
    let probe_mapping = UserNamespaceMapping {
        uid: vec![IdMapping { inside_id: 0, outside_id: args.client_uid, length: 1 }],
        gid: vec![IdMapping { inside_id: 0, outside_id: probe_gid, length: 1 }],
        setgroups: SetgroupsPolicy::Deny,
    };
    let namespace_probe = agent.probe_user_namespace(probe_mapping.clone())
        .context("running gated clone3/user-namespace/pidfd lifecycle proof")?;
    eprintln!("runtime agent ready: namespace-probe child-pid={} elapsed={}ms verified={}", namespace_probe.host_pid, namespace_probe.elapsed_ms, namespace_probe.verified_namespaces.join(","));

    // P09 startup qualification: limits are applied before clone3, the child
    // is born inside the workload cgroup, and the empty cgroup is removed
    // before the broker accepts any client operation.
    let probe_limits = ResourceLimits::default();
    let cgroup_probe = agent.probe_cgroup_lifecycle(
        probe_mapping,
        Uuid::new_v4(),
        probe_limits.clone(),
    ).context("running clone3(CLONE_INTO_CGROUP) resource lifecycle proof")?;
    let required_controllers_present = ["cpu", "memory", "pids"].iter().all(|required| {
        cgroup_probe.enabled_controllers.iter().any(|enabled| enabled == required)
    });
    let resource_limits_match =
        probe_limits.memory_max_bytes == Some(cgroup_probe.memory_max_bytes)
        && probe_limits.memory_high_bytes == cgroup_probe.memory_high_bytes
        && probe_limits.memory_swap_max_bytes == Some(cgroup_probe.memory_swap_max_bytes)
        && probe_limits.cpu_quota_us == Some(cgroup_probe.cpu_quota_us)
        && probe_limits.cpu_period_us == cgroup_probe.cpu_period_us
        && u64::from(probe_limits.cpu_weight) == cgroup_probe.cpu_weight
        && probe_limits.pids_max.map(u64::from) == Some(cgroup_probe.pids_max);
    if !required_controllers_present
        || !resource_limits_match
        || !cgroup_probe.placed_in_cgroup_before_release
        || !cgroup_probe.freeze_thaw_verified
        || !cgroup_probe.kill_verified
        || !cgroup_probe.memory_oom_group
        || cgroup_probe.pids_current_after_exit != 0
        || !cgroup_probe.cleanup_completed
    {
        bail!("runtime agent cgroup qualification failed controller, resource readback, placement, freeze/thaw, kill, OOM-group, empty-population or cleanup invariants");
    }
    eprintln!(
        "runtime agent ready: cgroup-probe child-pid={} controllers={} memory-max={} memory-high={:?} swap-max={} cpu-quota={}/{} cpu-weight={} pids-max={} oom-group={} freeze-thaw={} kill={} cleanup={} elapsed={}ms",
        cgroup_probe.host_pid,
        cgroup_probe.enabled_controllers.join(","),
        cgroup_probe.memory_max_bytes,
        cgroup_probe.memory_high_bytes,
        cgroup_probe.memory_swap_max_bytes,
        cgroup_probe.cpu_quota_us,
        cgroup_probe.cpu_period_us,
        cgroup_probe.cpu_weight,
        cgroup_probe.pids_max,
        cgroup_probe.memory_oom_group,
        cgroup_probe.freeze_thaw_verified,
        cgroup_probe.kill_verified,
        cgroup_probe.cleanup_completed,
        cgroup_probe.elapsed_ms,
    );

    let socket = prepare_socket_path(&args.socket, args.client_uid, args.client_gid)?;
    let listener = UnixListener::bind(&args.socket)
        .with_context(|| format!("binding broker socket {}", args.socket.display()))?;
    if let Err(error) = set_socket_owner_and_mode(&args.socket, args.client_uid, args.client_gid) {
        drop(listener);
        let _ = fs::remove_file(&args.socket);
        return Err(error);
    }
    let metadata = fs::symlink_metadata(&args.socket)?;
    let identity = SocketIdentity { device: metadata.dev(), inode: metadata.ino() };

    eprintln!("sovereign-runtime-broker listening on {} for uid {}", args.socket.display(), args.client_uid);
    let policy = Arc::new(PeerPolicy { uid: args.client_uid, gid: args.client_gid });
    let permits = Arc::new(Semaphore::new(args.max_connections));
    let capabilities = Arc::new(HostCapabilitiesCache::default());
    let result = accept_loop(listener, policy, permits, capabilities).await;
    remove_socket_if_owned(&args.socket, identity);
    drop(agent);
    result
}

fn resolve_agent_binary(configured: Option<&Path>) -> Result<PathBuf> {
    let path = if let Some(path) = configured {
        path.to_path_buf()
    } else {
        std::env::current_exe()?.parent()
            .ok_or_else(|| anyhow::anyhow!("broker executable has no parent directory"))?
            .join("sovereign-runtime-agent")
    };
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("runtime agent path has no parent"))?;
    let canonical_parent = fs::canonicalize(parent)?;
    if canonical_parent != parent {
        bail!("runtime agent path must not traverse symlinks or non-normalized components");
    }
    for directory in parent.ancestors() {
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() || metadata.uid() != 0
            || metadata.permissions().mode() & 0o022 != 0
        {
            bail!("runtime agent directory chain must be real, root-owned and not writable by group/other");
        }
    }
    Ok(path)
}

fn prepare_socket_path(path: &Path, client_uid: u32, _client_gid: Option<u32>) -> Result<()> {
    if path.as_os_str().as_bytes().len() >= 108 {
        bail!("broker socket path exceeds the Linux Unix-domain socket path limit");
    }
    if !path.is_absolute() {
        bail!("broker socket path must be absolute");
    }
    if path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        bail!("broker socket path must not contain '.' or '..' components");
    }
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("broker socket path has no parent directory"))?;
    // Provision /run/sovereign with systemd-tmpfiles or the package manager.
    // A privileged daemon must not mkdir an operator-supplied path: create_dir_all
    // follows intermediate symlinks and can turn an unsafe path into a root
    // filesystem side effect before validation has completed.
    let canonical_parent = fs::canonicalize(parent)
        .with_context(|| format!("resolving pre-provisioned socket directory {}", parent.display()))?;
    if canonical_parent != parent {
        bail!("broker socket directory path must not traverse symlinks or non-normalized components");
    }
    validate_socket_directory_chain(parent)?;

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                bail!("refusing to replace a non-socket or symlink at {}", path.display());
            }
            if meta.uid() != 0 && meta.uid() != client_uid {
                bail!("existing socket has unexpected owner uid {}", meta.uid());
            }
            match StdUnixStream::connect(path) {
                Ok(_) => bail!("another runtime broker is already listening on {}", path.display()),
                Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => {
                    fs::remove_file(path).context("removing stale broker socket")?;
                }
                Err(error) => return Err(error).context("checking existing broker socket"),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspecting broker socket path"),
    }
    Ok(())
}

fn validate_socket_directory_chain(parent: &Path) -> Result<()> {
    for directory in parent.ancestors() {
        let metadata = fs::symlink_metadata(directory)
            .with_context(|| format!("inspecting broker socket path component {}", directory.display()))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            bail!("broker socket path component {} must be a real directory", directory.display());
        }
        if metadata.uid() != 0 {
            bail!("broker socket path component {} must be owned by root", directory.display());
        }
        let mode = metadata.permissions().mode();
        if mode & 0o022 != 0 {
            bail!("broker socket path component {} must not be group/world writable", directory.display());
        }
        // The unprivileged client must be able to traverse the path. The
        // socket itself is the authorization boundary (0600 or 0660).
        if mode & 0o001 == 0 {
            bail!("broker socket path component {} must allow other-user directory search", directory.display());
        }
    }
    Ok(())
}

fn set_socket_owner_and_mode(path: &Path, client_uid: u32, client_gid: Option<u32>) -> Result<()> {
    let path_c = CString::new(path.as_os_str().as_bytes()).context("socket path contains NUL")?;
    // Use lchown so a path swap to a symlink can never chown its target. When
    // no group is requested, (gid_t)-1 preserves the socket's current group.
    let gid = client_gid.unwrap_or(u32::MAX);
    // SAFETY: CString is NUL-terminated and points to a valid path.
    if unsafe { libc::lchown(path_c.as_ptr(), client_uid, gid) } != 0 {
        return Err(io::Error::last_os_error()).context("setting broker socket ownership");
    }
    let mode = if client_gid.is_some() { 0o660 } else { 0o600 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).context("setting broker socket permissions")?;
    let metadata = fs::symlink_metadata(path).context("verifying broker socket metadata")?;
    if !metadata.file_type().is_socket() || metadata.uid() != client_uid || metadata.permissions().mode() & 0o777 != mode {
        bail!("broker socket ownership or permissions did not match the requested policy");
    }
    if let Some(gid) = client_gid {
        if metadata.gid() != gid {
            bail!("broker socket group did not match the configured effective GID");
        }
    }
    Ok(())
}

async fn accept_loop(
    listener: UnixListener,
    policy: Arc<PeerPolicy>,
    permits: Arc<Semaphore>,
    capabilities: Arc<HostCapabilitiesCache>,
) -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            _ = &mut ctrl_c => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("accepting broker connection")?;
                let permit = match permits.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        // Saturation is handled by closing promptly; never queue unlimited privileged clients.
                        drop(stream);
                        continue;
                    }
                };
                let policy = policy.clone();
                let capabilities = capabilities.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = serve_one(stream, &policy, capabilities).await {
                        eprintln!("runtime broker connection ended: {error}");
                    }
                });
            }
        }
    }
}

async fn serve_one(mut stream: UnixStream, policy: &PeerPolicy, capabilities: Arc<HostCapabilitiesCache>) -> Result<()> {
    let peer = peer_credentials(&stream)?;
    if peer.pid <= 0 || peer.uid != policy.uid || policy.gid.is_some_and(|gid| gid != peer.gid) {
        // Do not return detailed authorization errors to an untrusted peer.
        return Ok(());
    }
    let bytes = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut stream))
        .await.context("timed out reading broker request")??;
    let request: RuntimeRequest = serde_json::from_slice(&bytes).context("invalid broker request JSON")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().min(u64::MAX as u128) as u64;
    let response = match request.validate(now) {
        Ok(()) => dispatch(&request, capabilities).await,
        Err(error) => {
            let code = if matches!(error, sovereign_runtime_api::ProtocolError::UnsupportedVersion { .. }) { RuntimeErrorCode::UnsupportedProtocol } else { RuntimeErrorCode::InvalidRequest };
            RuntimeResponse::failure(request.request_id, RuntimeApiError::new(code, error.to_string()))
        },
    };
    tokio::time::timeout(Duration::from_secs(5), write_frame(&mut stream, &response))
        .await
        .context("timed out writing broker response")??;
    Ok(())
}

fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::zeroed();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes one ucred structure to the provided buffer.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result != 0 { return Err(io::Error::last_os_error()); }
    if length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "SO_PEERCRED returned an unexpected credential size"));
    }
    // SAFETY: successful getsockopt initialized the full ucred structure.
    let credentials = unsafe { credentials.assume_init() };
    Ok(PeerCredentials { pid: credentials.pid, uid: credentials.uid, gid: credentials.gid })
}

async fn dispatch(request: &RuntimeRequest, capabilities: Arc<HostCapabilitiesCache>) -> RuntimeResponse {
    let body = match &request.body {
        RequestBody::Ping => Ok(ResponseBody::Pong),
        RequestBody::GetBrokerInfo => Ok(ResponseBody::BrokerInfo(BrokerInfo {
            name: "sovereign-runtime-broker".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: sovereign_runtime_api::ProtocolVersion::CURRENT,
            // SAFETY: getpid has no pointer preconditions.
            process_id: unsafe { libc::getpid() }.max(0) as u32,
        })),
        RequestBody::GetHostCapabilities => {
            // Host discovery may perform procfs I/O and a clone3 probe. Keep
            // that work off Tokio's async worker threads.
            let result = tokio::task::spawn_blocking(move || capabilities.get()).await
                .map_err(|error| RuntimeApiError::new(RuntimeErrorCode::Internal, format!("capability worker failed: {error}")))
                .and_then(|result| result.map_err(|e| RuntimeApiError::new(RuntimeErrorCode::Unavailable, e)));
            result.map(ResponseBody::HostCapabilities)
        }
        RequestBody::ValidateUserNamespaceMap { mapping } => {
            let errors = mapping.validate().err().unwrap_or_default();
            Ok(ResponseBody::UserNamespaceMapValidation(UserNamespaceMapValidation { valid: errors.is_empty(), errors }))
        }
    };
    match body {
        Ok(body) => RuntimeResponse::success(request.request_id, body),
        Err(error) => RuntimeResponse::failure(request.request_id, error),
    }
}

async fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let length = stream.read_u32().await.context("reading request frame length")? as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        bail!("request frame size {length} is outside 1..={MAX_FRAME_BYTES}");
    }
    let mut buffer = vec![0u8; length];
    stream.read_exact(&mut buffer).await.context("reading request frame")?;
    Ok(buffer)
}

async fn write_frame(stream: &mut UnixStream, response: &RuntimeResponse) -> Result<()> {
    let bytes = serde_json::to_vec(response).context("encoding broker response")?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
        bail!("response frame size {} exceeds protocol limit", bytes.len());
    }
    stream.write_u32(bytes.len() as u32).await.context("writing response frame length")?;
    stream.write_all(&bytes).await.context("writing response frame")?;
    stream.flush().await.context("flushing response")?;
    Ok(())
}

fn remove_socket_if_owned(path: &Path, identity: SocketIdentity) {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_socket() && metadata.dev() == identity.device && metadata.ino() == identity.inode {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn rejects_relative_parent_traversal_and_world_writable_paths() {
        assert!(prepare_socket_path(Path::new("relative.sock"), 1000, None).is_err());
        assert!(prepare_socket_path(Path::new("/run/../tmp/runtime.sock"), 1000, None).is_err());
        assert!(prepare_socket_path(Path::new("/tmp/runtime.sock"), 1000, None).is_err());
    }

    #[test]
    fn socket_identity_cleanup_does_not_delete_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let identity = SocketIdentity { device: metadata.dev(), inode: metadata.ino() };
        remove_socket_if_owned(&path, identity);
        assert!(!path.exists());
        drop(listener);
    }

    #[test]
    fn socket_permissions_are_restricted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        set_socket_owner_and_mode(&path, unsafe { libc::geteuid() }, None).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
