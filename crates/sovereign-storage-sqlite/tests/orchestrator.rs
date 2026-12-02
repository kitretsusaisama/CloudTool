// The orchestrator's durable state, tested where the invariants are actually
// enforced: the SQLite adapter.
//
// The domain FSM says which transitions are *legal*. These tests say what
// happens when a worker, a sweeper and a restart all act on the same row at
// once — which is the part a table of booleans cannot prove.
//
// Three shapes show up in almost every test here:
//
//   * an acquire is one statement. If it were two, the window between them
//     is where two workers both believe they own the job.
//   * a stale fence is an *answer*, not an error. The whole point of the
//     fence is that the evicted worker's writes do not land, so "0 rows
//     changed" has to be reported as `Stale` and never retried.
//   * due jobs are claimed in `not_before` order, so tests that care which
//     job a worker gets give each one a distinct `not_before` rather than
//     relying on submit order (which shares a wall-clock second).

use sovereign_core::domain::{
    AuditKind, AuditQuery, CatchupPolicy, ErrorClass, Job, JobId, JobState, NewJob, NewSchedule,
    Schedule, ScheduleId, Timestamp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::jobs::{Fenced, JobPort, Settlement};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

/// A base clock far from 0 so `now + N` never collides with a NULL column.
/// `updated_at` uses the real wall clock; no assertion here depends on it.
const T: i64 = 1_700_000_000;

fn at(secs: i64) -> Timestamp {
    Timestamp(T + secs)
}

async fn fresh() -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SqliteState::open_in_memory_named(&format!("orch-{n}"))
        .await
        .expect("open in-memory")
}

fn one_shot(kind: &str, created_by: &str) -> NewJob {
    NewJob::new(kind, created_by)
}

async fn submit(s: &SqliteState, new: NewJob) -> Job {
    s.submit_job(new).await.expect("submit_job")
}

async fn row_of(s: &SqliteState, id: JobId) -> Job {
    s.get_job(id)
        .await
        .expect("get_job")
        .expect("the job exists")
}

async fn state_of(s: &SqliteState, id: JobId) -> JobState {
    row_of(s, id).await.state
}

async fn claimed(s: &SqliteState, owner: &str, lease: i64, now: Timestamp) -> Job {
    s.claim_job(owner, lease, now)
        .await
        .expect("claim_job")
        .expect("a job was due")
        .job
}

async fn schedule_row(s: &SqliteState, id: ScheduleId) -> Schedule {
    s.list_schedules()
        .await
        .expect("list_schedules")
        .into_iter()
        .find(|x| x.id == id)
        .expect("the schedule exists")
}

/// Every job audit payload written against one job.
async fn job_rows(s: &SqliteState, id: JobId, kind: &str) -> Vec<serde_json::Value> {
    s.query_audit(AuditQuery {
        kind: Some(AuditKind::Job),
        target: Some(format!("job:{kind}:{id}")),
        limit: 1000,
        ..Default::default()
    })
    .await
    .expect("query_audit")
    .into_iter()
    .map(|e| e.payload)
    .collect()
}

fn mentions_to(rows: &[serde_json::Value], to: &str) -> bool {
    rows.iter()
        .any(|p| p.get("to") == Some(&serde_json::json!(to)))
}

// --- submission ------------------------------------------------------------

#[tokio::test]
async fn a_repeated_idempotency_key_returns_the_same_job() {
    let s = fresh().await;
    let first = submit(
        &s,
        one_shot("deploy", "user:alice").idempotent("commit:abc123"),
    ).await;
    let again = submit(
        &s,
        one_shot("deploy", "user:alice").idempotent("commit:abc123"),
    ).await;
    assert_eq!(first.id, again.id, "a retried trigger must not queue twice");
    assert_eq!(
        s.list_jobs(None, Some("deploy"), 100)
            .await
            .unwrap()
            .len(),
        1,
        "and must not create a second row either"
    );
}

#[tokio::test]
async fn job_metrics_snapshot_aggregates_registered_kind_without_loading_job_rows() {
    let s = fresh().await;
    submit(&s, one_shot("deploy", "user:alice")).await;
    submit(&s, one_shot("deploy", "user:bob")).await;
    submit(&s, one_shot("backup.create", "user:alice")).await;

    // Exactly one deploy moves into flight; the second remains queued.
    s.claim_job("metrics-worker", 30, Timestamp::now())
        .await
        .expect("claim for metrics fixture")
        .expect("one due job");

    let snapshot = s.metrics_for_kind("deploy").await.expect("aggregate metrics query");
    assert_eq!(snapshot.count(JobState::Queued), 1);
    assert_eq!(snapshot.count(JobState::Running), 1);
    assert_eq!(snapshot.in_flight(), 1);
    assert!(snapshot.oldest_queued_at.is_some());

    let missing = s.metrics_for_kind("not-registered").await.expect("empty aggregate");
    assert_eq!(missing.count(JobState::Queued), 0);
    assert_eq!(missing.in_flight(), 0);
    assert!(missing.oldest_queued_at.is_none());
}

