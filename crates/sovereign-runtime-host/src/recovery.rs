//! Pure restart and boot-recovery decisions. This module never performs process
//! creation, signals, cgroup mutation, or database writes.
use std::time::Duration;
use sovereign_runtime_api::RestartPolicy;

/// Desired lifecycle state consumed by the recovery planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDesiredState { Running, Stopped }

/// Last durable lifecycle observation consumed by the recovery planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryObservedState { Unknown, Creating, Running, Stopping, Stopped, Failed, Orphaned }

/// Input evidence for one fenced reconciliation decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryInput<'a> {
    /// Desired state from the durable workload record.
    pub desired: RecoveryDesiredState,
    /// Last durable observed state.
    pub observed: RecoveryObservedState,
    /// Whether a durable PID/start-time/boot identity is recorded at all.
    pub persisted_process_identity_present: bool,
    /// True only after PID, start-time, boot ID, PID namespace and cgroup proof.
    pub process_identity_verified: bool,
    /// Whether the persisted process identity is from this host boot.
    pub process_boot_matches: bool,
    /// True only when the host agent observed ENOENT for this exact PID after
    /// confirming the host boot ID; permission errors and malformed procfs are not absence.
    pub process_missing: bool,
    /// True when the UUID-derived workload cgroup contains any process that is
    /// not the persisted, verified workload process. Unknown processes are never adopted.
    pub unregistered_process_present: bool,
    /// Whether a complete durable write-ahead launch attempt exists.
    pub launch_attempt_present: bool,
    /// Whether a host assignment is still authoritative.
    pub assignment_current: bool,
    /// Restart policy embedded in the immutable admitted workload spec.
    pub restart_policy: &'a RestartPolicy,
    /// Number of restart attempts already durably recorded.
    pub restart_count: u32,
    /// Last observed exit status, if available.
    pub exit_code: Option<i32>,
}

/// Safe action for a caller that already owns the current reconciliation fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Persist a stopped observation; no process exists to stop.
    MarkStopped,
    /// Adopt and supervise the exact verified process; do not launch a duplicate.
    AdoptVerifiedProcess,
    /// Initial launch has never been attempted; RestartPolicy applies only after
    /// the first process attempt has actually occurred.
    StartInitialProcess,
    /// A launch was durably prepared before a crash. Inspect its cgroup and
    /// attempt marker before deciding whether to adopt, fail, or retry.
    InspectInFlightLaunch,
    /// Stop a verified process because durable desired state is stopped.
    StopVerifiedProcess,
    /// Restart is permitted by policy; delay must be persisted before retry.
    RestartAfter(Duration),
    /// Process evidence conflicts with the durable record; quarantine for investigation.
    QuarantineIdentityMismatch,
    /// Persisted process identity is from a previous kernel boot and can be
    /// cleared under the current database fence before applying desired state.
    ClearPreviousBootIdentity,
    /// Host assignment is missing, stale or from a different host generation.
    WaitForAuthoritativeAssignment,
    /// Restart policy exhausted or forbids this restart.
    MarkFailed,
}

/// Calculate a bounded exponential restart delay. Jitter is intentionally added
/// by the fleet scheduler, not this deterministic policy function.
pub fn restart_backoff(restart_count: u32, maximum: Duration) -> Duration {
    let exponent = restart_count.min(16);
    let seconds = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
    Duration::from_secs(seconds).min(maximum)
}

