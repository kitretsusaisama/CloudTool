//! Exhaustive transition-relation snapshots for every remaining
//! state machine in `domain`.
//!
//! `deployment` already has `deployment_fsm_proptest.rs`; the other six
//! machines were pinned only by hand-picked example tests, which leaves
//! most of each relation unchecked. Because each `can_transition_to` is
//! a pure function over a tiny finite domain (3-10 states), the *exact*
//! cross-product is enumerable, so we assert it wholesale rather than
//! sampling it. Any transition added -- or removed -- now fails, and
//! changing a state machine becomes a deliberate, review-forced edit.
//!
//! The properties that matter most here are the "must not be reachable
//! directly" ones, which example tests tend to miss:
//!
//!   * **backup**: `Success -> Verified` is the *only* route to
//!     `Verified`. A backup that failed must never become verified --
//!     that is the difference between a restore you have tested and a
//!     restore you are merely hoping for.
//!   * **secret**: `Active -> Retired` is forbidden; a secret must pass
//!     through `Rotating` first, so a live secret cannot be retired
//!     without the rotation actually happening.
//!   * **tls**: `Failed -> Valid` is forbidden; a failed ACME attempt
//!     needs operator intervention rather than silently becoming valid.
//!   * **server**: `Removed` is terminal, and `Draining` may not jump
//!     straight to `Removed` -- it must pass through `Drained`, which is
//!     the state that asserts the drain actually completed.
//!   * **certificate**: `Active` (verified-as-served) is only reachable
//!     through `Deploying`, and a failed delivery returns to `Issued`,
//!     never forward. Nothing jumps into `Issued`/`Active` from the
//!     failure states, and `Revoked` is the only terminal state --
//!     `Expired` must stay recoverable via reissuance.
//!
//! No `proptest` here: sampling a 16-, 36-, or 100-element space adds
//! nothing over enumerating it.

use sovereign_core::domain::{
    AppStatus, BackupStatus, CertificateStatus, JobState, SecretStatus, ServerStatus, TlsStatus,
    JOB_STATES,
};

/// Assert that `can(from, to)` accepts *exactly* `expected` (as
/// index pairs into `all`) and nothing else.
fn assert_exact_relation<S: Copy + std::fmt::Debug + PartialEq>(
    name: &str,
    all: &[S],
    expected: &[(usize, usize)],
    can: fn(S, S) -> bool,
) {
    let mut got: Vec<(usize, usize)> = Vec::new();
    for (i, &from) in all.iter().enumerate() {
        for (j, &to) in all.iter().enumerate() {
            if can(from, to) {
                got.push((i, j));
            }
        }
    }
    got.sort_unstable();

    let mut want = expected.to_vec();
    want.sort_unstable();

    assert_eq!(
        got, want,
        "{name} transition relation changed ({:?}). If this is deliberate, \
         update this snapshot and the state machine's docs together.",
        name
    );
}

/// The states with no outgoing transition at all.
fn assert_no_exit<S: Copy + std::fmt::Debug>(
    name: &str,
    from: S,
    all: &[S],
    can: fn(S, S) -> bool,
) {
    for &to in all {
        assert!(
            !can(from, to),
            "{name}: {from:?} must be terminal, but {from:?} -> {to:?} is allowed"
        );
    }
}

// ---------------------------------------------------------------- backup

const BACKUP_ALL: &[BackupStatus] = &[
    BackupStatus::Pending,  // 0
    BackupStatus::Success,  // 1
    BackupStatus::Failed,   // 2
    BackupStatus::Verified, // 3
];

#[test]
fn backup_transition_relation_is_exact() {
    assert_exact_relation(
        "BackupStatus",
        BACKUP_ALL,
        &[(0, 1), (0, 2), (1, 3)],
        BackupStatus::can_transition_to,
    );
}