#[tokio::test]
async fn a_submission_is_recorded_before_the_caller_is_answered() {
    // Invariant I1: the durable row *is* the acceptance.
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    let rows = job_rows(&s, job.id, "deploy").await;
    assert!(
        rows.iter()
            .any(|p| p.get("state").is_some() && p.get("attempt").is_none()),
        "the submit must leave a job audit row: {rows:?}"
    );
}

#[tokio::test]
async fn a_duplicate_submission_is_recorded_as_a_denial() {
    let s = fresh().await;
    let new = one_shot("deploy", "user:alice").idempotent("commit:def456");
    let first = submit(&s, new.clone()).await;
    submit(&s, new).await;
    let rows = job_rows(&s, first.id, "deploy").await;
    assert!(
        rows.iter()
            .any(|p| p.get("duplicate") == Some(&serde_json::json!(true))),
        "the fold-onto-existing decision must be visible: {rows:?}"
    );
}

#[tokio::test]
async fn an_approval_gated_job_starts_parked_and_unclaimable() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice").awaiting_approval()).await;
    assert_eq!(job.state, JobState::AwaitingApproval);
    // The claim edge starts at `queued`, so approval is a real transition
    // rather than a flag the engine forgets to check.
    assert!(s.claim_job("w1", 30, at(0)).await.unwrap().is_none());
}

// --- acquiring -------------------------------------------------------------

#[tokio::test]
async fn a_claim_moves_the_job_bumps_the_fence_and_charges_an_attempt() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice").scoped("app:1")).await;
    let claim = s
        .claim_job("worker-1", 30, at(0))
        .await
        .unwrap()
        .expect("the job is due");
    assert_eq!(claim.job.id, job.id);
    assert_eq!(claim.job.state, JobState::Running);
    assert_eq!(claim.fencing_token, 1, "the first acquire makes fence 1");
    assert_eq!(claim.job.fencing_token, claim.fencing_token);
    assert_eq!(claim.job.attempt, 1, "an attempt is counted when it starts");
    assert_eq!(claim.lease_expires_at, at(30));
    assert_eq!(claim.job.lease_owner.as_deref(), Some("worker-1"));
}

#[tokio::test]
async fn nothing_is_claimable_before_its_not_before() {
    let s = fresh().await;
    submit(&s, one_shot("certs.renew", "operator").not_before(at(60))).await;
    assert!(s.claim_job("w1", 30, at(0)).await.unwrap().is_none());
    assert!(
        s.claim_job("w1", 30, at(60)).await.unwrap().is_some(),
        "and becomes claimable exactly at the slot"
    );
}

#[tokio::test]
async fn two_workers_never_get_the_same_job() {
    let s = fresh().await;
    let a = submit(&s, one_shot("deploy", "operator").scoped("app:a")).await;
    let b = submit(&s, one_shot("deploy", "operator").scoped("app:b")).await;
    let first = claimed(&s, "w1", 30, at(0)).await;
    let second = claimed(&s, "w2", 30, at(0)).await;
    assert_ne!(first.id, second.id);
    assert!([first.id, second.id].contains(&a.id) && [first.id, second.id].contains(&b.id));
    assert!(
        s.claim_job("w3", 30, at(0)).await.unwrap().is_none(),
        "and there is nothing left for the third"
    );
}

#[tokio::test]
async fn one_scope_holds_one_live_job() {
    // Invariant I3, enforced by the claim predicate rather than by an
    // in-process lock that a second worker would not honor.
    let s = fresh().await;
    let deploy = submit(
        &s,
        one_shot("deploy", "operator").scoped("app:7").not_before(at(0)),
    ).await;
    let rollback = submit(
        &s,
        one_shot("rollback", "operator")
            .scoped("app:7")
            .not_before(at(1)),
    ).await;
    let taken = claimed(&s, "w1", 30, at(0)).await;
    assert_eq!(taken.id, deploy.id);
    assert!(
        s.claim_job("w2", 30, at(1)).await.unwrap().is_none(),
        "the rollback must wait: deploy racing rollback on one app is the \
         bug this scope exists to stop"
    );

    s.settle_job(
        deploy.id,
        1,
        Settlement::succeeded("engine", None),
    )
    .await
    .unwrap();
    let second = claimed(&s, "w2", 30, at(1)).await;
    assert_eq!(second.id, rollback.id, "the scope freed up");
}

