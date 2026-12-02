//! Privileged local broker for Sovereign native runtime operations.
//!
//! Protocol v1 intentionally exposes only ping, capability inspection and
//! user-namespace map validation. It does not yet expose arbitrary process
//! execution, mount, network or filesystem operations.

#![deny(missing_docs)]

#[cfg(target_os = "linux")]
pub mod server;
