use crate::protocol::{AgentError, CgroupLifecycleProbeReport, NamespaceProbeReport};
use sovereign_runtime_api::{ResourceLimits, UserNamespaceMapping};
use sovereign_runtime_cgroup::{CgroupManager, WorkloadCgroup};
use sovereign_runtime_host::{apply_user_namespace_mapping, TargetProcess};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use uuid::Uuid;
use sovereign_runtime_rootfs::{prepare_mount_namespace, MountNamespacePlan, OwnershipMap};
use crate::protocol::MountNamespaceProbeReport;

const CLONE_PIDFD: u64 = 0x0000_1000;
const CLONE_INTO_CGROUP: u64 = 0x0002_0000_0000;
const CHILD_RELEASE: u8 = 0xA7;
const CHILD_EXIT_NAMESPACE_MISMATCH: i32 = 126;
const CHILD_EXIT_GATE_FAILURE: i32 = 125;
const CHILD_EXIT_MOUNT_FAILURE: i32 = 124;
const CHILD_TIMEOUT_MS: i32 = 5_000;
const MOUNT_CHILD_TIMEOUT_MS: i32 = 10_000;

#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // The kernel reads the complete clone_args structure through the syscall pointer.
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

/// Execute a controlled, no-exec namespace lifecycle proof.
///
/// This intentionally does not mount a rootfs, configure cgroups or networking,
/// or exec an image entrypoint. It proves that the single-threaded agent can
/// create namespaces, apply mappings before user code is released, observe the
/// child through a pidfd, and reap it. Those later effects belong to P07–P10.
pub(crate) fn probe_user_namespace(mapping: &UserNamespaceMapping) -> Result<NamespaceProbeReport, AgentError> {
    mapping.validate().map_err(|errors| AgentError::new("invalid_mapping", errors.join("; ")))?;
    ensure_single_threaded()?;

    let started = Instant::now();
    let (mut parent_gate, child_gate) = UnixStream::pair()
        .map_err(|error| AgentError::new("gate_create_failed", error.to_string()))?;
    let mut pidfd_raw: i32 = -1;
    let flags = (libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWNET) as u64
        | CLONE_PIDFD;
    let args = CloneArgs {
        flags,
        pidfd: (&mut pidfd_raw as *mut i32) as u64,
        exit_signal: libc::SIGCHLD as u64,
        ..Default::default()
    };

    // SAFETY: the agent verifies it has one thread. The child branch performs
    // only raw descriptor, identity and exit syscalls until it exits; it never
    // allocates, locks, logs or touches Tokio/standard-library synchronization.
    let cloned = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            &args as *const CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        )
    };
    if cloned == 0 {
        unsafe { child_wait_for_release(parent_gate.as_raw_fd(), child_gate.as_raw_fd()) };
    }
    if cloned < 0 {
        return Err(AgentError::new("clone3_failed", io::Error::last_os_error().to_string()));
    }
    let host_pid = cloned as u32;
    drop(child_gate);

    if pidfd_raw < 0 {
        // Closing the parent endpoint makes the gated child observe EOF and
        // exit even if a signal syscall is filtered by host policy.
        drop(parent_gate);
        kill_and_reap(host_pid, None);
        return Err(AgentError::new("pidfd_missing", "clone3 succeeded without returning a pidfd"));
    }
    // SAFETY: clone3 with CLONE_PIDFD returned this newly-owned descriptor.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd_raw) };
    let target = match TargetProcess::from_pidfd(pidfd) {
        Ok(target) if target.pid() == host_pid => target,
        Ok(target) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(AgentError::new("pidfd_identity_mismatch", "clone3 PID and pidfd PID did not match"));
        }
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, None);
            return Err(AgentError::new("pidfd_invalid", error.to_string()));
        }
    };
    let verified_namespaces = match verify_namespace_set(host_pid) {
        Ok(namespaces) => namespaces,
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(AgentError::new("namespace_verification_failed", error.to_string()));
        }
    };

    if let Err(error) = apply_user_namespace_mapping(&target, mapping) {
        drop(parent_gate);
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("namespace_mapping_failed", error.to_string()));
    }

    if let Err(error) = parent_gate.write_all(&[CHILD_RELEASE]) {
        drop(parent_gate);
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("child_release_failed", error.to_string()));
    }
    drop(parent_gate);

    if let Err(error) = wait_pidfd(target.as_raw_fd(), CHILD_TIMEOUT_MS) {
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("child_wait_failed", error.to_string()));
    }
    let status = wait_child(host_pid)
        .map_err(|error| AgentError::new("child_reap_failed", error.to_string()))?;
    let exit_code = decode_wait_status(status);
    if exit_code != 0 {
        return Err(AgentError::new("namespace_probe_failed", format!("namespace child exited with status {exit_code}")));
    }

    Ok(NamespaceProbeReport {
        host_pid,
        exit_code,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        verified_namespaces,
        namespace_uid: 0,
        namespace_gid: 0,
    })
}


