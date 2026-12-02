//! Stable, transport-neutral contracts for the Sovereign native runtime.
//!
//! This crate contains no host operations and no privileged code. It is safe
//! to depend on from the control plane, CLI, broker and test tooling.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod capabilities;
mod protocol;
mod userns;
mod workload;

pub use capabilities::*;
pub use protocol::*;
pub use userns::*;
pub use workload::*;

/// Crate version, kept distinct from the wire protocol version.
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