#[tokio::test]
async fn an_inspection_is_an_acquire_not_an_attempt() {
    // `ambiguous -> inspecting` needs a lease, and an observation must not
    // spend the retry budget — otherwise a slow external system consumes
    // attempts a job never made.
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator").attempts(2)).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    assert_eq!(
        s.settle_job(
            job.id,
            claim.fencing_token,
            Settlement::ambiguous("engine", "the docker daemon timed out"),
        )
        .await
        .unwrap(),
        Fenced::Applied
    );
    assert_eq!(state_of(&s, job.id).await, JobState::Ambiguous);

    let insp = s
        .claim_inspection("w1", 30, at(1))
        .await
        .unwrap()
        .expect("the ambiguous row is inspectable");
    assert_eq!(insp.job.state, JobState::Inspecting);
    assert_eq!(insp.job.attempt, 1, "an inspection is not another try");
    assert_eq!(insp.fencing_token, 2, "but it is still an acquire");

    s.settle_job(
        job.id,
        insp.fencing_token,
        Settlement::succeeded("inspector", Some(serde_json::json!({"observed": "landed"}))),
    )
    .await
    .unwrap();
    assert_eq!(state_of(&s, job.id).await, JobState::Succeeded);
}

// --- fencing ---------------------------------------------------------------

#[tokio::test]
async fn a_stale_fencing_token_is_answered_stale_and_writes_nothing() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator")).await;
    let lost = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    assert_eq!(lost.fencing_token, 1);

    // w1 pauses past its lease; the sweeper reclaims and re-fences it.
    assert_eq!(s.reclaim_expired_leases(at(60)).await.unwrap(), vec![job.id]);
    let current = row_of(&s, job.id).await;
    assert_eq!(current.fencing_token, 2);
    assert_eq!(current.state, JobState::FailedRetryable);

    // The zombie worker now reports success with the fence it was given.
    let answer = s
        .settle_job(
            job.id,
            lost.fencing_token,
            Settlement::succeeded("w1", Some(serde_json::json!({"done": true}))),
        )
        .await
        .unwrap();
    assert_eq!(answer, Fenced::Stale);
    assert!(!answer.is_applied());
    let after = row_of(&s, job.id).await;
    assert_eq!(
        after.state,
        JobState::FailedRetryable,
        "a stale write must not move the row at all"
    );
    assert!(after.result_json.is_none(), "nor write its result");
}

#[tokio::test]
async fn progress_writes_cas_on_the_fence_and_keep_params() {
    let s = fresh().await;
    let job = submit(
        &s,
        one_shot("retention.prune", "operator").params(serde_json::json!({"keep": 7})),
    ).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    let progress = serde_json::json!({"step": 3, "pruned": 41});
    assert!(s
        .save_checkpoint(job.id, claim.fencing_token, &progress)
        .await
        .unwrap()
        .is_applied());

    let row = row_of(&s, job.id).await;
    assert_eq!(
        row.progress(),
        Some(progress.clone()),
        "progress round-trips"
    );
    assert_eq!(
        row.params(),
        Some(serde_json::json!({"keep": 7})),
        "writing progress must not destroy the parameters the next attempt \
         needs in order to resume"
    );

    // Somebody else owns it now.
    s.reclaim_expired_leases(at(3600)).await.unwrap();
    assert_eq!(
        s.save_checkpoint(job.id, claim.fencing_token, &serde_json::json!({"step": 9}))
            .await
            .unwrap(),
        Fenced::Stale
    );
    assert_eq!(
        row_of(&s, job.id).await.progress(),
        Some(progress.clone()),
        "the stale write changed nothing"
    );
}

#[tokio::test]
async fn a_renewed_lease_is_persisted_not_just_returned() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    assert!(s
        .renew_lease(job.id, claim.fencing_token, 60, at(20))
        .await
        .unwrap()
        .is_applied());
    assert_eq!(
        row_of(&s, job.id).await.lease_expires_at,
        Some(at(80)),
        "a renewal that is rolled back is a lease that expires while its \
         holder believes it was extended"
    );
    // A stale fence cannot extend anybody else's lease.
    assert_eq!(
        s.renew_lease(job.id, 99, 60, at(20)).await.unwrap(),
        Fenced::Stale
    );
}

#[tokio::test]
async fn settling_releases_the_lease_and_the_scope() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator").scoped("app:9")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    s.settle_job(
        job.id,
        claim.fencing_token,
        Settlement::permanent("engine", ErrorClass::Permanent, "bad image reference"),
    )
    .await
    .unwrap();
    let row = row_of(&s, job.id).await;
    assert_eq!(row.state, JobState::FailedPermanent);
    assert!(row.lease_owner.is_none() && row.lease_expires_at.is_none());
    assert_eq!(row.error_class, Some(ErrorClass::Permanent));
    assert!(row.state.is_terminal(), "a verdict, not a pause");
    // The scope is free again even though this job will never run again.
    let next = submit(
        &s,
        one_shot("deploy", "operator").scoped("app:9").not_before(at(1)),
    ).await;
    assert_eq!(claimed(&s, "w2", 30, at(1)).await.id, next.id);
}