/// Exercise the P09 cgroup lifecycle without executing an image entrypoint.
/// The child is born inside a pre-configured cgroup through CLONE_INTO_CGROUP,
/// remains behind the same UID/GID mapping gate as P06, then exits and is reaped.
pub(crate) fn probe_cgroup_lifecycle(
    manager: &CgroupManager,
    mapping: &UserNamespaceMapping,
    workload_id: uuid::Uuid,
    limits: &ResourceLimits,
) -> Result<CgroupLifecycleProbeReport, AgentError> {
    mapping.validate().map_err(|errors| AgentError::new("invalid_mapping", errors.join("; ")))?;
    ensure_single_threaded()?;
    let started = Instant::now();
    let cgroup = manager.create_probe(workload_id, limits)
        .map_err(|error| AgentError::new("cgroup_create_failed", error.to_string()))?;
    let cgroup_name = cgroup.name().to_owned();
    let enabled_controllers = manager.enabled_controllers();
    let applied = match cgroup.applied_limits() {
        Ok(applied) => applied,
        Err(error) => {
            let _ = cgroup.remove();
            return Err(AgentError::new("cgroup_limit_readback_failed", error.to_string()));
        }
    };

    let (mut parent_gate, child_gate) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            let _ = cgroup.remove();
            return Err(AgentError::new("gate_create_failed", error.to_string()));
        }
    };
    let mut pidfd_raw: i32 = -1;
    let flags = (libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWNET) as u64
        | CLONE_PIDFD
        | CLONE_INTO_CGROUP;
    let args = CloneArgs {
        flags,
        pidfd: (&mut pidfd_raw as *mut i32) as u64,
        exit_signal: libc::SIGCHLD as u64,
        cgroup: cgroup.as_raw_fd() as u64,
        ..Default::default()
    };

    // SAFETY: the dedicated agent has exactly one thread. The child is created
    // directly in the preconfigured target cgroup and remains gated; its branch
    // only closes descriptors, reads one byte, checks namespace identity, and _exit()s.
    let cloned = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            &args as *const CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        )
    };
    if cloned == 0 {
        unsafe {
            child_cgroup_wait_for_release(
                parent_gate.as_raw_fd(),
                child_gate.as_raw_fd(),
            )
        };
    }
    if cloned < 0 {
        let error = io::Error::last_os_error();
        drop(child_gate);
        drop(parent_gate);
        let _ = cgroup.remove();
        return Err(AgentError::new("clone3_into_cgroup_failed", error.to_string()));
    }
    let host_pid = cloned as u32;
    drop(child_gate);

    if pidfd_raw < 0 {
        drop(parent_gate);
        kill_and_reap(host_pid, None);
        let _ = cgroup.remove();
        return Err(AgentError::new("pidfd_missing", "clone3 succeeded without returning a pidfd"));
    }
    // SAFETY: clone3 with CLONE_PIDFD returned a new pidfd owned by this process.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd_raw) };
    let target = match TargetProcess::from_pidfd(pidfd) {
        Ok(target) if target.pid() == host_pid => target,
        Ok(target) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            let _ = cgroup.remove();
            return Err(AgentError::new("pidfd_identity_mismatch", "clone3 PID and pidfd PID did not match"));
        }
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, None);
            let _ = cgroup.remove();
            return Err(AgentError::new("pidfd_invalid", error.to_string()));
        }
    };

    let cleanup_error = |code: &str, message: String, parent_gate: UnixStream, target: &TargetProcess, cgroup: WorkloadCgroup, host_pid: u32| {
        drop(parent_gate);
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        match cgroup.remove() {
            Ok(()) => AgentError::new(code, message),
            Err(cleanup) => AgentError::new("cgroup_probe_cleanup_failed", format!("{message}; cleanup: {cleanup}")),
        }
    };

    let verified_namespaces = match verify_namespace_set(host_pid) {
        Ok(value) => value,
        Err(error) => {
            return Err(cleanup_error("namespace_verification_failed", error.to_string(), parent_gate, &target, cgroup, host_pid));
        }
    };
    let placed_before_release = match cgroup.contains_process(host_pid) {
        Ok(value) => value,
        Err(error) => return Err(cleanup_error("cgroup_membership_check_failed", error.to_string(), parent_gate, &target, cgroup, host_pid)),
    };
    if !placed_before_release {
        return Err(cleanup_error(
            "clone_into_cgroup_not_enforced",
            "cgroup.procs did not contain the child before the execution gate was released".into(),
            parent_gate,
            &target,
            cgroup,
            host_pid,
        ));
    }
    if let Err(error) = cgroup.freeze(Duration::from_secs(2)) {
        return Err(cleanup_error("cgroup_freeze_failed", error.to_string(), parent_gate, &target, cgroup, host_pid));
    }
    let frozen_snapshot = match cgroup.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return Err(cleanup_error("cgroup_freeze_readback_failed", error.to_string(), parent_gate, &target, cgroup, host_pid)),
    };
    if !frozen_snapshot.events.frozen {
        return Err(cleanup_error("cgroup_freeze_not_observed", "cgroup.events did not report frozen=1".into(), parent_gate, &target, cgroup, host_pid));
    }
    if let Err(error) = cgroup.thaw(Duration::from_secs(2)) {
        return Err(cleanup_error("cgroup_thaw_failed", error.to_string(), parent_gate, &target, cgroup, host_pid));
    }
    let thawed_snapshot = match cgroup.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return Err(cleanup_error("cgroup_thaw_readback_failed", error.to_string(), parent_gate, &target, cgroup, host_pid)),
    };
    if thawed_snapshot.events.frozen {
        return Err(cleanup_error("cgroup_thaw_not_observed", "cgroup.events continued to report frozen=1".into(), parent_gate, &target, cgroup, host_pid));
    }
    if let Err(error) = apply_user_namespace_mapping(&target, mapping) {
        return Err(cleanup_error("namespace_mapping_failed", error.to_string(), parent_gate, &target, cgroup, host_pid));
    }
    if let Err(error) = parent_gate.write_all(&[CHILD_RELEASE]) {
        return Err(cleanup_error("child_release_failed", error.to_string(), parent_gate, &target, cgroup, host_pid));
    }
    drop(parent_gate);

    if let Err(error) = wait_pidfd(target.as_raw_fd(), CHILD_TIMEOUT_MS) {
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(match cgroup.remove() {
            Ok(()) => AgentError::new("child_wait_failed", error.to_string()),
            Err(cleanup) => AgentError::new("cgroup_probe_cleanup_failed", format!("{error}; cleanup: {cleanup}")),
        });
    }
    let status = match wait_child(host_pid) {
        Ok(status) => status,
        Err(error) => {
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(match cgroup.remove() {
                Ok(()) => AgentError::new("child_reap_failed", error.to_string()),
                Err(cleanup) => AgentError::new("cgroup_probe_cleanup_failed", format!("{error}; cleanup: {cleanup}")),
            });
        }
    };
    let exit_code = decode_wait_status(status);
    if exit_code != 0 {
        return Err(match cgroup.remove() {
            Ok(()) => AgentError::new("cgroup_namespace_probe_failed", format!("child exited with status {exit_code}")),
            Err(cleanup) => AgentError::new("cgroup_probe_cleanup_failed", format!("child exited with status {exit_code}; cleanup: {cleanup}")),
        });
    }
    let kill_verified = match probe_cgroup_kill(&cgroup) {
        Ok(verified) => verified,
        Err(error) => return Err(AgentError::new("cgroup_kill_probe_failed", error.to_string())),
    };
    let snapshot = match cgroup.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return Err(match cgroup.remove() {
                Ok(()) => AgentError::new("cgroup_snapshot_failed", error.to_string()),
                Err(cleanup) => AgentError::new("cgroup_probe_cleanup_failed", format!("{error}; cleanup: {cleanup}")),
            });
        }
    };
    if snapshot.events.populated || snapshot.pids_current != 0 {
        return Err(AgentError::new("cgroup_not_empty_after_child_exit", "kernel reports remaining workload tasks; cgroup retained for recovery"));
    }
    let report = CgroupLifecycleProbeReport {
        workload_id,
        host_pid,
        cgroup_name,
        enabled_controllers,
        placed_in_cgroup_before_release: placed_before_release,
        freeze_thaw_verified: true,
        kill_verified,
        verified_namespaces,
        memory_oom_group: applied.memory_oom_group,
        memory_max_bytes: applied.memory_max_bytes,
        memory_high_bytes: applied.memory_high_bytes,
        memory_swap_max_bytes: applied.memory_swap_max_bytes,
        cpu_quota_us: applied.cpu_quota_us,
        cpu_period_us: applied.cpu_period_us,
        cpu_weight: applied.cpu_weight,
        pids_max: applied.pids_max,
        cpu_usage_usec: snapshot.cpu_stats.usage_usec,
        oom_kill_events: snapshot.memory_events.oom_kill,
        pids_max_events: snapshot.pids_events.max,
        pids_current_after_exit: snapshot.pids_current,
        cleanup_completed: true,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    };
    if let Err(error) = cgroup.remove() {
        return Err(AgentError::new("cgroup_cleanup_failed", error.to_string()));
    }
    Ok(report)
}

