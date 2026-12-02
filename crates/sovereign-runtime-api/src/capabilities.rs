use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Result state of a host capability probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    /// Probe established that the capability is available.
    Available,
    /// Probe established that the capability is unavailable.
    Unavailable,
    /// The kernel or policy blocked the probe.
    Blocked,
    /// The probe could not safely determine the state.
    Unknown,
}

/// One capability result with compact evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityEvidence {
    /// Probe result.
    pub state: ProbeState,
    /// Short, non-sensitive evidence such as errno or a controller name.
    pub evidence: String,
}

/// Kernel and host identity used to interpret capability results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostIdentity {
    /// Operating system; currently `linux` for supported reports.
    pub os: String,
    /// Machine architecture.
    pub architecture: String,
    /// Kernel release.
    pub kernel_release: String,
    /// Effective user id of the probing process.
    pub effective_uid: u32,
    /// Effective group id of the probing process.
    pub effective_gid: u32,
    /// Whether the probing process has effective uid zero.
    pub running_as_root: bool,
}

/// Cgroup v2 controller visibility and delegation evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CgroupCapabilities {
    /// Whether a unified cgroup v2 hierarchy is mounted.
    pub v2_mounted: bool,
    /// Controllers advertised by the current cgroup.
    pub available_controllers: Vec<String>,
    /// Controllers enabled for children of the current cgroup.
    pub enabled_for_children: Vec<String>,
    /// Whether the broker can open `cgroup.procs` for writing in its cgroup.
    pub current_cgroup_writable: bool,
}

/// Security mechanism visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityCapabilities {
    /// Effective Linux capabilities indexed by canonical name.
    pub effective_capabilities: BTreeMap<String, bool>,
    /// Seccomp mode from `/proc/self/status`.
    pub seccomp_mode: Option<u32>,
    /// `NoNewPrivs` state of the probing broker process.
    pub no_new_privileges: bool,
    /// Active Linux Security Modules reported by the kernel.
    pub active_lsms: Vec<String>,
    /// Maximum user namespace count sysctl, when readable.
    pub max_user_namespaces: Option<u64>,
    /// `kernel.unprivileged_userns_clone`, when available.
    pub unprivileged_userns_clone: Option<bool>,
}

/// Read-only snapshot of Linux host capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCapabilities {
    /// Unix timestamp in milliseconds when the report was generated.
    pub generated_at_unix_ms: u64,
    /// Host identity.
    pub host: HostIdentity,
    /// Namespaces, syscalls, filesystems, security and networking by name.
    pub probes: BTreeMap<String, CapabilityEvidence>,
    /// Cgroup controller state.
    pub cgroups: CgroupCapabilities,
    /// Security feature state.
    pub security: SecurityCapabilities,
    /// Human-readable limitations detected during inspection.
    pub warnings: Vec<String>,
}
