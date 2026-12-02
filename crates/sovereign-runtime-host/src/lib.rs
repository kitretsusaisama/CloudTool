//! Host-side runtime capability and namespace primitives.
//!
//! This crate exposes read-only Linux host evidence and safe user-namespace
//! map primitives. P06 process creation lives in the separate, single-threaded
//! runtime agent; workload side effects remain gated until rootfs, cgroups,
//! network and recovery phases are implemented.

#![deny(missing_docs)]

#[cfg(target_os = "linux")]
mod capabilities;
#[cfg(target_os = "linux")]
mod userns;
#[cfg(target_os = "linux")]
mod process_identity;
#[cfg(target_os = "linux")]
mod recovery;

#[cfg(target_os = "linux")]
pub use capabilities::inspect_host_capabilities;
#[cfg(target_os = "linux")]
pub use userns::{
    apply_user_namespace_mapping, parse_subid_ranges, plan_user_namespace_mapping,
    SubIdRange, TargetProcess, UserNamespaceMappingError,
};

#[cfg(target_os = "linux")]
pub use process_identity::{inspect_process_identity, open_verified_process, parse_proc_stat_start_time, parse_unified_cgroup_path, verify_process_identity, HostProcessIdentity, ProcessIdentityError};

#[cfg(target_os = "linux")]
pub use recovery::{plan_recovery, restart_backoff, RecoveryAction, RecoveryDesiredState, RecoveryInput, RecoveryObservedState};

/// Error returned when a host capability operation is unavailable on this OS.
#[derive(Debug, thiserror::Error)]
pub enum HostRuntimeError {
    /// The native runtime currently requires a Linux host.
    #[error("Sovereign native host runtime is supported only on Linux")]
    UnsupportedPlatform,
}

/// Return an error on non-Linux systems rather than reporting false capability.
#[cfg(not(target_os = "linux"))]
pub fn inspect_host_capabilities() -> Result<sovereign_runtime_api::HostCapabilities, HostRuntimeError> {
    Err(HostRuntimeError::UnsupportedPlatform)
}