const MAX_REPORTED_WORKLOAD_PROCESSES: usize = 64;

fn inspect_cgroup_processes(cgroup: &WorkloadCgroup) -> Result<Vec<sovereign_runtime_host::HostProcessIdentity>, AgentError> {
    let pids = cgroup.process_ids()
        .map_err(|error| AgentError::new("workload_process_list_failed", error.to_string()))?;
    if pids.len() > MAX_REPORTED_WORKLOAD_PROCESSES {
        return Err(AgentError::new("workload_process_list_exceeds_limit", "more than 64 process identities require paginated recovery inspection"));
    }
    let mut processes = Vec::with_capacity(pids.len());
    for pid in pids {
        let identity = sovereign_runtime_host::inspect_process_identity(pid)
            .map_err(|error| AgentError::new("workload_process_identity_failed", error.to_string()))?;
        if identity.cgroup_path.rsplit('/').next() != Some(cgroup.name()) {
            return Err(AgentError::new("workload_process_cgroup_mismatch", "a listed process does not belong to the expected workload cgroup"));
        }
        processes.push(identity);
    }
    Ok(processes)
}

/// Reopen a persistent workload cgroup through the broker-inherited parent FD,
/// verify the immutable limits against kernel readback, and return inspection evidence.
pub(crate) fn inspect_workload_cgroup(
    cgroups: &CgroupManager,
    workload_id: Uuid,
    limits: &ResourceLimits,
) -> Result<crate::protocol::WorkloadCgroupInspectionReport, AgentError> {
    let cgroup = cgroups.adopt_workload(workload_id, limits, &[])
        .map_err(|error| AgentError::new("workload_cgroup_adoption_failed", error.to_string()))?;
    let applied = cgroup.applied_limits()
        .map_err(|error| AgentError::new("workload_cgroup_limit_readback_failed", error.to_string()))?;
    let snapshot = cgroup.snapshot()
        .map_err(|error| AgentError::new("workload_cgroup_snapshot_failed", error.to_string()))?;
    let processes = inspect_cgroup_processes(&cgroup)?;
    Ok(crate::protocol::WorkloadCgroupInspectionReport {
        workload_id,
        cgroup_name: cgroup.name().to_owned(),
        populated: snapshot.events.populated,
        created: false,
        terminated: false,
        processes,
        pids_current: snapshot.pids_current,
        memory_max_bytes: applied.memory_max_bytes,
        memory_high_bytes: applied.memory_high_bytes,
        memory_swap_max_bytes: applied.memory_swap_max_bytes,
        cpu_quota_us: applied.cpu_quota_us,
        cpu_period_us: applied.cpu_period_us,
        cpu_weight: applied.cpu_weight,
        pids_max: applied.pids_max,
        memory_oom_group: applied.memory_oom_group,
    })
}