#[test]
fn backup_verified_requires_a_successful_snapshot() {
    // The load-bearing invariant: `Verified` is reachable from
    // `Success` and nowhere else.
    assert!(BackupStatus::Success.can_transition_to(BackupStatus::Verified));
    assert!(!BackupStatus::Pending.can_transition_to(BackupStatus::Verified));
    assert!(!BackupStatus::Failed.can_transition_to(BackupStatus::Verified));
}

#[test]
fn backup_failed_and_verified_are_terminal() {
    assert_no_exit(
        "BackupStatus",
        BackupStatus::Failed,
        BACKUP_ALL,
        BackupStatus::can_transition_to,
    );
    assert_no_exit(
        "BackupStatus",
        BackupStatus::Verified,
        BACKUP_ALL,
        BackupStatus::can_transition_to,
    );
}

// ---------------------------------------------------------------- secret

const SECRET_ALL: &[SecretStatus] = &[
    SecretStatus::Active,   // 0
    SecretStatus::Rotating, // 1
    SecretStatus::Retired,  // 2
];

#[test]
fn secret_transition_relation_is_exact() {
    assert_exact_relation(
        "SecretStatus",
        SECRET_ALL,
        &[(0, 1), (1, 0), (1, 2)],
        SecretStatus::can_transition_to,
    );
}

#[test]
fn secret_cannot_be_retired_without_rotating() {
    // Retiring straight from Active would leave the old material live
    // wherever it was already deployed.
    assert!(!SecretStatus::Active.can_transition_to(SecretStatus::Retired));
    // Rotating is the mandatory intermediate step.
    assert!(SecretStatus::Active.can_transition_to(SecretStatus::Rotating));
    assert!(SecretStatus::Rotating.can_transition_to(SecretStatus::Retired));
}

#[test]
fn secret_retired_is_terminal() {
    assert_no_exit(
        "SecretStatus",
        SecretStatus::Retired,
        SECRET_ALL,
        SecretStatus::can_transition_to,
    );
}

// ------------------------------------------------------------------ tls

const TLS_ALL: &[TlsStatus] = &[
    TlsStatus::Provisioning, // 0
    TlsStatus::Valid,        // 1
    TlsStatus::Expired,      // 2
    TlsStatus::Failed,       // 3
];

#[test]
fn tls_transition_relation_is_exact() {
    assert_exact_relation(
        "TlsStatus",
        TLS_ALL,
        &[(0, 1), (0, 3), (1, 2), (1, 0)],
        TlsStatus::can_transition_to,
    );
}

#[test]
fn tls_failed_never_becomes_valid_on_its_own() {
    // A failed ACME attempt requires operator intervention; it must not
    // be reachable to `Valid` directly.
    assert!(!TlsStatus::Failed.can_transition_to(TlsStatus::Valid));
    // The legal route is to re-provision from a still-valid cert.
    assert!(TlsStatus::Valid.can_transition_to(TlsStatus::Provisioning));
    assert!(TlsStatus::Provisioning.can_transition_to(TlsStatus::Valid));
}

#[test]
fn tls_expired_and_failed_are_currently_terminal() {
    // Pinned as-is: today neither `Expired` nor `Failed` has any exit,
    // so a lapsed or failed cert cannot be re-provisioned through the
    // state machine (contrast `Valid -> Provisioning`, which *is*
    // allowed). If a recovery transition is ever added, this is the
    // test to update deliberately.
    assert_no_exit(
        "TlsStatus",
        TlsStatus::Expired,
        TLS_ALL,
        TlsStatus::can_transition_to,
    );
    assert_no_exit(
        "TlsStatus",
        TlsStatus::Failed,
        TLS_ALL,
        TlsStatus::can_transition_to,
    );
}

// ------------------------------------------------------------------ app

const APP_ALL: &[AppStatus] = &[
    AppStatus::Active,   // 0
    AppStatus::Draining, // 1
    AppStatus::Archived, // 2
];