#[tokio::test]
async fn a_retryable_settlement_must_say_when_to_retry() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    let mut set = Settlement::retryable("engine", at(10), ErrorClass::Retryable, "busy");
    set.not_before = None;
    let err = s
        .settle_job(job.id, claim.fencing_token, set)
        .await
        .expect_err("a retryable with no backoff instant is a hot loop");
    assert!(
        matches!(err, AppError::Validation(_)),
        "expected validation, got {err}"
    );
    assert_eq!(state_of(&s, job.id).await, JobState::Running);
}

#[tokio::test]
async fn the_schema_refuses_a_leased_state_without_a_lease() {
    // The adapter is not the only writer that will ever exist (a restore, a
    // doctor repair, a future migration), so the invariant is a CHECK.
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator")).await;
    s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    let err = sqlx::query("UPDATE job SET lease_owner = NULL WHERE id = ?")
        .bind(job.id.as_uuid())
        .execute(s.pool())
        .await
        .expect_err("running with no owner must be unrepresentable");
    assert!(
        err.to_string().contains("CHECK") || err.to_string().contains("constraint"),
        "expected a constraint failure, got {err}"
    );
}

// --- cancellation and the operator surface ---------------------------------

#[tokio::test]
async fn cancelling_a_queued_job_ends_it_at_once() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    assert_eq!(
        s.request_cancel(job.id, "user:alice").await.unwrap(),
        JobState::Cancelled
    );
    assert_eq!(state_of(&s, job.id).await, JobState::Cancelled);
    assert!(s.claim_job("w1", 30, at(0)).await.unwrap().is_none());
}

#[tokio::test]
async fn cancelling_a_running_job_only_asks() {
    // A cancel cannot reach into an external call already in flight. The
    // flag is the whole story, and the worker performs the edge.
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    assert_eq!(
        s.request_cancel(job.id, "user:alice").await.unwrap(),
        JobState::Running,
        "still running"
    );
    let row = row_of(&s, job.id).await;
    assert!(row.cancel_requested);
    assert_eq!(row.state, JobState::Running);

    s.settle_job(job.id, claim.fencing_token, Settlement::cancelled("w1"))
        .await
        .unwrap();
    assert_eq!(state_of(&s, job.id).await, JobState::Cancelled);
}

#[tokio::test]
async fn a_terminal_job_cannot_be_cancelled_again() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    s.request_cancel(job.id, "user:alice").await.unwrap();
    let err = s
        .request_cancel(job.id, "user:alice")
        .await
        .expect_err("there is nothing left to stop");
    assert!(
        matches!(err, AppError::InvalidTransition(_, _, _)),
        "got {err}"
    );
    // And the repeat request wrote no second audit decision.
    let rows = job_rows(&s, job.id, "deploy").await;
    assert_eq!(
        rows.iter()
            .filter(|p| p.get("cancel_requested") == Some(&serde_json::json!(true)))
            .count(),
        1,
        "{rows:?}"
    );
}

#[tokio::test]
async fn an_operator_may_not_touch_a_leased_job() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    let err = s
        .operator_transition(job.id, JobState::Cancelled, "operator")
        .await
        .expect_err("the worker holds it");
    assert!(
        matches!(err, AppError::InvalidTransition(_, _, _)),
        "expected an invalid transition, got {err}"
    );
}

#[tokio::test]
async fn approving_a_gated_job_makes_it_real_work() {
    let s = fresh().await;
    let gated = submit(&s, one_shot("deploy", "user:alice").awaiting_approval()).await;
    let approved = s
        .operator_transition(gated.id, JobState::Queued, "operator")
        .await
        .unwrap();
    assert_eq!(approved.state, JobState::Queued);
    assert_eq!(claimed(&s, "w1", 30, at(0)).await.id, gated.id);
}

