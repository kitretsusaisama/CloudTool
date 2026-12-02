// Retention report (W4). `audit_event` is deliberately absent: the
// append-only trigger makes it immutable evidence, and deleting audit
// rows is an architecture decision (archive-then-drop), not a
// retention-policy tweak.

use serde::{Deserialize, Serialize};

use super::backup::BackupScope;
use super::timestamp::Timestamp;

/// Backup retention policy per scope (Phase 10.4).
///
/// Dictates pruning rules:
/// - `keep_last`: keep at least N most recent sets for this scope.
/// - `older_than`: delete sets created earlier than this timestamp.
/// - Strict invariant: never delete a set that is the ONLY verified set in its scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupRetentionPolicy {
    pub scope: Option<BackupScope>,
    pub keep_last: Option<u32>,
    pub older_than: Option<Timestamp>,
}

impl Default for BackupRetentionPolicy {
    fn default() -> Self {
        Self {
            scope: None,
            keep_last: Some(7),
            older_than: None,
        }
    }
}

/// How many rows a retention sweep removed from each bounded-growth
/// table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionReport {
    pub app_metric: u64,
    pub notifier_event: u64,
    pub join_token: u64,
    pub certificate_operations: u64,
    pub update_history: u64,
    pub login_failure: u64,
    /// Terminal `job` rows. Every scheduled tick materializes one, so an
    /// engine that never pruned would grow the table by the second — the
    /// audit rows those jobs wrote stay, per the note above.
    pub orchestrator_job: u64,
    /// Inbound webhook deliveries dedupe rows.
    pub event_inbox: u64,
}

impl RetentionReport {
    pub fn total(&self) -> u64 {
        self.app_metric
            + self.notifier_event
            + self.join_token
            + self.certificate_operations
            + self.update_history
            + self.login_failure
            + self.orchestrator_job
            + self.event_inbox
    }
}