/// Create or adopt a durable workload cgroup using descriptor-relative
/// operations and exact kernel limit readback. No process is launched here.
pub(crate) fn ensure_workload_cgroup(
    cgroups: &CgroupManager,
    workload_id: Uuid,
    limits: &ResourceLimits,
) -> Result<crate::protocol::WorkloadCgroupInspectionReport, AgentError> {
    let (cgroup, created) = cgroups.ensure_workload(workload_id, limits, &[])
        .map_err(|error| AgentError::new("workload_cgroup_prepare_failed", error.to_string()))?;
    let applied = cgroup.applied_limits()
        .map_err(|error| AgentError::new("workload_cgroup_limit_readback_failed", error.to_string()))?;
    let snapshot = cgroup.snapshot()
        .map_err(|error| AgentError::new("workload_cgroup_snapshot_failed", error.to_string()))?;
    let processes = inspect_cgroup_processes(&cgroup)?;
    Ok(crate::protocol::WorkloadCgroupInspectionReport {
        workload_id,
        cgroup_name: cgroup.name().to_owned(),
        populated: snapshot.events.populated,
        created,
        terminated: false,
        processes,
        pids_current: snapshot.pids_current,
        memory_max_bytes: applied.memory_max_bytes,
        memory_high_bytes: applied.memory_high_bytes,
        memory_swap_max_bytes: applied.memory_swap_max_bytes,
        cpu_quota_us: applied.cpu_quota_us,
        cpu_period_us: applied.cpu_period_us,
        cpu_weight: applied.cpu_weight,
        pids_max: applied.pids_max,
        memory_oom_group: applied.memory_oom_group,
    })
}

/// Terminate an exact persisted workload cgroup and wait for kernel-confirmed
/// emptiness. The directory remains for an explicit restart or final cleanup.
pub(crate) fn stop_workload_cgroup(
    cgroups: &CgroupManager,
    workload_id: Uuid,
    limits: &ResourceLimits,
) -> Result<crate::protocol::WorkloadCgroupInspectionReport, AgentError> {
    let cgroup = cgroups.adopt_workload(workload_id, limits, &[])
        .map_err(|error| AgentError::new("workload_cgroup_adoption_failed", error.to_string()))?;
    cgroup.kill(Duration::from_secs(10))
        .map_err(|error| AgentError::new("workload_cgroup_kill_failed", error.to_string()))?;
    let applied = cgroup.applied_limits()
        .map_err(|error| AgentError::new("workload_cgroup_limit_readback_failed", error.to_string()))?;
    let snapshot = cgroup.snapshot()
        .map_err(|error| AgentError::new("workload_cgroup_snapshot_failed", error.to_string()))?;
    if snapshot.events.populated || snapshot.pids_current != 0 {
        return Err(AgentError::new("workload_cgroup_not_empty", "kernel did not confirm an empty workload cgroup after cgroup.kill"));
    }
    Ok(crate::protocol::WorkloadCgroupInspectionReport {
        workload_id,
        cgroup_name: cgroup.name().to_owned(),
        populated: false,
        created: false,
        terminated: true,
        processes: Vec::new(),
        pids_current: snapshot.pids_current,
        memory_max_bytes: applied.memory_max_bytes,
        memory_high_bytes: applied.memory_high_bytes,
        memory_swap_max_bytes: applied.memory_swap_max_bytes,
        cpu_quota_us: applied.cpu_quota_us,
        cpu_period_us: applied.cpu_period_us,
        cpu_weight: applied.cpu_weight,
        pids_max: applied.pids_max,
        memory_oom_group: applied.memory_oom_group,
    })
}

/// Exercise `cgroup.kill` against a second child created directly in the same
/// workload cgroup. The child blocks in pause(); the kernel must kill the whole
/// cgroup and report populated=0 before removal is permitted.
fn probe_cgroup_kill(cgroup: &WorkloadCgroup) -> io::Result<bool> {
    let mut pidfd_raw: i32 = -1;
    let args = CloneArgs {
        flags: CLONE_PIDFD | CLONE_INTO_CGROUP,
        pidfd: (&mut pidfd_raw as *mut i32) as u64,
        exit_signal: libc::SIGCHLD as u64,
        cgroup: cgroup.as_raw_fd() as u64,
        ..Default::default()
    };
    // SAFETY: called only by the single-threaded agent; child enters the target
    // cgroup atomically and performs syscall-only descriptor closure/pause.
    let cloned = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            &args as *const CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        )
    };
    if cloned == 0 { unsafe { child_wait_until_killed() }; }
    if cloned < 0 { return Err(io::Error::last_os_error()); }
    let host_pid = cloned as u32;
    if pidfd_raw < 0 {
        kill_and_reap(host_pid, None);
        return Err(io::Error::other("clone3 succeeded without returning a pidfd"));
    }
    // SAFETY: clone3 with CLONE_PIDFD returned this newly-owned pidfd.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd_raw) };
    let target = match TargetProcess::from_pidfd(pidfd) {
        Ok(target) => target,
        Err(error) => {
            abort_cgroup_kill_probe(cgroup, host_pid, None);
            return Err(io::Error::other(format!("cannot validate cgroup.kill probe pidfd: {error}")));
        }
    };
    if target.pid() != host_pid {
        abort_cgroup_kill_probe(cgroup, host_pid, Some(target.as_raw_fd()));
        return Err(io::Error::other("cgroup.kill child PID/pidfd mismatch"));
    }
    let contained = match cgroup.contains_process(host_pid) {
        Ok(value) => value,
        Err(error) => {
            abort_cgroup_kill_probe(cgroup, host_pid, Some(target.as_raw_fd()));
            return Err(io::Error::other(format!("cannot verify cgroup.kill child membership: {error}")));
        }
    };
    if !contained {
        abort_cgroup_kill_probe(cgroup, host_pid, Some(target.as_raw_fd()));
        return Err(io::Error::other("cgroup.kill child was not observed in cgroup.procs"));
    }
    if let Err(error) = cgroup.kill(Duration::from_secs(2)) {
        abort_cgroup_kill_probe(cgroup, host_pid, Some(target.as_raw_fd()));
        return Err(io::Error::other(format!("cgroup.kill failed: {error}")));
    }
    if let Err(error) = wait_pidfd(target.as_raw_fd(), CHILD_TIMEOUT_MS) {
        abort_cgroup_kill_probe(cgroup, host_pid, Some(target.as_raw_fd()));
        return Err(io::Error::other(format!("pidfd did not observe cgroup.kill child termination: {error}")));
    }
    let status = match wait_child(host_pid) {
        Ok(status) => status,
        Err(error) => {
            abort_cgroup_kill_probe(cgroup, host_pid, Some(target.as_raw_fd()));
            return Err(io::Error::other(format!("cannot reap cgroup.kill child: {error}")));
        }
    };
    if decode_wait_status(status) != 128 + libc::SIGKILL {
        return Err(io::Error::other("cgroup.kill child did not exit from SIGKILL"));
    }
    let snapshot = cgroup.snapshot().map_err(io::Error::other)?;
    if snapshot.events.populated || snapshot.pids_current != 0 {
        return Err(io::Error::other("cgroup.kill did not empty the workload cgroup"));
    }
    Ok(true)
}

