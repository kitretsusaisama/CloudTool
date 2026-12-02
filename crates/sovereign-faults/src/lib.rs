//! Compile-time gated fault-injection points.
//!
//! Production builds compile every call to [`at`] into a no-op. The parser and
//! process-control code exist only when the `fault-injection` feature is enabled.

/// Fault point names are stable identifiers used by the process-kill matrix.
pub const DEPLOY_AFTER_LEASE: &str = "deploy.after_lease";
pub const DEPLOY_AFTER_CREATE: &str = "deploy.after_container_create";
pub const DEPLOY_AFTER_HEALTH: &str = "deploy.after_health";
pub const DEPLOY_AFTER_ROUTE_PUSH: &str = "deploy.after_route_push";
pub const DEPLOY_AFTER_SETTLE: &str = "deploy.after_settle";
pub const ROLLBACK_AFTER_STOP: &str = "rollback.after_stop";
pub const ROLLBACK_AFTER_POINTER: &str = "rollback.after_pointer";
pub const WEBHOOK_AFTER_INBOX: &str = "webhook.after_inbox_insert";
pub const JOB_AFTER_CHECKPOINT: &str = "job.after_checkpoint";
pub const BACKUP_AFTER_SNAPSHOT: &str = "backup.after_snapshot";

/// Trigger a named fault point.
///
/// With `fault-injection`, `SOVEREIGN_FAULT_AT` is a comma-separated list of
/// `point=pause:<milliseconds>` or `point=crash` rules. A bare point pauses
/// for 60 seconds. Without the feature this function is an inline no-op and
/// does not read the environment.
#[cfg(not(feature = "fault-injection"))]
#[inline(always)]
pub fn at(_point: &'static str) {}

#[cfg(feature = "fault-injection")]
mod enabled {
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::OnceLock;
    use std::time::Duration;

    #[derive(Clone, Copy, Debug)]
    enum Action {
        Pause(u64),
        Crash,
    }

    static PLAN: OnceLock<HashMap<String, Action>> = OnceLock::new();

    fn parse_plan() -> HashMap<String, Action> {
        let raw = std::env::var("SOVEREIGN_FAULT_AT").unwrap_or_default();
        let mut plan = HashMap::new();
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (name, action) = match item.split_once('=') {
                Some((name, action)) => (name.trim(), action.trim()),
                None => (item, "pause:60000"),
            };
            if name.is_empty() || name.len() > 96 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') {
                continue;
            }
            let parsed = if action == "crash" {
                Some(Action::Crash)
            } else if let Some(ms) = action.strip_prefix("pause:").and_then(|v| v.parse::<u64>().ok()) {
                Some(Action::Pause(ms.min(600_000)))
            } else {
                None
            };
            if let Some(parsed) = parsed {
                plan.insert(name.to_string(), parsed);
            }
        }
        plan
    }

    pub(super) fn at(point: &'static str) {
        let plan = PLAN.get_or_init(parse_plan);
        match plan.get(point).copied() {
            None => {}
            Some(Action::Crash) => {
                eprintln!("fault: {point} crash");
                let _ = std::io::stderr().flush();
                std::process::abort();
            }
            Some(Action::Pause(ms)) => {
                eprintln!("fault: {point} paused");
                let _ = std::io::stderr().flush();
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
    }
}

#[cfg(feature = "fault-injection")]
pub fn at(point: &'static str) {
    enabled::at(point)
}

#[cfg(test)]
mod tests {
    #[test]
    fn point_names_are_stable() {
        let names = [
            super::DEPLOY_AFTER_LEASE,
            super::DEPLOY_AFTER_CREATE,
            super::DEPLOY_AFTER_HEALTH,
            super::DEPLOY_AFTER_ROUTE_PUSH,
            super::DEPLOY_AFTER_SETTLE,
            super::ROLLBACK_AFTER_STOP,
            super::ROLLBACK_AFTER_POINTER,
            super::WEBHOOK_AFTER_INBOX,
            super::JOB_AFTER_CHECKPOINT,
            super::BACKUP_AFTER_SNAPSHOT,
        ];
        let mut sorted = names.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len());
    }

    #[test]
    fn disabled_fault_point_is_inert() {
        // This test is also run in default CI; the call must remain inert.
        #[cfg(not(feature = "fault-injection"))]
        super::at(super::DEPLOY_AFTER_LEASE);
    }
}