#[tokio::test]
async fn resuming_a_parked_job_requeues_and_closing_it_ends() {
    let s = fresh().await;
    let parked = submit(&s, one_shot("routes.reconcile", "operator").scoped("glo:routes")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    s.settle_job(
        parked.id,
        claim.fencing_token,
        Settlement::needs_operator("w1", "the proxy rejected the config"),
    )
    .await
    .unwrap();
    assert_eq!(state_of(&s, parked.id).await, JobState::NeedsOperator);

    let resumed = s
        .operator_transition(parked.id, JobState::Queued, "operator")
        .await
        .unwrap();
    assert_eq!(resumed.state, JobState::Queued);
    assert!(resumed.not_before.is_none(), "a requeue clears the pause");

    // Park it again, then let the operator give up on it.
    let again = s.claim_job("w2", 30, at(1)).await.unwrap().unwrap();
    assert_eq!(again.job.id, parked.id);
    s.settle_job(
        parked.id,
        again.fencing_token,
        Settlement::needs_operator("w2", "still rejected"),
    )
    .await
    .unwrap();
    let closed = s
        .operator_transition(parked.id, JobState::Closed, "operator")
        .await
        .unwrap();
    assert_eq!(closed.state, JobState::Closed);
    assert!(closed.state.is_terminal());
}

#[tokio::test]
async fn a_cancelled_job_is_never_resumed() {
    // Resuming would run work a human explicitly stopped, and the flag is
    // the evidence that they did.
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    s.request_cancel(job.id, "user:alice").await.unwrap();
    let err = s
        .operator_transition(job.id, JobState::Queued, "operator")
        .await
        .expect_err("cancelled is terminal");
    assert!(
        matches!(err, AppError::InvalidTransition(_, _, _)),
        "expected an invalid transition, got {err}"
    );

    // The same flag refuses a resume from a state that *is* resumable: the
    // job asked to stop, so nothing may quietly requeue it.
    let running = submit(&s, one_shot("health.probe", "user:alice").not_before(at(1))).await;
    let claim = s.claim_job("w1", 30, at(1)).await.unwrap().unwrap();
    assert_eq!(claim.job.id, running.id);
    s.request_cancel(running.id, "user:alice").await.unwrap();
    s.settle_job(
        running.id,
        claim.fencing_token,
        Settlement::needs_operator("w1", "stuck"),
    )
    .await
    .unwrap();
    let err = s
        .operator_transition(running.id, JobState::Queued, "operator")
        .await
        .expect_err("a cancel outranks a resume");
    assert!(
        matches!(err, AppError::Validation(_)),
        "expected validation, got {err}"
    );
}

// --- sweeping --------------------------------------------------------------

#[tokio::test]
async fn an_expired_lease_is_requeued_charged_and_refenced() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator").attempts(3)).await;
    s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    assert_eq!(s.reclaim_expired_leases(at(40)).await.unwrap(), vec![job.id]);

    let row = row_of(&s, job.id).await;
    assert_eq!(row.state, JobState::FailedRetryable);
    assert_eq!(row.attempt, 1, "the abandoned try was charged at claim");
    assert_eq!(row.fencing_token, 2, "and the next owner gets a new fence");
    assert!(row.lease_owner.is_none());
    let due = row.not_before.expect("a requeue waits");
    assert!(
        due > at(40),
        "re-claiming instantly re-creates whatever condition killed the worker"
    );

    // Only the sweeper's rearm moves it back into the queue.
    assert!(s.claim_job("w2", 30, due).await.unwrap().is_none());
    assert_eq!(s.rearm_retryables(due).await.unwrap(), vec![job.id]);
    let again = s.claim_job("w2", 30, due).await.unwrap().unwrap();
    assert_eq!(again.job.attempt, 2);
    assert_eq!(again.fencing_token, 3);
}

#[tokio::test]
async fn crashing_cannot_evade_the_attempt_budget() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator").attempts(1)).await;
    s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    s.reclaim_expired_leases(at(40)).await.unwrap();
    let row = row_of(&s, job.id).await;
    assert_eq!(
        row.state,
        JobState::FailedPermanent,
        "one attempt, used; a crash is not a way to get another"
    );
    assert_eq!(row.error_class, Some(ErrorClass::Permanent));
}

#[tokio::test]
async fn a_dead_lease_holds_its_scope_until_the_sweep() {
    // The acquire ignores lease expiry precisely so this holds: a dead
    // worker's job cannot run in parallel with its own replacement.
    let s = fresh().await;
    let dead = submit(
        &s,
        one_shot("deploy", "operator").scoped("app:5").not_before(at(0)),
    ).await;
    let waiting = submit(
        &s,
        one_shot("deploy", "operator")
            .scoped("app:5")
            .not_before(at(1)),
    ).await;
    s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    assert!(
        s.claim_job("w2", 30, at(3600)).await.unwrap().is_none(),
        "an expired lease still occupies the scope"
    );

    s.reclaim_expired_leases(at(3601)).await.unwrap();
    let due = row_of(&s, dead.id).await.not_before.expect("backoff");
    s.rearm_retryables(due).await.unwrap();
    let taken = s
        .claim_job("w2", 30, due)
        .await
        .unwrap()
        .expect("one of them is claimable");
    let other = if taken.job.id == dead.id {
        waiting.id
    } else {
        dead.id
    };
    assert!(
        s.claim_job("w3", 30, due).await.unwrap().is_none(),
        "and only one: the scope is held"
    );
    s.settle_job(
        taken.job.id,
        taken.fencing_token,
        Settlement::succeeded("engine", None),
    )
    .await
    .unwrap();
    assert_eq!(claimed(&s, "w3", 30, due).await.id, other);
}

