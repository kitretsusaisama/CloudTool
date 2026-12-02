use crate::executor::{ensure_workload_cgroup, inspect_workload_cgroup, stop_workload_cgroup, probe_cgroup_lifecycle, probe_mount_namespace, probe_user_namespace};
use crate::protocol::{AgentError, AgentOperation, AgentRequest, AgentResponse, AgentResponseBody, AGENT_PROTOCOL_VERSION, MAX_AGENT_FRAME_BYTES};
use sovereign_runtime_cgroup::CgroupManager;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Run the blocking agent loop on an inherited Unix stream descriptor.
pub fn run_from_fds(ipc_fd: i32, cgroup_fd: i32) -> Result<(), String> {
    if ipc_fd < 0 || cgroup_fd < 0 || ipc_fd == cgroup_fd {
        return Err("invalid inherited IPC or cgroup descriptor".into());
    }
    // SAFETY: the broker transfers sole ownership of both descriptors across exec.
    let mut stream = unsafe { UnixStream::from_raw_fd(ipc_fd) };
    verify_root_broker_peer(&stream)?;
    // SAFETY: cgroup_fd is the broker-approved directory descriptor duplicated
    // across exec; callers cannot supply arbitrary host cgroup paths.
    let cgroups = CgroupManager::from_workloads_fd(unsafe { OwnedFd::from_raw_fd(cgroup_fd) })
        .map_err(|error| format!("validating delegated workload cgroup descriptor: {error}"))?;
    loop {
        let request: AgentRequest = match read_frame(&mut stream) {
            Ok(request) => request,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(format!("reading agent request: {error}")),
        };
        let shutdown = matches!(&request.operation, AgentOperation::Shutdown);
        let result = if request.request_id.is_nil() {
            Err(AgentError::new("invalid_request", "request id must not be nil"))
        } else if request.version != AGENT_PROTOCOL_VERSION {
            Err(AgentError::new("unsupported_protocol", format!("agent protocol {} is unsupported", request.version)))
        } else {
            match request.operation {
                AgentOperation::Ping => {
                    let thread_count = std::fs::read_dir("/proc/self/task").map_err(|e| AgentError::new("thread_inventory_failed", e.to_string())).map(|entries| entries.count());
                    thread_count.and_then(|count| {
                        if count == 1 { Ok(AgentResponseBody::Pong { thread_count: count }) }
                        else { Err(AgentError::new("agent_not_single_threaded", format!("found {count} threads"))) }
                    })
                }
                AgentOperation::ProbeUserNamespace { mapping } => probe_user_namespace(&mapping).map(AgentResponseBody::NamespaceProbe),
                AgentOperation::ProbeMountNamespace { mapping, plan } => probe_mount_namespace(&mapping, &plan).map(AgentResponseBody::MountNamespaceProbe),
                AgentOperation::ProbeCgroupLifecycle { mapping, workload_id, limits } => {
                    probe_cgroup_lifecycle(&cgroups, &mapping, workload_id, &limits).map(AgentResponseBody::CgroupLifecycleProbe)
                }
                AgentOperation::InspectWorkloadCgroup { workload_id, limits } => {
                    inspect_workload_cgroup(&cgroups, workload_id, &limits).map(AgentResponseBody::WorkloadCgroupInspection)
                }
                AgentOperation::EnsureWorkloadCgroup { workload_id, limits } => {
                    ensure_workload_cgroup(&cgroups, workload_id, &limits).map(AgentResponseBody::WorkloadCgroupInspection)
                }
                AgentOperation::StopWorkloadCgroup { workload_id, limits } => {
                    stop_workload_cgroup(&cgroups, workload_id, &limits).map(AgentResponseBody::WorkloadCgroupInspection)
                }
                AgentOperation::Shutdown => Ok(AgentResponseBody::Shutdown),
            }
        };
        let response = AgentResponse { version: AGENT_PROTOCOL_VERSION, request_id: request.request_id, result };
        write_frame(&mut stream, &response).map_err(|e| format!("writing agent response: {e}"))?;
        if shutdown { return Ok(()); }
    }
}

fn verify_root_broker_peer(stream: &UnixStream) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::zeroed();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes one ucred structure to this valid buffer.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result != 0 { return Err(format!("cannot verify broker peer credentials: {}", io::Error::last_os_error())); }
    if length as usize != std::mem::size_of::<libc::ucred>() {
        return Err("broker peer credentials had an unexpected size".into());
    }
    // SAFETY: getsockopt succeeded and initialized the complete structure.
    let credentials = unsafe { credentials.assume_init() };
    // SAFETY: getppid has no pointer preconditions.
    let parent_pid = unsafe { libc::getppid() };
    if credentials.uid != 0 || credentials.pid <= 0 || credentials.pid != parent_pid {
        return Err("agent IPC peer must be its direct root-owned broker parent".into());
    }
    Ok(())
}

fn read_frame<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_AGENT_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "agent frame length is outside the protocol limit"));
    }
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_frame<T: serde::Serialize>(stream: &mut UnixStream, response: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(response).map_err(io::Error::other)?;
    if bytes.is_empty() || bytes.len() > MAX_AGENT_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "agent response exceeds frame limit"));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_reader_rejects_oversized_frame_before_allocating_body() {
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        writer
            .write_all(&((MAX_AGENT_FRAME_BYTES as u32) + 1).to_be_bytes())
            .expect("write oversized header");
        let error = read_frame::<AgentRequest>(&mut reader).expect_err("oversized frame must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn frame_reader_rejects_zero_length_frame() {
        let (mut writer, mut reader) = UnixStream::pair().expect("socket pair");
        writer.write_all(&0u32.to_be_bytes()).expect("write empty header");
        let error = read_frame::<AgentRequest>(&mut reader).expect_err("empty frame must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