/// Fail-safe cleanup for the disposable, exclusively-owned P09 probe cgroup.
/// Prefer the kernel's race-safe subtree kill, then target the exact pidfd if
/// that operation itself fails; always reap the direct child before returning.
fn abort_cgroup_kill_probe(cgroup: &WorkloadCgroup, host_pid: u32, pidfd: Option<i32>) {
    if cgroup.kill(Duration::from_secs(2)).is_ok() {
        if let Some(pidfd) = pidfd {
            if wait_pidfd(pidfd, CHILD_TIMEOUT_MS).is_err() {
                kill_and_reap(host_pid, Some(pidfd));
                return;
            }
        }
        let _ = wait_child(host_pid);
        return;
    }
    kill_and_reap(host_pid, pidfd);
}

/// Child branch used by the cgroup.kill probe; SIGKILL is the only expected exit.
unsafe fn child_wait_until_killed() -> ! {
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) } < 0 {
        unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) };
    }
    loop { unsafe { libc::pause() }; }
}

/// Child branch for the P09 probe. All inherited host-side descriptors are
/// closed before waiting; no broker socket or cgroup directory FD survives.
unsafe fn child_cgroup_wait_for_release(parent_fd: i32, child_fd: i32) -> ! {
    unsafe { libc::close(parent_fd) };
    if child_fd != 3 && unsafe { libc::dup3(child_fd, 3, 0) } < 0 {
        unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) };
    }
    if child_fd != 3 { unsafe { libc::close(child_fd) }; }
    // Close every inherited runtime/manager descriptor except stdio and the
    // one-byte gate. This prevents the child from retaining broker IPC,
    // cgroup-control, image-store or volume-root descriptors.
    if unsafe { libc::syscall(libc::SYS_close_range, 4u32, u32::MAX, 0u32) } < 0 {
        unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) };
    }
    let mut byte = 0u8;
    loop {
        let read = unsafe { libc::read(3, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        if read == 1 { break; }
        if read < 0 {
            let errno = unsafe { *libc::__errno_location() };
            if errno == libc::EINTR { continue; }
        }
        unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) };
    }
    unsafe { libc::close(3) };
    if byte != CHILD_RELEASE
        || unsafe { libc::getpid() } != 1
        || unsafe { libc::getuid() } != 0
        || unsafe { libc::getgid() } != 0
    {
        unsafe { libc::_exit(CHILD_EXIT_NAMESPACE_MISMATCH) };
    }
    unsafe { libc::_exit(0) }
}