#[tokio::test]
async fn a_passed_deadline_splits_on_whether_work_started() {
    let s = fresh().await;
    let started = submit(
        &s,
        one_shot("deploy", "operator")
            .deadline(at(10))
            .not_before(at(0)),
    ).await;
    let never_ran = submit(
        &s,
        one_shot("routes.reconcile", "operator")
            .deadline(at(10))
            .not_before(at(1)),
    ).await;

    let claim = s.claim_job("w1", 3600, at(0)).await.unwrap().unwrap();
    assert_eq!(claim.job.id, started.id);
    s.settle_job(
        started.id,
        claim.fencing_token,
        Settlement::retryable("w1", at(1), ErrorClass::Retryable, "busy"),
    )
    .await
    .unwrap();
    assert_eq!(row_of(&s, never_ran.id).await.attempt, 0);

    let expired = s.expire_deadlines(at(11)).await.unwrap();
    assert_eq!(expired.len(), 2, "{expired:?}");
    assert_eq!(
        state_of(&s, never_ran.id).await,
        JobState::Cancelled,
        "nothing was ever attempted, so nothing is unknown"
    );
    assert_eq!(
        state_of(&s, started.id).await,
        JobState::TimedOut,
        "an attempt happened: the effect is unknown until somebody looks"
    );
    assert!(
        !JobState::TimedOut.can_transition_to(JobState::Running),
        "a timed-out job is inspected, never re-run blind"
    );
    let insp = s
        .claim_inspection("w2", 30, at(12))
        .await
        .unwrap()
        .expect("the inspection is claimable");
    assert_eq!(insp.job.state, JobState::Inspecting);
}

#[tokio::test]
async fn the_rearm_decides_retry_cancel_or_permanent_failure() {
    // One decision, three answers. Splitting it across two loops is how a
    // job ends up both cancelled and retried.
    let s = fresh().await;
    let will_retry = submit(
        &s,
        one_shot("deploy", "operator")
            .attempts(3)
            .not_before(at(0))
            .scoped("app:11"),
    ).await;
    let out_of_budget = submit(
        &s,
        one_shot("certs.renew", "operator")
            .attempts(1)
            .not_before(at(1))
            .scoped("app:12"),
    ).await;
    let was_cancelled = submit(
        &s,
        one_shot("health.probe", "user:alice")
            .attempts(3)
            .not_before(at(2))
            .scoped("app:13"),
    ).await;

    for (id, now) in [(will_retry.id, at(0)), (out_of_budget.id, at(1))] {
        let claim = s.claim_job("w1", 3600, now).await.unwrap().unwrap();
        assert_eq!(claim.job.id, id);
        s.settle_job(
            id,
            claim.fencing_token,
            Settlement::retryable("w1", at(5), ErrorClass::Retryable, "transient"),
        )
        .await
        .unwrap();
    }
    // Cancelled *while a worker holds it*, then the worker reports a
    // retryable failure: the flag is what the rearm reads.
    let claim = s.claim_job("w1", 3600, at(2)).await.unwrap().unwrap();
    assert_eq!(claim.job.id, was_cancelled.id);
    s.request_cancel(was_cancelled.id, "user:alice").await.unwrap();
    s.settle_job(
        was_cancelled.id,
        claim.fencing_token,
        Settlement::retryable("w1", at(5), ErrorClass::Retryable, "transient"),
    )
    .await
    .unwrap();

    assert_eq!(s.rearm_retryables(at(5)).await.unwrap().len(), 3);
    assert_eq!(state_of(&s, will_retry.id).await, JobState::Queued);
    assert_eq!(
        row_of(&s, will_retry.id).await.not_before,
        None,
        "a requeued job has no backoff pending"
    );
    assert_eq!(
        state_of(&s, out_of_budget.id).await,
        JobState::FailedPermanent,
        "budget gone: the verdict is permanent, not another pause"
    );
    assert_eq!(
        state_of(&s, was_cancelled.id).await,
        JobState::Cancelled,
        "a cancel asked during the attempt is honored at the rearm"
    );
}

// --- schedules -------------------------------------------------------------

#[tokio::test]
async fn ensuring_a_schedule_twice_keeps_one_row_and_its_clock() {
    // A daemon start re-ensures its set. A restart must not re-enable what
    // an operator disabled, and must not re-fire slots it already did.
    let s = fresh().await;
    let first = s
        .ensure_schedule(NewSchedule::every("health.probe", 900, at(0)))
        .await
        .unwrap();
    let slot = first.next_run_at.expect("an interval schedule has a slot");
    s.set_schedule_enabled(first.id, false, "operator")
        .await
        .unwrap();
    assert!(s
        .advance_schedule(first.id, slot, at(901), at(1))
        .await
        .unwrap());

    let again = s
        .ensure_schedule(NewSchedule::every("health.probe", 900, at(10_000)))
        .await
        .unwrap();
    assert_eq!(again.id, first.id, "one schedule per kind");
    assert!(!again.enabled, "a restart does not re-enable it");
    assert_eq!(
        again.next_run_at,
        Some(at(901)),
        "and does not rewind the clock to re-fire completed slots"
    );
    assert_eq!(s.list_schedules().await.unwrap().len(), 1);
}

