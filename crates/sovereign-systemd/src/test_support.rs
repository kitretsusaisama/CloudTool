// Test-only helpers shared by this crate's unit tests.
//
// Cargo runs `#[test]`s in parallel threads within one process and
// the process environment is global, so a test that sets
// `SOVEREIGN_APP_BASE_DIR` / `SOVEREIGN_PORT_LOCK_FILE` can race a
// sibling test that reads the same var (observed as flaky failures
// in `native::tests::app_dir_paths`). Every test that touches an
// env var must hold this lock for its whole read/write/restore
// cycle.

use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Guard for sync `#[test]` bodies. Recovers from poisoning so a
/// panicking test does not cascade into unrelated failures.
pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
