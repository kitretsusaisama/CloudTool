//! Test-only helpers shared by the unit tests in this binary.
//!
//! ## Why this exists
//!
//! Cargo runs `#[test]`s in parallel threads within one process, and
//! the process environment is global. Tests that read or write
//! `SOVEREIGN_PASSPHRASE`, `SOVEREIGN_MASTER_KEY_PATH`,
//! `SOVEREIGN_AGENT_HOME`, `XDG_CONFIG_HOME`, ... can therefore race
//! each other and produce flaky failures (the login-migrate smoke
//! test was failing under `cargo test --workspace` but passing in
//! isolation because another test cleared `SOVEREIGN_PASSPHRASE`
//! underneath it).
//!
//! Every test that touches an environment variable must hold the
//! lock returned by [`env_lock`] (async tests) or [`env_lock_sync`]
//! (sync tests) for the whole read/write/restore cycle.
//!
//! Both flavors guard the *same* mutex, so sync and async tests
//! exclude each other too. The sync flavor uses
//! `tokio::sync::Mutex::blocking_lock`, which is safe here because
//! sync `#[test]` bodies do not run inside a Tokio runtime.

use tokio::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

/// Guard for async tests: hold across `.await` points.
pub(crate) async fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().await
}

/// Guard for sync `#[test]` bodies. Do not call from async context
/// (Tokio panics there); use [`env_lock`] instead.
pub(crate) fn env_lock_sync() -> MutexGuard<'static, ()> {
    ENV_LOCK.blocking_lock()
}