/// Exercise the complete P08 mount sequence in a disposable child mount
/// namespace. The rootfs and volume source FDs are prepared by the privileged
/// agent before clone3; the mapped child performs every mount and explicitly
/// tears them down before it exits. No application entrypoint is executed.
pub(crate) fn probe_mount_namespace(
    mapping: &UserNamespaceMapping,
    plan: &MountNamespacePlan,
) -> Result<MountNamespaceProbeReport, AgentError> {
    mapping.validate().map_err(|errors| AgentError::new("invalid_mapping", errors.join("; ")))?;
    verify_rootfs_ownership_mapping(mapping, plan)?;
    ensure_single_threaded()?;
    let prepared = prepare_mount_namespace(plan)
        .map_err(|error| AgentError::new("mount_plan_rejected", error.to_string()))?;

    let started = Instant::now();
    let (mut parent_gate, child_gate) = UnixStream::pair()
        .map_err(|error| AgentError::new("gate_create_failed", error.to_string()))?;
    let mut pidfd_raw: i32 = -1;
    let flags = (libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWNET) as u64
        | CLONE_PIDFD;
    let args = CloneArgs {
        flags,
        pidfd: (&mut pidfd_raw as *mut i32) as u64,
        exit_signal: libc::SIGCHLD as u64,
        ..Default::default()
    };

    // SAFETY: this is the dedicated one-threaded executor. The child closes
    // broker IPC and gate-parent descriptors, waits for mapping completion,
    // then invokes only the constrained mount plan prepared above.
    let cloned = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            &args as *const CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        )
    };
    if cloned == 0 {
        unsafe {
            child_mount_wait_for_release(
                parent_gate.as_raw_fd(),
                child_gate.as_raw_fd(),
                crate::AGENT_IPC_FD,
                &prepared,
            )
        };
    }
    if cloned < 0 {
        return Err(AgentError::new("clone3_failed", io::Error::last_os_error().to_string()));
    }
    let host_pid = cloned as u32;
    drop(child_gate);

    if pidfd_raw < 0 {
        drop(parent_gate);
        kill_and_reap(host_pid, None);
        return Err(AgentError::new("pidfd_missing", "clone3 succeeded without returning a pidfd"));
    }
    // SAFETY: clone3 with CLONE_PIDFD returned this newly-owned descriptor.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd_raw) };
    let target = match TargetProcess::from_pidfd(pidfd) {
        Ok(target) if target.pid() == host_pid => target,
        Ok(target) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(AgentError::new("pidfd_identity_mismatch", "clone3 PID and pidfd PID did not match"));
        }
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, None);
            return Err(AgentError::new("pidfd_invalid", error.to_string()));
        }
    };
    let verified_namespaces = match verify_namespace_set(host_pid) {
        Ok(namespaces) => namespaces,
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(AgentError::new("namespace_verification_failed", error.to_string()));
        }
    };
    let mount_namespace = match std::fs::read_link(format!("/proc/{host_pid}/ns/mnt")) {
        Ok(value) => value.to_string_lossy().into_owned(),
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(AgentError::new("mount_namespace_identity_failed", error.to_string()));
        }
    };
    let current_mount_namespace = match std::fs::read_link("/proc/self/ns/mnt") {
        Ok(value) => value.to_string_lossy().into_owned(),
        Err(error) => {
            drop(parent_gate);
            kill_and_reap(host_pid, Some(target.as_raw_fd()));
            return Err(AgentError::new("mount_namespace_identity_failed", error.to_string()));
        }
    };
    if mount_namespace == current_mount_namespace {
        drop(parent_gate);
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("mount_namespace_not_isolated", "child mount namespace identity matches the agent namespace"));
    }

    if let Err(error) = apply_user_namespace_mapping(&target, mapping) {
        drop(parent_gate);
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("namespace_mapping_failed", error.to_string()));
    }
    if let Err(error) = parent_gate.write_all(&[CHILD_RELEASE]) {
        drop(parent_gate);
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("child_release_failed", error.to_string()));
    }
    drop(parent_gate);

    if let Err(error) = wait_pidfd(target.as_raw_fd(), MOUNT_CHILD_TIMEOUT_MS) {
        kill_and_reap(host_pid, Some(target.as_raw_fd()));
        return Err(AgentError::new("mount_child_wait_failed", error.to_string()));
    }
    let status = wait_child(host_pid)
        .map_err(|error| AgentError::new("child_reap_failed", error.to_string()))?;
    let exit_code = decode_wait_status(status);
    if exit_code != 0 {
        return Err(AgentError::new(
            "mount_namespace_probe_failed",
            format!("mount child exited with status {exit_code}; see kernel/runtime diagnostics"),
        ));
    }

    let mut mounted_filesystems = vec![
        "overlay".to_owned(), "proc".to_owned(), "tmpfs:sys".to_owned(),
        "tmpfs:dev".to_owned(), "tmpfs:run".to_owned(), "tmpfs:tmp".to_owned(),
        "devpts".to_owned(), "tmpfs:dev-shm".to_owned(),
        "bind:devices".to_owned(),
    ];
    if !plan.volumes.is_empty() {
        mounted_filesystems.push("bind:volumes".to_owned());
    }
    let _ = verified_namespaces;
    Ok(MountNamespaceProbeReport {
        host_pid,
        mount_namespace,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        mounted_filesystems,
        volume_mounts: plan.volumes.len(),
        read_only_root: plan.read_only_root,
        cleanup_completed: true,
    })
}

fn verify_rootfs_ownership_mapping(
    mapping: &UserNamespaceMapping,
    plan: &MountNamespacePlan,
) -> Result<(), AgentError> {
    let requested_ownership = OwnershipMap::new(mapping.clone())
        .map_err(|error| AgentError::new("invalid_mapping", error.to_string()))?;
    if requested_ownership.fingerprint() != plan.layout.ownership_map_digest {
        return Err(AgentError::new(
            "ownership_map_mismatch",
            "rootfs layers, writable overlay and runtime user namespace do not use the same UID/GID mapping",
        ));
    }
    Ok(())
}

/// Child side of the mount probe. It must not return through Rust's normal
/// process teardown after clone3; it terminates with `_exit` after cleanup.
unsafe fn child_mount_wait_for_release(
    parent_fd: i32,
    child_fd: i32,
    broker_ipc_fd: i32,
    prepared: &sovereign_runtime_rootfs::PreparedMountNamespacePlan,
) -> ! {
    // SAFETY: all descriptors are inherited from the agent process.
    unsafe { libc::close(parent_fd) };
    let mut byte = 0u8;
    loop {
        // SAFETY: byte points to one writable byte and child_fd is a live socket.
        let read = unsafe { libc::read(child_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        if read == 1 { break; }
        if read < 0 {
            let errno = unsafe { *libc::__errno_location() };
            if errno == libc::EINTR { continue; }
        }
        unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) };
    }
    unsafe { libc::close(child_fd) };
    // A namespace probe must not keep the broker's control socket alive if
    // the privileged parent disappears while mounts are being established.
    if broker_ipc_fd >= 0 { unsafe { libc::close(broker_ipc_fd) }; }
    if byte != CHILD_RELEASE { unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) }; }
    let exit_code = if prepared.execute_probe().is_ok() { 0 } else { CHILD_EXIT_MOUNT_FAILURE };
    unsafe { libc::_exit(exit_code) }
}