/// Decide what should happen after a host boot or reconciler restart. Invalid or
/// missing identity is never permission to kill a PID or adopt a cgroup.
pub fn plan_recovery(input: RecoveryInput<'_>) -> RecoveryAction {
    if !input.assignment_current { return RecoveryAction::WaitForAuthoritativeAssignment; }
    if input.unregistered_process_present { return RecoveryAction::QuarantineIdentityMismatch; }
    if input.persisted_process_identity_present && !input.process_identity_verified {
        if !input.process_boot_matches { return RecoveryAction::ClearPreviousBootIdentity; }
        if !input.process_missing || input.unregistered_process_present {
            return RecoveryAction::QuarantineIdentityMismatch;
        }
        // A verified ENOENT plus an empty workload cgroup proves the recorded
        // process is gone; apply restart policy below rather than treating it
        // as an identity conflict. Procfs permission errors are not ENOENT.
    }
    if input.observed == RecoveryObservedState::Creating {
        return if input.launch_attempt_present { RecoveryAction::InspectInFlightLaunch }
        else { RecoveryAction::QuarantineIdentityMismatch };
    }
    if input.process_identity_verified && !input.process_boot_matches {
        return RecoveryAction::QuarantineIdentityMismatch;
    }
    match input.desired {
        RecoveryDesiredState::Stopped => {
            if input.process_identity_verified { RecoveryAction::StopVerifiedProcess }
            else { RecoveryAction::MarkStopped }
        }
        RecoveryDesiredState::Running => {
            if input.process_identity_verified { return RecoveryAction::AdoptVerifiedProcess; }
            if input.observed == RecoveryObservedState::Unknown && !input.persisted_process_identity_present {
                return RecoveryAction::StartInitialProcess;
            }
            let permitted = match input.restart_policy {
                RestartPolicy::Never => false,
                RestartPolicy::Always => true,
                RestartPolicy::OnFailure(max) => input.exit_code.is_none_or(|code| code != 0)
                    && max.is_none_or(|limit| input.restart_count < limit),
            };
            if permitted {
                RecoveryAction::RestartAfter(restart_backoff(input.restart_count, Duration::from_secs(300)))
            } else {
                RecoveryAction::MarkFailed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_process_is_adopted_not_duplicated() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Running, persisted_process_identity_present: true, process_identity_verified: true, process_boot_matches: true, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::Always, restart_count: 0, exit_code: None }), RecoveryAction::AdoptVerifiedProcess);
    }

    #[test]
    fn stopped_intent_never_starts_process() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Stopped, observed: RecoveryObservedState::Unknown, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: false, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::Always, restart_count: 0, exit_code: None }), RecoveryAction::MarkStopped);
    }

    #[test]
    fn stale_assignment_blocks_side_effects() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Unknown, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: false, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: false, restart_policy: &RestartPolicy::Always, restart_count: 0, exit_code: None }), RecoveryAction::WaitForAuthoritativeAssignment);
    }

    #[test]
    fn first_launch_is_allowed_even_when_restart_policy_is_never() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Unknown, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: true, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::Never, restart_count: 0, exit_code: None }), RecoveryAction::StartInitialProcess);
    }

    #[test]
    fn crash_during_creation_requires_attempt_inspection_not_duplicate_launch() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Creating, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: true, process_missing: false, unregistered_process_present: false, launch_attempt_present: true, assignment_current: true, restart_policy: &RestartPolicy::Always, restart_count: 0, exit_code: None }), RecoveryAction::InspectInFlightLaunch);
    }

    #[test]
    fn retry_exhaustion_is_enforced_and_backoff_is_capped() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Failed, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: false, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::OnFailure(Some(2)), restart_count: 2, exit_code: Some(1) }), RecoveryAction::MarkFailed);
        assert_eq!(restart_backoff(20, Duration::from_secs(45)), Duration::from_secs(45));
    }

    #[test]
    fn on_failure_retries_unknown_exit_after_host_reboot() {
        assert!(matches!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Orphaned, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: false, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::OnFailure(Some(3)), restart_count: 1, exit_code: None }), RecoveryAction::RestartAfter(_)));
    }

    #[test]
    fn previous_boot_identity_is_cleared_before_any_restart_or_stop() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Running, persisted_process_identity_present: true, process_identity_verified: false, process_boot_matches: false, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::Always, restart_count: 0, exit_code: None }), RecoveryAction::ClearPreviousBootIdentity);
    }

    #[test]
    fn unverified_same_boot_pid_is_quarantined_not_signalled() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Stopped, observed: RecoveryObservedState::Running, persisted_process_identity_present: true, process_identity_verified: false, process_boot_matches: true, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::Always, restart_count: 0, exit_code: None }), RecoveryAction::QuarantineIdentityMismatch);
    }

    #[test]
    fn always_restarts_unknown_after_boot_with_bounded_delay() {
        assert_eq!(plan_recovery(RecoveryInput { desired: RecoveryDesiredState::Running, observed: RecoveryObservedState::Unknown, persisted_process_identity_present: false, process_identity_verified: false, process_boot_matches: false, process_missing: false, unregistered_process_present: false, launch_attempt_present: false, assignment_current: true, restart_policy: &RestartPolicy::Always, restart_count: 1, exit_code: None }), RecoveryAction::RestartAfter(Duration::from_secs(2)));
    }

    #[test]
    fn verified_missing_pid_and_empty_cgroup_follow_restart_policy() {
        assert!(matches!(plan_recovery(RecoveryInput {
            desired: RecoveryDesiredState::Running,
            observed: RecoveryObservedState::Running,
            persisted_process_identity_present: true,
            process_identity_verified: false,
            process_boot_matches: true,
            process_missing: true,
            unregistered_process_present: false,
            launch_attempt_present: false,
            assignment_current: true,
            restart_policy: &RestartPolicy::Always,
            restart_count: 0,
            exit_code: None,
        }), RecoveryAction::RestartAfter(_)));
    }

    #[test]
    fn unregistered_process_in_workload_cgroup_is_quarantined() {
        assert_eq!(plan_recovery(RecoveryInput {
            desired: RecoveryDesiredState::Running,
            observed: RecoveryObservedState::Running,
            persisted_process_identity_present: false,
            process_identity_verified: false,
            process_boot_matches: true,
            process_missing: false,
            unregistered_process_present: true,
            launch_attempt_present: false,
            assignment_current: true,
            restart_policy: &RestartPolicy::Always,
            restart_count: 0,
            exit_code: None,
        }), RecoveryAction::QuarantineIdentityMismatch);
    }

    #[test]
    fn creating_without_durable_attempt_is_quarantined() {
        assert_eq!(plan_recovery(RecoveryInput {
            desired: RecoveryDesiredState::Running,
            observed: RecoveryObservedState::Creating,
            persisted_process_identity_present: false,
            process_identity_verified: false,
            process_boot_matches: true,
            process_missing: false,
            unregistered_process_present: false,
            launch_attempt_present: false,
            assignment_current: true,
            restart_policy: &RestartPolicy::Always,
            restart_count: 0,
            exit_code: None,
        }), RecoveryAction::QuarantineIdentityMismatch);
    }

}