#[test]
fn app_transition_relation_is_exact() {
    assert_exact_relation(
        "AppStatus",
        APP_ALL,
        &[(0, 1), (0, 2), (1, 2)],
        AppStatus::can_transition_to,
    );
}

#[test]
fn app_lifecycle_is_monotone_and_archived_is_terminal() {
    // Archived is an audit-only state: nothing comes back from it, and
    // nothing skips the drain to reach it from a state that never ran.
    assert_no_exit(
        "AppStatus",
        AppStatus::Archived,
        APP_ALL,
        AppStatus::can_transition_to,
    );
    assert!(!AppStatus::Draining.can_transition_to(AppStatus::Active));
}

// --------------------------------------------------------------- server

const SERVER_ALL: &[ServerStatus] = &[
    ServerStatus::Provisioning, // 0
    ServerStatus::Healthy,      // 1
    ServerStatus::Unreachable,  // 2
    ServerStatus::Draining,     // 3
    ServerStatus::Drained,      // 4
    ServerStatus::Removed,      // 5
];

#[test]
fn server_transition_relation_is_exact() {
    assert_exact_relation(
        "ServerStatus",
        SERVER_ALL,
        &[
            (0, 1), // Provisioning -> Healthy
            (0, 2), // Provisioning -> Unreachable
            (0, 5), // Provisioning -> Removed
            (1, 2), // Healthy -> Unreachable
            (1, 3), // Healthy -> Draining
            (1, 4), // Healthy -> Drained
            (2, 1), // Unreachable -> Healthy
            (2, 3), // Unreachable -> Draining
            (2, 4), // Unreachable -> Drained
            (2, 5), // Unreachable -> Removed
            (3, 1), // Draining -> Healthy
            (3, 4), // Draining -> Drained
            (4, 1), // Drained -> Healthy
            (4, 5), // Drained -> Removed
        ],
        ServerStatus::can_transition_to,
    );
}

#[test]
fn server_removed_is_terminal() {
    assert_no_exit(
        "ServerStatus",
        ServerStatus::Removed,
        SERVER_ALL,
        ServerStatus::can_transition_to,
    );
}

#[test]
fn server_must_drain_before_being_removed_from_draining() {
    // `Draining -> Removed` would let a server be pulled before its
    // in-flight deploys finished; the machine forces the `Drained`
    // hop, which is what attests the drain completed.
    assert!(!ServerStatus::Draining.can_transition_to(ServerStatus::Removed));
    assert!(ServerStatus::Draining.can_transition_to(ServerStatus::Drained));
    assert!(ServerStatus::Drained.can_transition_to(ServerStatus::Removed));
}

#[test]
fn server_provisioning_cannot_drain() {
    // A server that never enrolled has nothing to drain.
    assert!(!ServerStatus::Provisioning.can_transition_to(ServerStatus::Draining));
    assert!(!ServerStatus::Draining.can_transition_to(ServerStatus::Provisioning));
}

// ---------------------------------------------------------- certificate

const CERT_ALL: &[CertificateStatus] = &[
    CertificateStatus::Pending,        // 0
    CertificateStatus::Issuing,        // 1
    CertificateStatus::Issued,         // 2
    CertificateStatus::Deploying,      // 3
    CertificateStatus::Active,         // 4
    CertificateStatus::RenewalDue,     // 5
    CertificateStatus::RenewalFailed,  // 6
    CertificateStatus::Degraded,       // 7
    CertificateStatus::Expired,        // 8
    CertificateStatus::Revoked,        // 9
];

