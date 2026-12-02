use serde::{Deserialize, Serialize};
use sovereign_runtime_api::{ResourceLimits, UserNamespaceMapping};
use sovereign_runtime_host::HostProcessIdentity;
use sovereign_runtime_rootfs::MountNamespacePlan;
use uuid::Uuid;

pub(crate) const AGENT_PROTOCOL_VERSION: u16 = 4;
pub(crate) const MAX_AGENT_FRAME_BYTES: usize = 64 * 1024;
pub(crate) const AGENT_OPERATION_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentRequest {
    pub version: u16,
    pub request_id: Uuid,
    pub operation: AgentOperation,
}

/// Operations accepted on the private broker-to-agent channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentOperation {
    /// Return a liveness response without touching the kernel.
    Ping,
    /// Create a gated child in fresh namespaces, apply its UID/GID maps,
    /// release it, verify namespace-root identity and reap it.
    ProbeUserNamespace {
        /// The single or multi-extent mapping applied before child release.
        mapping: UserNamespaceMapping,
    },
    /// Mount and explicitly tear down the OCI rootfs and constrained runtime mounts
    /// inside a disposable child mount/user/PID namespace.
    ProbeMountNamespace {
        /// User namespace map applied before the child performs mount operations.
        mapping: UserNamespaceMapping,
        /// Broker-prepared mount plan; all host paths are validated by the agent.
        plan: MountNamespacePlan,
    },
    /// Create a workload cgroup, clone directly into it, apply UID/GID maps
    /// before child release, then reap and remove the cgroup.
    ProbeCgroupLifecycle {
        /// User namespace mapping applied while child remains gated.
        mapping: UserNamespaceMapping,
        /// Stable workload identifier used for cgroup naming.
        workload_id: Uuid,
        /// Limits applied before clone3.
        limits: ResourceLimits,
    },
    /// Adopt an existing persistent cgroup only after exact identity and
    /// kernel resource-limit readback. This operation never launches a process.
    InspectWorkloadCgroup {
        /// Durable workload identifier; cgroup name is derived internally.
        workload_id: Uuid,
        /// Immutable resource limits from the authoritative workload record.
        limits: ResourceLimits,
    },
    /// Create the workload cgroup or safely adopt an existing exact-match cgroup.
    /// Caller must hold a current durable launch permit before requesting this.
    EnsureWorkloadCgroup {
        /// Durable workload identifier; cgroup name is derived internally.
        workload_id: Uuid,
        /// Immutable resource limits from the authoritative workload record.
        limits: ResourceLimits,
    },
    /// Kill every process in the exact UUID-derived workload cgroup. Caller must
    /// hold a current stop/reconciliation fence and verify desired state first.
    StopWorkloadCgroup {
        /// Durable workload identifier; cgroup name is derived internally.
        workload_id: Uuid,
        /// Immutable resource limits used to verify the existing cgroup.
        limits: ResourceLimits,
    },
    /// Ask the agent to leave its blocking IPC loop.
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentResponse {
    pub version: u16,
    pub request_id: Uuid,
    pub result: Result<AgentResponseBody, AgentError>,
}

/// Typed response bodies returned over the private agent channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentResponseBody {
    /// Agent is alive and single-threaded.
    Pong {
        /// Number of OS threads in the agent process.
        thread_count: usize,
    },
    /// A namespace child completed and was reaped.
    NamespaceProbe(NamespaceProbeReport),
    /// A disposable mount namespace completed and every mount was explicitly torn down.
    MountNamespaceProbe(MountNamespaceProbeReport),
    /// A process was attached to its cgroup at clone time and all resources were removed.
    CgroupLifecycleProbe(CgroupLifecycleProbeReport),
    /// Persistent workload cgroup was safely opened and inspected or prepared.
    WorkloadCgroupInspection(WorkloadCgroupInspectionReport),
    /// Shutdown has been accepted.
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceProbeReport {
    /// PID as observed by the agent in the initial PID namespace.
    pub host_pid: u32,
    /// Child exit status; zero means the namespace identity checks passed.
    pub exit_code: i32,
    /// Time from clone3 to successful reap, in milliseconds.
    pub elapsed_ms: u64,
    /// Namespaces requested and verified by the child.
    pub verified_namespaces: Vec<String>,
    /// UID and GID observed inside the new user namespace.
    pub namespace_uid: u32,
    /// GID observed inside the new user namespace.
    pub namespace_gid: u32,
}


/// Evidence returned by a successful P08 namespace-local mount lifecycle probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountNamespaceProbeReport {
    /// PID as observed in the initial PID namespace.
    pub host_pid: u32,
    /// Mount namespace identity, such as `mnt:[402653xxxx]`.
    pub mount_namespace: String,
    /// Time from clone3 to successful child reap, in milliseconds.
    pub elapsed_ms: u64,
    /// Filesystem types mounted and explicitly unmounted.
    pub mounted_filesystems: Vec<String>,
    /// Number of broker-approved volume mounts exercised.
    pub volume_mounts: usize,
    /// Whether the root OverlayFS mount was read-only.
    pub read_only_root: bool,
    /// True only when the child exited after completing reverse-order unmounts.
    pub cleanup_completed: bool,
}


