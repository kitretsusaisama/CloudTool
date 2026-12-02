//! cgroup v2 resource enforcement and workload lifecycle primitives.
//!
//! The manager accepts only a pre-provisioned, empty cgroup-v2 delegation root.
//! It never changes the host-wide cgroup mount, never writes arbitrary PIDs to
//! `cgroup.procs`, and never falls back to best-effort process killing. Child
//! processes must be created directly in the returned workload cgroup using
//! `clone3(CLONE_INTO_CGROUP)` in the dedicated single-threaded runtime agent.

#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "linux")]
mod manager;

#[cfg(target_os = "linux")]
pub use manager::{
    AppliedResourceLimits, BlockDeviceId, CgroupError, CgroupEvents, CgroupManager, CgroupPressure,
    CgroupSnapshot, CpuStats, IoDeviceStats, MemoryEvents, PidsEvents,
    WorkloadCgroup,
};

/// The default cgroup subtree created by the Sovereign systemd/package setup.
pub const DEFAULT_CGROUP_ROOT: &str = "/sys/fs/cgroup/sovereign";