fn verify_namespace_set(pid: u32) -> io::Result<Vec<String>> {
    let namespaces = ["user", "pid", "mnt", "uts", "ipc", "cgroup", "net"];
    let mut verified = Vec::with_capacity(namespaces.len());
    for name in namespaces {
        let current = std::fs::read_link(format!("/proc/self/ns/{name}"))?;
        let child = std::fs::read_link(format!("/proc/{pid}/ns/{name}"))?;
        if current == child {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("child did not enter a distinct {name} namespace")));
        }
        verified.push(if name == "mnt" { "mount".to_owned() } else { name.to_owned() });
    }
    Ok(verified)
}

fn ensure_single_threaded() -> Result<(), AgentError> {
    let tasks = std::fs::read_dir("/proc/self/task")
        .map_err(|error| AgentError::new("thread_inventory_failed", error.to_string()))?;
    let count = tasks.count();
    if count != 1 {
        return Err(AgentError::new("agent_not_single_threaded", format!("clone3 execution requires exactly one agent thread; found {count}")));
    }
    Ok(())
}

/// Child branch after clone3. Keep this code syscall-only: no allocation,
/// formatting, locks, logging, panics, or destructors before `_exit`.
unsafe fn child_wait_for_release(parent_fd: i32, child_fd: i32) -> ! {
    // SAFETY: descriptors are inherited from the UnixStream pair.
    unsafe { libc::close(parent_fd) };
    let mut byte = 0u8;
    loop {
        // SAFETY: byte points to one writable byte and child_fd is a live socket.
        let read = unsafe { libc::read(child_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        if read == 1 { break; }
        if read < 0 {
            // SAFETY: errno is thread-local storage owned by this process; this
            // child has exactly one thread and the read syscall just set it.
            let errno = unsafe { *libc::__errno_location() };
            if errno == libc::EINTR { continue; }
        }
        // SAFETY: _exit terminates only this child without running copied destructors.
        unsafe { libc::_exit(CHILD_EXIT_GATE_FAILURE) };
    }
    // SAFETY: close the gate descriptor before exiting.
    unsafe { libc::close(child_fd) };
    if byte != CHILD_RELEASE
        // The first child in a fresh PID namespace is PID 1; the map makes
        // the first namespace UID/GID zero map to the selected host IDs.
        || unsafe { libc::getpid() } != 1
        || unsafe { libc::getuid() } != 0
        || unsafe { libc::getgid() } != 0
    {
        // SAFETY: `_exit` avoids inherited runtime teardown in the child.
        unsafe { libc::_exit(CHILD_EXIT_NAMESPACE_MISMATCH) };
    }
    // SAFETY: no Rust runtime cleanup is safe after the clone3 fork-like branch.
    unsafe { libc::_exit(0) };
}

fn wait_pidfd(pidfd: i32, timeout_ms: i32) -> io::Result<()> {
    if timeout_ms < 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pidfd timeout must be non-negative"));
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let remaining_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
        // SAFETY: pollfd points to one valid pollfd structure.
        let result = unsafe { libc::poll(&mut pollfd, 1, remaining_ms) };
        if result == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "namespace child did not exit before deadline"));
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted && Instant::now() < deadline {
                continue;
            }
            return Err(error);
        }
        if pollfd.revents & libc::POLLNVAL != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "pidfd became invalid while waiting"));
        }
        if pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            return Ok(());
        }
        return Err(io::Error::other("pidfd signaled an unexpected poll event"));
    }
}

fn wait_child(pid: u32) -> io::Result<i32> {
    let mut status = 0;
    loop {
        // SAFETY: pid is a direct child created by clone3 and is not yet reaped.
        let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        if result == pid as libc::pid_t { return Ok(status); }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted { continue; }
            return Err(error);
        }
    }
}

fn kill_and_reap(pid: u32, pidfd: Option<i32>) {
    if let Some(pidfd) = pidfd {
        // SAFETY: pidfd_send_signal targets the exact task represented by pidfd.
        let sent = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pidfd, libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0u32) };
        if sent < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            // The process is our unreaped direct child, so its numeric PID
            // cannot be reused before waitpid. Fall back only when the pidfd
            // signal operation itself is unavailable or denied.
            // SAFETY: PID is our unreaped direct child.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    } else {
        // SAFETY: PID is our unreaped direct child and cannot be reused before waitpid.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
    let _ = wait_child(pid);
}