/// Evidence returned by a successful P09 cgroup v2 lifecycle probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CgroupLifecycleProbeReport {
    /// Stable workload identifier used for the temporary cgroup.
    pub workload_id: Uuid,
    /// PID as observed in the agent's initial PID namespace.
    pub host_pid: u32,
    /// Cgroup relative name used for the operation.
    pub cgroup_name: String,
    /// CPU, memory, PID and optional I/O controllers enabled for workloads.
    pub enabled_controllers: Vec<String>,
    /// True only when cgroup.procs contained host_pid before child release.
    pub placed_in_cgroup_before_release: bool,
    /// True only when the kernel reported frozen=1 and then frozen=0 for the gated child.
    pub freeze_thaw_verified: bool,
    /// True only when cgroup.kill terminated a second child and the subtree became empty.
    pub kill_verified: bool,
    /// Verified namespaces entered by the child.
    pub verified_namespaces: Vec<String>,
    /// Whether group-wide OOM handling was read back as enabled.
    pub memory_oom_group: bool,
    /// Hard memory limit read back from the kernel.
    pub memory_max_bytes: u64,
    /// Memory high threshold read back from the kernel, or `None` for unlimited.
    pub memory_high_bytes: Option<u64>,
    /// Swap limit read back from the kernel.
    pub memory_swap_max_bytes: u64,
    /// CPU quota in microseconds read back from the kernel.
    pub cpu_quota_us: u64,
    /// CPU period in microseconds read back from the kernel.
    pub cpu_period_us: u64,
    /// CPU weight read back from the kernel.
    pub cpu_weight: u64,
    /// PID limit read back from the kernel.
    pub pids_max: u64,
    /// CPU usage observed after the child exited.
    pub cpu_usage_usec: u64,
    /// Memory OOM kill counter observed after the child exited.
    pub oom_kill_events: u64,
    /// PID controller max event counter observed after the child exited.
    pub pids_max_events: u64,
    /// Number of tasks remaining after the child exited.
    pub pids_current_after_exit: u64,
    /// True only when cgroup.events reported unpopulated and the cgroup directory was removed.
    pub cleanup_completed: bool,
    /// Time from cgroup creation through verified cleanup.
    pub elapsed_ms: u64,
}

/// Read-only evidence obtained while reopening a persisted workload cgroup.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadCgroupInspectionReport {
    /// Durable workload UUID.
    pub workload_id: Uuid,
    /// Canonical UUID-derived cgroup name.
    pub cgroup_name: String,
    /// Whether the kernel reports one or more tasks in the subtree.
    pub populated: bool,
    /// True when this operation created the cgroup rather than adopting it.
    pub created: bool,
    /// True when this operation issued cgroup.kill and verified an empty subtree.
    pub terminated: bool,
    /// At most 64 verified current process identities; larger cgroups fail closed.
    pub processes: Vec<HostProcessIdentity>,
    /// Current task count from pids.current.
    pub pids_current: u64,
    /// Kernel-read-back hard memory limit.
    pub memory_max_bytes: u64,
    /// Kernel-read-back memory high threshold.
    pub memory_high_bytes: Option<u64>,
    /// Kernel-read-back swap limit.
    pub memory_swap_max_bytes: u64,
    /// Kernel-read-back CPU quota and period.
    pub cpu_quota_us: u64,
    /// Kernel-read-back CPU period.
    pub cpu_period_us: u64,
    /// Kernel-read-back CPU weight.
    pub cpu_weight: u64,
    /// Kernel-read-back PID limit.
    pub pids_max: u64,
    /// Group-wide OOM policy read-back.
    pub memory_oom_group: bool,
}

/// Typed failure returned by the private execution agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentError {
    /// Stable machine-readable reason.
    pub code: String,
    /// Diagnostic safe for broker logs.
    pub message: String,
}

impl AgentError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

pub(crate) fn request(operation: AgentOperation) -> AgentRequest {
    AgentRequest { version: AGENT_PROTOCOL_VERSION, request_id: Uuid::new_v4(), operation }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_request_round_trips_with_stable_version_and_id() {
        let request = request(AgentOperation::Ping);
        let encoded = serde_json::to_vec(&request).expect("serialize request");
        let decoded: AgentRequest = serde_json::from_slice(&encoded).expect("deserialize request");
        assert_eq!(decoded.version, AGENT_PROTOCOL_VERSION);
        assert_eq!(decoded.request_id, request.request_id);
        assert!(matches!(decoded.operation, AgentOperation::Ping));
        let id = Uuid::new_v4();
        let inspect = request(AgentOperation::InspectWorkloadCgroup { workload_id: id, limits: ResourceLimits::default() });
        let encoded = serde_json::to_vec(&inspect).expect("serialize inspect request");
        let decoded: AgentRequest = serde_json::from_slice(&encoded).expect("deserialize inspect request");
        assert!(matches!(decoded.operation, AgentOperation::InspectWorkloadCgroup { workload_id, .. } if workload_id == id));
        for operation in [
            AgentOperation::EnsureWorkloadCgroup { workload_id: id, limits: ResourceLimits::default() },
            AgentOperation::StopWorkloadCgroup { workload_id: id, limits: ResourceLimits::default() },
        ] {
            let encoded = serde_json::to_vec(&request(operation)).unwrap();
            let decoded: AgentRequest = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded.version, AGENT_PROTOCOL_VERSION);
        }
    }

    #[test]
    fn protocol_rejects_unknown_operation_and_unknown_fields() {
        let unknown_operation = br#"{"version":1,"request_id":"00000000-0000-4000-8000-000000000001","operation":{"kind":"run_arbitrary","data":{}}}"#;
        assert!(serde_json::from_slice::<AgentRequest>(unknown_operation).is_err());

        let unknown_field = br#"{"version":1,"request_id":"00000000-0000-4000-8000-000000000001","operation":{"kind":"ping"},"extra":true}"#;
        assert!(serde_json::from_slice::<AgentRequest>(unknown_field).is_err());
    }
}