#[tokio::test]
async fn materializing_a_slot_twice_produces_one_job() {
    let s = fresh().await;
    let sched = s
        .ensure_schedule(NewSchedule::every("retention.prune", 86_400, at(0)))
        .await
        .unwrap();
    let slot = sched.next_run_at.unwrap();
    let a = submit(&s, sched.job_for_slot(slot)).await;
    let b = submit(&s, sched.job_for_slot(slot)).await;
    assert_eq!(a.id, b.id, "the slot key is the whole dedupe story");
    assert_eq!(a.created_by, format!("schedule:{}", sched.id));
    assert_eq!(a.state, JobState::Queued);
    assert_eq!(a.not_before, Some(slot), "a job is not due before its slot");
    assert_eq!(
        a.deadline,
        Some(slot + Timestamp(86_400)),
        "and it cannot sit queued behind the next slot forever"
    );
    assert!(s.claim_job("w1", 30, at(1)).await.unwrap().is_none());
    assert_eq!(claimed(&s, "w1", 30, slot).await.id, a.id);
}

#[tokio::test]
async fn advancing_a_schedule_is_a_cas_on_the_slot() {
    let s = fresh().await;
    let sched = s
        .ensure_schedule(NewSchedule::every("certs.renew", 3600, at(0)))
        .await
        .unwrap();
    let slot = sched.next_run_at.unwrap();
    assert!(
        s.advance_schedule(sched.id, slot, at(3601), at(1))
            .await
            .unwrap(),
        "the first tick wins"
    );
    let after = schedule_row(&s, sched.id).await;
    assert_eq!(after.next_run_at, Some(at(3601)));
    assert_eq!(
        after.last_run_at,
        Some(slot),
        "and the slot it just did is recorded"
    );
    assert!(
        !s.advance_schedule(sched.id, slot, at(7201), at(2))
            .await
            .unwrap(),
        "a tick that already moved on does nothing — that is the duplicate \
         the stored slot exists to catch"
    );

    let err = s
        .advance_schedule(sched.id, at(3601), at(3601), at(3))
        .await
        .expect_err("an advance that does not move the clock fires forever");
    assert!(matches!(err, AppError::Validation(_)), "got {err}");
}

#[tokio::test]
async fn only_enabled_due_schedules_are_listed() {
    let s = fresh().await;
    let on = s
        .ensure_schedule(NewSchedule::every("health.probe", 60, at(0)))
        .await
        .unwrap();
    let off = s
        .ensure_schedule(NewSchedule::every("retention.prune", 60, at(0)).disabled())
        .await
        .unwrap();
    let due = s.due_schedules(at(60), 10).await.unwrap();
    assert_eq!(due.len(), 1, "the disabled one is not due: {due:?}");
    assert_eq!(due[0].id, on.id);
    assert!(s.due_schedules(at(10), 10).await.unwrap().is_empty());
    assert_eq!(off.next_run_at, Some(at(60)));

    // The catch-up policy is stored and read back.
    let once = s
        .ensure_schedule(
            NewSchedule::every("certs.renew", 120, at(0)).catchup(CatchupPolicy::Once),
        )
        .await
        .unwrap();
    assert_eq!(once.catchup, CatchupPolicy::Once);
    assert_eq!(s.list_schedules().await.unwrap().len(), 3);
}