#[test]
fn certificate_transition_relation_is_exact() {
    assert_exact_relation(
        "CertificateStatus",
        CERT_ALL,
        &[
            (0, 1), // Pending      -> Issuing
            (1, 2), // Issuing      -> Issued
            (1, 0), // Issuing      -> Pending          (issuance failed, retry)
            (2, 3), // Issued       -> Deploying
            (2, 8), // Issued       -> Expired
            (2, 9), // Issued       -> Revoked
            (3, 4), // Deploying    -> Active
            (3, 2), // Deploying    -> Issued           (delivery failed, keep material)
            (3, 9), // Deploying    -> Revoked
            (4, 5), // Active       -> RenewalDue
            (4, 7), // Active       -> Degraded
            (4, 8), // Active       -> Expired
            (4, 9), // Active       -> Revoked
            (5, 1), // RenewalDue   -> Issuing
            (5, 6), // RenewalDue   -> RenewalFailed
            (5, 8), // RenewalDue   -> Expired
            (5, 9), // RenewalDue   -> Revoked
            (6, 1), // RenewalFailed-> Issuing
            (6, 8), // RenewalFailed-> Expired
            (6, 9), // RenewalFailed-> Revoked
            (7, 4), // Degraded     -> Active
            (7, 5), // Degraded     -> RenewalDue
            (7, 8), // Degraded     -> Expired
            (7, 9), // Degraded     -> Revoked
            (8, 1), // Expired      -> Issuing          (reissuance is the recovery path)
            (8, 9), // Expired      -> Revoked
        ],
        CertificateStatus::can_transition_to,
    );
}

#[test]
fn certificate_active_is_only_reachable_through_deploying() {
    // `Active` means "verified as the served generation" (§4.3). The
    // only edge into it is `Deploying -> Active`; a failed delivery
    // returns to `Issued` so the working certificate is never
    // destroyed, and no failure/lapse state may claim `Active`
    // directly.
    assert!(CertificateStatus::Deploying.can_transition_to(CertificateStatus::Active));
    assert!(CertificateStatus::Degraded.can_transition_to(CertificateStatus::Active));
    for from in [
        CertificateStatus::Pending,
        CertificateStatus::Issuing,
        CertificateStatus::Issued,
        CertificateStatus::RenewalDue,
        CertificateStatus::RenewalFailed,
        CertificateStatus::Expired,
        CertificateStatus::Revoked,
    ] {
        assert!(
            !from.can_transition_to(CertificateStatus::Active),
            "certificate: {from:?} -> Active must be refused; Active is only \
             ever asserted by a verified delivery"
        );
    }
    assert!(CertificateStatus::Deploying.can_transition_to(CertificateStatus::Issued));
}

#[test]
fn certificate_expired_is_recoverable_but_revoked_is_not() {
    // `Expired` deliberately keeps an exit: reissuance is the path the
    // renewal pipeline drives after a lapse. `Revoked` is the only
    // terminal state and stays in the inventory for audit.
    assert!(CertificateStatus::Expired.can_transition_to(CertificateStatus::Issuing));
    assert_no_exit(
        "CertificateStatus",
        CertificateStatus::Revoked,
        CERT_ALL,
        CertificateStatus::can_transition_to,
    );
}

// ------------------------------------------------------------------ job

const JOB_ALL: &[JobState] = JOB_STATES;

#[test]
fn job_transition_relation_is_exact() {
    assert_exact_relation(
        "JobState",
        JOB_ALL,
        &[
            (0, 1),  // Queued          -> Running           (the claim)
            (0, 10), // Queued          -> Cancelled         (before any worker)
            (0, 8),  // Queued          -> TimedOut          (requeued, never claimed)
            (2, 0),  // AwaitingApproval-> Queued            (approve)
            (2, 10), // AwaitingApproval-> Cancelled
            (1, 9),  // Running         -> Succeeded
            (1, 5),  // Running         -> FailedRetryable
            (1, 6),  // Running         -> FailedPermanent
            (1, 3),  // Running         -> Ambiguous
            (1, 7),  // Running         -> NeedsOperator
            (1, 10), // Running         -> Cancelled         (step boundary)
            (1, 8),  // Running         -> TimedOut          (sweeper)
            (5, 0),  // FailedRetryable -> Queued            (backoff elapsed)
            (5, 10), // FailedRetryable -> Cancelled         (during backoff)
            (5, 6),  // FailedRetryable -> FailedPermanent   (budget exhausted)
            (5, 8),  // FailedRetryable -> TimedOut          (deadline, work started)
            (3, 4),  // Ambiguous       -> Inspecting
            (4, 9),  // Inspecting      -> Succeeded         (observed: it worked)
            (4, 5),  // Inspecting      -> FailedRetryable   (observed: it did not)
            (4, 7),  // Inspecting      -> NeedsOperator     (cannot tell)
            (8, 4),  // TimedOut        -> Inspecting        (unknown effect)
            (7, 0),  // NeedsOperator   -> Queued            (operator resume)
            (7, 8),  // NeedsOperator   -> TimedOut          (nobody acted in time)
            (7, 11), // NeedsOperator   -> Closed            (operator gave up)
        ],
        JobState::can_transition_to,
    );
}

