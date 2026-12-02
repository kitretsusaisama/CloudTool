//! Single-threaded Linux execution agent used behind the privileged broker.
//!
//! The agent is a separate process from the Tokio-based broker. This is a
//! deliberate safety boundary: Kiri's `clone3`-without-`CLONE_VM` execution
//! path requires a single-threaded caller. The P06 implementation exposes
//! only a namespace lifecycle probe; it does not launch tenant workloads.

#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "linux")]
mod client;
#[cfg(target_os = "linux")]
mod executor;
#[cfg(target_os = "linux")]
mod protocol;
#[cfg(target_os = "linux")]
mod server;

#[cfg(target_os = "linux")]
pub use client::{AgentClientError, AgentProcess};
#[cfg(target_os = "linux")]
pub use protocol::{AgentError, AgentOperation, AgentResponseBody, CgroupLifecycleProbeReport, MountNamespaceProbeReport, NamespaceProbeReport, WorkloadCgroupInspectionReport};
#[cfg(target_os = "linux")]
pub use server::run_from_fds;

/// Delegated cgroup directory descriptor expected after broker FD handoff.
#[cfg(target_os = "linux")]
pub const AGENT_CGROUP_FD: i32 = 197;
/// Agent IPC descriptor expected after the broker's `dup2` handoff.
#[cfg(target_os = "linux")]
pub const AGENT_IPC_FD: i32 = 198;