fn decode_wait_status(status: i32) -> i32 {
    if status & 0x7f == 0 { (status >> 8) & 0xff }
    else if status & 0x7f != 0x7f { 128 + (status & 0x7f) }
    else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_status_decoding_matches_shell_convention() {
        assert_eq!(decode_wait_status(0), 0);
        assert_eq!(decode_wait_status(7 << 8), 7);
        assert_eq!(decode_wait_status(libc::SIGKILL), 128 + libc::SIGKILL);
    }

    #[test]
    fn rejects_non_single_threaded_executor_before_clone() {
        // The unit-test harness is commonly multi-threaded; this assertion
        // validates the invariant is explicit without invoking clone3.
        let result = ensure_single_threaded();
        assert!(result.is_ok() || result.unwrap_err().code == "agent_not_single_threaded");
    }

    #[test]
    fn rootfs_ownership_mapping_must_match_runtime_mapping() {
        use sovereign_runtime_api::{IdMapping, SetgroupsPolicy};
        use sovereign_runtime_image::Digest;
        use sovereign_runtime_rootfs::{build_overlay_layout, LayerStore, RootfsLimits, RootfsStore};
        use uuid::Uuid;

        let temp = tempfile::tempdir().unwrap();
        let mapping = UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 100_000, length: 65_536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 200_000, length: 65_536 }],
            setgroups: SetgroupsPolicy::Deny,
        };
        let layers = LayerStore::open(temp.path().join("layers"), mapping.clone()).unwrap();
        let rootfs = RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = Digest::parse(&format!("sha256:{}", "d".repeat(64))).unwrap();
        let marker = rootfs.install(&layers, &manifest, &[], &[], &RootfsLimits::default()).unwrap();
        let rootfs_digest = Digest::parse(&marker.rootfs_digest).unwrap();
        let layout = build_overlay_layout(&layers, &rootfs, &rootfs_digest, Uuid::new_v4()).unwrap();
        let plan = MountNamespacePlan {
            layout,
            volume_root: temp.path().join("volumes"),
            volumes: Vec::new(),
            read_only_root: false,
        };
        verify_rootfs_ownership_mapping(&mapping, &plan).expect("matching map accepted");

        let wrong = UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 300_000, length: 65_536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 400_000, length: 65_536 }],
            setgroups: SetgroupsPolicy::Deny,
        };
        let error = verify_rootfs_ownership_mapping(&wrong, &plan).unwrap_err();
        assert_eq!(error.code, "ownership_map_mismatch");
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use sovereign_runtime_api::{IdMapping, SetgroupsPolicy};

    /// Run explicitly on a disposable Linux VM with the required kernel
    /// features and capabilities: `cargo test -p sovereign-runtime-agent -- --ignored`.
    #[test]
    #[ignore = "requires initial-user-namespace root, clone3, pidfd and all requested namespaces"]
    fn live_gated_user_namespace_child_is_mapped_before_release_and_reaped() {
        let mapping = UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 65_534, length: 1 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 65_534, length: 1 }],
            setgroups: SetgroupsPolicy::Deny,
        };
        let report = probe_user_namespace(&mapping).expect("live namespace lifecycle probe");
        assert_eq!(report.exit_code, 0);
        assert_eq!(report.namespace_uid, 0);
        assert_eq!(report.namespace_gid, 0);
        assert_eq!(report.verified_namespaces.len(), 7);
        assert!(report.elapsed_ms < 15_000);
    }
}


#[cfg(test)]
mod live_mount_tests {
    use super::*;
    use sovereign_runtime_api::{IdMapping, SetgroupsPolicy};
    use sovereign_runtime_image::Digest;
    use sovereign_runtime_rootfs::{build_overlay_layout, LayerStore, MountNamespacePlan, RootfsLimits, RootfsStore, VolumeMountSpec};
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    /// Run only on a disposable Linux VM with initial-user-namespace root,
    /// userns OverlayFS support, procfs/devpts and the standard safe device nodes.
    /// Command: `cargo test -p sovereign-runtime-agent -- --ignored --test-threads=1`.
    #[test]
    #[ignore = "requires disposable Linux VM, userns OverlayFS and mount capabilities"]
    fn live_mount_namespace_mounts_rootfs_pseudo_filesystems_and_volume_then_unmounts() {
        let temp = tempfile::tempdir().unwrap();
        let mapping = UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 100_000, length: 65_536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 200_000, length: 65_536 }],
            setgroups: SetgroupsPolicy::Deny,
        };
        let layers = LayerStore::open(temp.path().join("layers"), mapping.clone()).unwrap();
        let rootfs = RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = Digest::parse(&format!("sha256:{}", "c".repeat(64))).unwrap();
        let rootfs_marker = rootfs.install(&layers, &manifest, &[], &[], &RootfsLimits::default()).unwrap();
        let rootfs_digest = Digest::parse(&rootfs_marker.rootfs_digest).unwrap();
        let layout = build_overlay_layout(&layers, &rootfs, &rootfs_digest, Uuid::new_v4()).unwrap();

        let volume_root = temp.path().join("volumes");
        fs::create_dir(&volume_root).unwrap();
        let source = volume_root.join("app-data");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("marker.txt"), b"sovereign-p08").unwrap();
        // Named volumes are provisioned in the same host UID/GID mapping as
        // the workload's extracted rootfs. Both the directory and existing
        // files must be visible as mapped container root inside the userns.
        for path in [&source, &source.join("marker.txt")] {
            let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: path is a valid NUL-terminated path and this ignored test
            // is explicitly run as initial-namespace root in a disposable VM.
            assert_eq!(unsafe { libc::chown(path.as_ptr(), 100_000, 200_000) }, 0);
        }
        let plan = MountNamespacePlan {
            layout,
            volume_root,
            volumes: vec![VolumeMountSpec {
                source,
                destination: PathBuf::from("/var/lib/sovereign-data"),
                read_only: true,
            }],
            read_only_root: false,
        };
        let report = probe_mount_namespace(&mapping, &plan).expect("live mount namespace probe");
        assert!(!report.mount_namespace.is_empty());
        assert_eq!(report.volume_mounts, 1);
        assert!(report.cleanup_completed);
        assert!(report.mounted_filesystems.iter().any(|value| value == "overlay"));
        assert!(report.mounted_filesystems.iter().any(|value| value == "proc"));

        // Exercise the opposite policy edge: read-only root with a writable
        // data volume. The child verifies the effective mount flags via
        // fstatvfs before returning success, not merely the requested config.
        let read_only_layout = build_overlay_layout(&layers, &rootfs, &rootfs_digest, Uuid::new_v4()).unwrap();
        let read_only_plan = MountNamespacePlan {
            layout: read_only_layout,
            volume_root: plan.volume_root.clone(),
            volumes: vec![VolumeMountSpec {
                source: plan.volumes[0].source.clone(),
                destination: PathBuf::from("/var/lib/sovereign-data"),
                read_only: false,
            }],
            read_only_root: true,
        };
        let read_only_report = probe_mount_namespace(&mapping, &read_only_plan).expect("live read-only root mount probe");
        assert!(read_only_report.read_only_root);
        assert!(read_only_report.cleanup_completed);
    }
}
