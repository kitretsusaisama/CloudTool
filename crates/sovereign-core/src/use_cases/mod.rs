// The use cases. V0 ships the deploy + health + rollback use cases;
// backup, secrets, etc. land in their respective feature phases.
//
// Every use case takes `&AppState` (the DI container from
// `sovereign_core::state`) so the same code runs in the CLI, the
// TUI, and (V1) the control-plane HTTP server.

pub mod auto_rollback;
pub mod automation;
pub mod backup;
pub mod cloud;
pub mod deploy;
pub mod health;
pub mod metrics;
pub mod migrate;
pub mod optimize;
pub mod orchestrator;
pub mod preview;
pub mod recover;
pub mod reconcile;
pub mod restore;
pub mod retention;
pub mod rollback;
pub mod secret;
pub mod server;
pub mod update;
pub mod cert_issuance;
pub mod domain_verify;
pub mod disk;
pub mod logs;
pub mod exec;
pub use orchestrator::{EngineStatus, Readiness, ReadinessReason};
#[cfg(test)]
pub(crate) mod test_store;