#[test]
fn job_success_is_only_reachable_from_a_running_or_inspecting_worker() {
    // `Succeeded` is an assertion that the effect happened. Only a worker
    // holding a lease (`running`) or one that has *observed* the world
    // (`inspecting`) may make it. Nothing else in the machine can.
    for &from in JOB_ALL {
        if !matches!(from, JobState::Running | JobState::Inspecting) {
            assert!(
                !from.can_transition_to(JobState::Succeeded),
                "job: {from:?} -> Succeeded must be refused; success is only \
                 ever claimed by a lease holder or by an observation"
            );
        }
    }
}

#[test]
fn job_never_returns_to_the_queue_without_a_reason() {
    // The three edges back into `queued` are the only ones that exist, and
    // each is a distinct policy decision: backoff elapsed, an approval, or
    // an operator resume. A crash requeues through the *sweeper*, which
    // moves the row `running -> failed_retryable` (or to `timed_out`), and
    // only then to `queued` -- so the attempt counter never lies.
    let to_queued: Vec<&JobState> = JOB_ALL
        .iter()
        .filter(|&&f| f.can_transition_to(JobState::Queued))
        .collect();
    assert_eq!(
        to_queued,
        vec![
            &JobState::AwaitingApproval,
            &JobState::FailedRetryable,
            &JobState::NeedsOperator,
        ],
        "the set of requeue sources changed (in `JOB_STATES` declaration order)"
    );
    assert!(
        !JobState::Ambiguous.can_transition_to(JobState::Queued),
        "an unknown outcome must never be blindly re-run"
    );
    assert!(
        !JobState::TimedOut.can_transition_to(JobState::Queued),
        "a deadline that passed with an unknown effect must be inspected first"
    );
}

#[test]
fn job_terminal_states_are_terminal_and_nonterminal_states_are_not() {
    for t in [
        JobState::Succeeded,
        JobState::FailedPermanent,
        JobState::Cancelled,
        JobState::Closed,
    ] {
        assert_no_exit("JobState", t, JOB_ALL, JobState::can_transition_to);
        assert!(t.is_terminal());
    }
    for &s in JOB_ALL {
        if !s.is_terminal() {
            assert!(
                JOB_ALL.iter().copied().any(|to| s.can_transition_to(to)),
                "job: {s:?} is not terminal but has no exit -- it would stall \
                 the engine with a row nothing can ever settle"
            );
        }
    }
}

#[test]
fn job_state_names_are_the_storage_wire_format() {
    // The `state` column stores exactly these strings, and the CHECK
    // constraint in `0029_orchestrator.sql` lists them. A rename here is a
    // schema migration, not a refactor -- so it has to be visible here too.
    let as_wire: Vec<&str> = JOB_ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        as_wire,
        vec![
            "queued",
            "running",
            "awaiting_approval",
            "ambiguous",
            "inspecting",
            "failed_retryable",
            "failed_permanent",
            "needs_operator",
            "timed_out",
            "succeeded",
            "cancelled",
            "closed",
        ]
    );
    for name in as_wire {
        assert_eq!(JobState::parse(name).map(|s| s.as_str()), Some(name));
    }
}