#[tokio::test]
async fn a_manual_only_schedule_exists_but_never_fires() {
    let s = fresh().await;
    let manual = s
        .ensure_schedule(NewSchedule {
            kind: "deploy".into(),
            params: None,
            cron_text: None,
            interval_secs: None,
            catchup: CatchupPolicy::Skip,
            next_run_at: None,
            enabled: true,
            created_by: "operator".into(),
        })
        .await
        .unwrap();
    assert!(manual.next_run_at.is_none());
    assert!(!manual.is_due(at(10_000)));
    assert!(s.due_schedules(at(10_000), 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_cron_only_schedule_is_stored_but_never_due() {
    // §8.4 makes cron the exception. Nothing in V0 parses the text, so the
    // row is a declaration an operator can read — and `due_schedules`
    // refuses to list it, because a schedule that cannot advance its own
    // clock would be due on every tick forever.
    let s = fresh().await;
    let cron = NewSchedule {
        cron_text: Some("0 3 * * *".into()),
        interval_secs: None,
        next_run_at: Some(at(3600)),
        ..NewSchedule::every("retention.prune", 86_400, at(0))
    };
    let first = s.ensure_schedule(cron.clone()).await.unwrap();
    let again = s.ensure_schedule(cron).await.unwrap();
    assert_eq!(first.id, again.id, "identity is (kind, cron text)");
    assert_eq!(first.cron_text.as_deref(), Some("0 3 * * *"));
    assert_eq!(s.list_schedules().await.unwrap().len(), 1);
    assert!(
        s.due_schedules(at(100_000), 10).await.unwrap().is_empty(),
        "not fireable, so not due"
    );
    assert!(!first.is_due(at(100_000)));
}

// --- audit volume ----------------------------------------------------------

#[tokio::test]
async fn a_scheduled_success_is_a_heartbeat_and_is_not_recorded() {
    // `audit_event` is append-only and retention never prunes it. A probe
    // every fifteen seconds would be the largest table on the machine
    // within a week, so the *convergence* is not evidence and the
    // *failure* is.
    let s = fresh().await;
    let sched = s
        .ensure_schedule(NewSchedule::every("health.probe", 15, at(0)))
        .await
        .unwrap();
    let slot = sched.next_run_at.unwrap();
    let job = submit(&s, sched.job_for_slot(slot)).await;
    let claim = s.claim_job("w1", 30, slot).await.unwrap().unwrap();
    s.settle_job(
        job.id,
        claim.fencing_token,
        Settlement::succeeded("engine", None),
    )
    .await
    .unwrap();
    let rows = job_rows(&s, job.id, "health.probe").await;
    assert!(
        !mentions_to(&rows, "succeeded"),
        "a scheduled success must not write a transition row: {rows:?}"
    );

    let next_slot = slot + Timestamp(15);
    let failed = submit(&s, sched.job_for_slot(next_slot)).await;
    let claim = s.claim_job("w1", 30, next_slot).await.unwrap().unwrap();
    s.settle_job(
        failed.id,
        claim.fencing_token,
        Settlement::retryable("engine", at(20), ErrorClass::Retryable, "no route"),
    )
    .await
    .unwrap();
    let rows = job_rows(&s, failed.id, "health.probe").await;
    assert!(
        mentions_to(&rows, "failed_retryable"),
        "a scheduled *failure* is evidence and must be written: {rows:?}"
    );
}

#[tokio::test]
async fn a_humans_job_is_recorded_even_when_it_succeeds() {
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "user:alice")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    s.settle_job(
        job.id,
        claim.fencing_token,
        Settlement::succeeded("engine", Some(serde_json::json!({"revision": 12}))),
    )
    .await
    .unwrap();
    let rows = job_rows(&s, job.id, "deploy").await;
    assert!(mentions_to(&rows, "succeeded"), "{rows:?}");
    assert_eq!(
        row_of(&s, job.id).await.result_json,
        Some(serde_json::json!({"revision": 12})),
        "the result is what `job status` shows a human"
    );
}

#[tokio::test]
async fn a_long_error_is_clamped_instead_of_losing_the_write() {
    // The column has a CHECK; a 200 KB stack trace must not fail the very
    // write that records the failure.
    let s = fresh().await;
    let job = submit(&s, one_shot("deploy", "operator")).await;
    let claim = s.claim_job("w1", 30, at(0)).await.unwrap().unwrap();
    s.settle_job(
        job.id,
        claim.fencing_token,
        Settlement::permanent("engine", ErrorClass::Permanent, "x".repeat(50_000)),
    )
    .await
    .unwrap();
    let row = row_of(&s, job.id).await;
    let error = row.error.expect("the failure is recorded");
    assert!(error.len() < 50_000, "clamped, not stored whole");
    assert!(error.contains("omitted"), "and says so: {error}");
    assert_eq!(row.state, JobState::FailedPermanent);
}

#[tokio::test]
async fn a_listing_is_bounded_and_filtered() {
    let s = fresh().await;
    for i in 0..5 {
        submit(
            &s,
            one_shot("deploy", "operator").idempotent(format!("key-{i}")),
        ).await;
    }
    submit(&s, one_shot("health.probe", "operator").idempotent("probe-1")).await;
    assert_eq!(s.list_jobs(None, None, 3).await.unwrap().len(), 3);
    assert_eq!(
        s.list_jobs(None, Some("deploy"), 100).await.unwrap().len(),
        5
    );
    assert_eq!(
        s.list_jobs(Some(JobState::Queued), Some("health.probe"), 100)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(s
        .list_jobs(Some(JobState::Succeeded), None, 100)
        .await
        .unwrap()
        .is_empty());
    // `limit` is clamped, never unbounded: a listing of a table the engine
    // writes every tick must not become the thing that stalls it.
    assert_eq!(s.list_jobs(None, None, 0).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_scope_that_is_not_a_known_family_is_refused() {
    // A typo in `target_scope` silently disables the per-scope exclusion.
    // The CHECK makes it a hard error instead.
    let s = fresh().await;
    let err = s
        .submit_job(one_shot("deploy", "operator").scoped("app_7"))
        .await
        .expect_err("the prefix must be one of the eight families");
    assert!(
        matches!(err, AppError::Storage(_)),
        "expected a storage failure, got {err}"
    );
    assert!(s
        .submit_job(one_shot("deploy", "operator").scoped("glo:none"))
        .await
        .is_ok());
}

#[tokio::test]
async fn a_claim_with_a_useless_lease_is_refused() {
    let s = fresh().await;
    submit(&s, one_shot("deploy", "operator")).await;
    let err = s
        .claim_job("w1", 0, at(0))
        .await
        .expect_err("a zero-length lease hands the job to nobody");
    assert!(
        matches!(err, AppError::Validation(_)),
        "expected validation, got {err}"
    );
}
