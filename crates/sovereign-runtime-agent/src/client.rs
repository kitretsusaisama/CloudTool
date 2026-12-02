use crate::protocol::{request, AgentOperation, AgentRequest, AgentResponse, AgentResponseBody, CgroupLifecycleProbeReport, NamespaceProbeReport, WorkloadCgroupInspectionReport, AGENT_OPERATION_TIMEOUT_MS, AGENT_PROTOCOL_VERSION, MAX_AGENT_FRAME_BYTES};
use crate::{AGENT_CGROUP_FD, AGENT_IPC_FD};
use sovereign_runtime_api::{ResourceLimits, UserNamespaceMapping};
use sovereign_runtime_rootfs::MountNamespacePlan;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use thiserror::Error;

/// Failure starting or communicating with the dedicated execution agent.
#[derive(Debug, Error)]
pub enum AgentClientError {
    /// Agent executable is absent or fails trust checks.
    #[error("runtime agent executable is not trusted: {0}")]
    Executable(String),
    /// Agent process could not be started.
    #[error("cannot start runtime agent: {0}")]
    Spawn(#[source] io::Error),
    /// Agent IPC failed.
    #[error("runtime agent IPC failed: {0}")]
    Io(#[from] io::Error),
    /// Agent request or response encoding failed.
    #[error("runtime agent protocol encoding failed: {0}")]
    Json(#[from] serde_json::Error),
    /// Frame length did not meet the protocol bounds.
    #[error("runtime agent frame length {0} is invalid")]
    Frame(usize),
    /// Response version or request correlation did not match.
    #[error("runtime agent response version or correlation mismatch")]
    Correlation,
    /// Agent returned a typed operation error.
    #[error("runtime agent rejected operation [{code}]: {message}")]
    Remote {
        /// Stable remote error category.
        code: String,
        /// Safe diagnostic emitted by the agent.
        message: String,
    },
    /// Response variant did not match the requested operation.
    #[error("runtime agent returned an unexpected response variant")]
    UnexpectedResponse,
}

/// Client handle for the dedicated, single-threaded agent child process.
pub struct AgentProcess {
    stream: UnixStream,
    child: Child,
}

impl std::fmt::Debug for AgentProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentProcess").field("pid", &self.child.id()).finish_non_exhaustive()
    }
}

impl AgentProcess {
    /// Spawn a trusted sibling agent binary, transferring only the private IPC
    /// socket and broker-approved cgroup directory descriptors.
    pub fn spawn(binary: &Path, workloads_cgroup_fd: RawFd) -> Result<Self, AgentClientError> {
        let metadata = std::fs::symlink_metadata(binary)
            .map_err(|error| AgentClientError::Executable(format!("{}: {error}", binary.display())))?;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink()
            || metadata.uid() != 0 || metadata.permissions().mode() & 0o6022 != 0
            || metadata.permissions().mode() & 0o111 == 0
        {
            return Err(AgentClientError::Executable(format!(
                "{} must be a root-owned regular executable not writable by group/other",
                binary.display()
            )));
        }
        if workloads_cgroup_fd < 0 {
            return Err(AgentClientError::Executable("invalid delegated workloads cgroup descriptor".into()));
        }
        let (mut broker_stream, agent_stream) = UnixStream::pair()?;
        // Duplicate sources above the fixed child descriptor range. This
        // avoids dup2 aliasing if the parent happens to already hold fd 197/198.
        let inherited_cgroup = duplicate_cloexec(workloads_cgroup_fd)?;
        let inherited_ipc = duplicate_cloexec(agent_stream.as_raw_fd())?;
        let inherited_cgroup_fd = inherited_cgroup.as_raw_fd();
        let inherited_ipc_fd = inherited_ipc.as_raw_fd();
        let mut command = Command::new(binary);
        command
            .arg("--internal-cgroup-fd")
            .arg(AGENT_CGROUP_FD.to_string())
            .arg("--internal-ipc-fd")
            .arg(AGENT_IPC_FD.to_string())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // Only async-signal-safe fd operations are used between fork and exec.
        // The child endpoint is duplicated to a fixed descriptor; all other
        // broker descriptors remain CLOEXEC and are not inherited by the agent.
        unsafe {
            command.pre_exec(move || {
                if unsafe { libc::dup2(inherited_cgroup_fd, AGENT_CGROUP_FD) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                if unsafe { libc::dup2(inherited_ipc_fd, AGENT_IPC_FD) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                // dup2 clears FD_CLOEXEC on the target. Close temporary source
                // descriptors in the child; their OwnedFd wrappers close them
                // in the parent after spawn returns.
                unsafe { libc::close(inherited_cgroup_fd) };
                unsafe { libc::close(inherited_ipc_fd) };
                Ok(())
            });
        }
        broker_stream.set_read_timeout(Some(Duration::from_millis(AGENT_OPERATION_TIMEOUT_MS)))?;
        broker_stream.set_write_timeout(Some(Duration::from_millis(AGENT_OPERATION_TIMEOUT_MS)))?;
        let child = command.spawn().map_err(AgentClientError::Spawn)?;
        drop(agent_stream);
        drop(inherited_cgroup);
        drop(inherited_ipc);
        let mut process = Self { stream: broker_stream, child };
        match process.exchange(AgentOperation::Ping)? {
            AgentResponseBody::Pong { thread_count: 1 } => Ok(process),
            AgentResponseBody::Pong { thread_count } => Err(AgentClientError::Remote {
                code: "agent_not_single_threaded".into(),
                message: format!("agent started with {thread_count} threads"),
            }),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    /// Execute the controlled namespace lifecycle proof.
    pub fn probe_user_namespace(&mut self, mapping: UserNamespaceMapping) -> Result<NamespaceProbeReport, AgentClientError> {
        match self.exchange(AgentOperation::ProbeUserNamespace { mapping })? {
            AgentResponseBody::NamespaceProbe(report) => Ok(report),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    /// Mount and explicitly tear down one OCI rootfs in a disposable namespace.
    pub fn probe_mount_namespace(
        &mut self,
        mapping: UserNamespaceMapping,
        plan: MountNamespacePlan,
    ) -> Result<MountNamespaceProbeReport, AgentClientError> {
        match self.exchange(AgentOperation::ProbeMountNamespace { mapping, plan })? {
            AgentResponseBody::MountNamespaceProbe(report) => Ok(report),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    /// Verify cgroup v2 limit application, clone-time placement, and cleanup.
    pub fn probe_cgroup_lifecycle(
        &mut self,
        mapping: UserNamespaceMapping,
        workload_id: uuid::Uuid,
        limits: ResourceLimits,
    ) -> Result<CgroupLifecycleProbeReport, AgentClientError> {
        match self.exchange(AgentOperation::ProbeCgroupLifecycle { mapping, workload_id, limits })? {
            AgentResponseBody::CgroupLifecycleProbe(report) => Ok(report),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    /// Reopen and verify a persistent workload cgroup without launching or
    /// signaling any process. Device-specific I/O workloads are rejected until
    /// trusted volume-to-block-device resolution is passed to the agent.
    pub fn inspect_workload_cgroup(&mut self, workload_id: uuid::Uuid, limits: ResourceLimits) -> Result<WorkloadCgroupInspectionReport, AgentClientError> {
        match self.exchange(AgentOperation::InspectWorkloadCgroup { workload_id, limits })? {
            AgentResponseBody::WorkloadCgroupInspection(report) => Ok(report),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    /// Create or safely adopt the persistent cgroup under a durable launch permit.
    /// I/O-budget workloads fail closed until trusted block-device resolution is available.
    pub fn ensure_workload_cgroup(&mut self, workload_id: uuid::Uuid, limits: ResourceLimits) -> Result<WorkloadCgroupInspectionReport, AgentClientError> {
        match self.exchange(AgentOperation::EnsureWorkloadCgroup { workload_id, limits })? {
            AgentResponseBody::WorkloadCgroupInspection(report) => Ok(report),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    /// Stop every task in an exact adopted workload cgroup and verify populated=0.
    /// The caller must prove a current stop intent and fencing lease before calling.
    pub fn stop_workload_cgroup(&mut self, workload_id: uuid::Uuid, limits: ResourceLimits) -> Result<WorkloadCgroupInspectionReport, AgentClientError> {
        match self.exchange(AgentOperation::StopWorkloadCgroup { workload_id, limits })? {
            AgentResponseBody::WorkloadCgroupInspection(report) => Ok(report),
            _ => Err(AgentClientError::UnexpectedResponse),
        }
    }

    fn exchange(&mut self, operation: AgentOperation) -> Result<AgentResponseBody, AgentClientError> {
        let request = request(operation);
        let request_id = request.request_id;
        write_frame(&mut self.stream, &request)?;
        let response: AgentResponse = read_frame(&mut self.stream)?;
        if response.version != AGENT_PROTOCOL_VERSION || response.request_id != request_id {
            return Err(AgentClientError::Correlation);
        }
        response.result.map_err(|error| AgentClientError::Remote { code: error.code, message: error.message })
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        // Do not inherit the normal operation timeout during teardown: a dead
        // or wedged agent must not hold broker shutdown for the full 15 s.
        let _ = self.stream.set_write_timeout(Some(Duration::from_millis(100)));
        let request: AgentRequest = request(AgentOperation::Shutdown);
        let _ = write_frame(&mut self.stream, &request);
        for _ in 0..20 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        // SIGKILL is the fail-closed fallback. wait() reaps the child so a
        // normally killable agent cannot become a zombie after broker exit.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn duplicate_cloexec(fd: RawFd) -> Result<OwnedFd, AgentClientError> {
    // SAFETY: fcntl duplicates a valid descriptor into a new close-on-exec slot.
    let duplicated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 256) };
    if duplicated < 0 { return Err(AgentClientError::Spawn(io::Error::last_os_error())); }
    // SAFETY: successful F_DUPFD_CLOEXEC returns a new owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicated) })
}

fn write_frame(stream: &mut UnixStream, request: &AgentRequest) -> Result<(), AgentClientError> {
    let bytes = serde_json::to_vec(request)?;
    if bytes.is_empty() || bytes.len() > MAX_AGENT_FRAME_BYTES {
        return Err(AgentClientError::Frame(bytes.len()));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

fn read_frame<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> Result<T, AgentClientError> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_AGENT_FRAME_BYTES {
        return Err(AgentClientError::Frame(length));
    }
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
