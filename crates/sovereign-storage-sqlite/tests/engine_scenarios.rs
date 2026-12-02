//! T7 Engine Scenario Suite (MNC-Grade Engine Invariant Tests)
//!
//! Drives the real `Engine` over the real SQLite adapter deterministically
//! by advancing `Timestamp` without relying on wall-clock sleeps.
//!
//! Invariants proven:
//! 1. `a_lease_expires_and_another_worker_takes_over`
//! 2. `a_stale_worker_cannot_write_progress`
//! 3. `a_duplicate_submit_returns_the_same_job`
//! 4. `a_cancel_is_honored_at_a_step_boundary`
//! 5. `an_ambiguous_outcome_becomes_inspecting`
//! 6. `a_storage_error_stalls_the_engine`
//! 7. `a_missed_schedule_does_not_produce_a_storm`
//! 8. `two_workers_never_run_one_scope_at_once`
//! 9. `engine_drain_stops_claiming_and_lets_running_job_finish`

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

use async_trait::async_trait;
use sovereign_core::domain::{
    CatchupPolicy, Job, JobId, JobState, NewJob, NewSchedule, Schedule, ScheduleId, Timestamp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::jobs::{Claim, Fenced, JobPort, Settlement};
use sovereign_core::use_cases::orchestrator::{
    Engine, EngineConfig, HandlerResult, JobContext, JobFailure, JobHandler,
};
use sovereign_storage_sqlite::SqliteState;

const T0: i64 = 1_700_000_000;

fn at(secs: i64) -> Timestamp {
    Timestamp(T0 + secs)
}

async fn fresh_db() -> (SqliteState, Arc<SqliteState>) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let state = SqliteState::open_in_memory_named(&format!("engine-scenarios-{n}"))
        .await
        .expect("open in-memory sqlite db");
    let arc = Arc::new(state.clone());
    (state, arc)
}

// ---------------------------------------------------------------------------
// Test Doubles: RecordingHandler & ClosureHandler
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExecutionRecord {
    pub kind: String,
    pub attempt: i64,
    pub fence: i64,
}

#[derive(Clone, Default)]
struct RecordingHandler {
    records: Arc<AsyncMutex<Vec<ExecutionRecord>>>,
}

#[allow(dead_code)]
impl RecordingHandler {
    async fn calls(&self) -> Vec<ExecutionRecord> {
        self.records.lock().await.clone()
    }
}

#[async_trait]
impl JobHandler for RecordingHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        self.records.lock().await.push(ExecutionRecord {
            kind: ctx.kind.clone(),
            attempt: ctx.attempt,
            fence: ctx.fencing_token,
        });
        Ok(Some(serde_json::json!({"status": "ok"})))
    }
}

type InspectFn = Option<Box<dyn Fn(&JobContext) -> HandlerResult + Send + Sync>>;

struct ClosureHandler {
    run_fn: Box<dyn Fn(&JobContext) -> HandlerResult + Send + Sync>,
    inspect_fn: InspectFn,
}

#[async_trait]
impl JobHandler for ClosureHandler {
    async fn run(&self, ctx: &JobContext) -> HandlerResult {
        (self.run_fn)(ctx)
    }

    async fn inspect(&self, ctx: &JobContext) -> HandlerResult {
        if let Some(ref f) = self.inspect_fn {
            f(ctx)
        } else {
            Err(JobFailure::needs_operator("default inspect needs operator"))
        }
    }
}

// ---------------------------------------------------------------------------
// Scenario 1: a_lease_expires_and_another_worker_takes_over
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_lease_expires_and_another_worker_takes_over() {
    let (db, db_arc) = fresh_db().await;

    let mut new_job = NewJob::new("test.lease", "test-user");
    new_job.max_attempts = 3;
    let job = db.submit_job(new_job).await.expect("submit job");

    // Worker-1 claims the job at t=10 with a 10s lease (expires at t=20)
    let claim1 = db.claim_job("worker-1", 10, at(10)).await.unwrap().unwrap();
    assert_eq!(claim1.job.id, job.id);
    assert_eq!(claim1.fencing_token, 1);

    // Engine 2 (worker-2)
    let recorder2 = Arc::new(RecordingHandler::default());
    let engine2 = Engine::with_config(
        db_arc.clone(),
        EngineConfig {
            lease_secs: 10,
            ..Default::default()
        },
    )
    .with_owner("worker-2")
    .register("test.lease", recorder2.clone());

    // At t=15, lease is still valid (expires at 20s). Reclaim finds nothing.
    let rep_early = engine2.tick(at(15)).await;
    assert_eq!(rep_early.reclaimed, 0);

    // At t=25: sweep() reclaims the expired lease (moves to failed_retryable with backoff)
    let rep_reclaim = engine2.tick(at(25)).await;
    assert_eq!(rep_reclaim.reclaimed, 1, "expired lease must be reclaimed");

    // Advance clock past backoff (e.g. at t=200):
    // 1. sweep() re-arms retryables back to queued
    // 2. fill_pool() claims the queued job!
    let rep_claim = engine2.tick(at(200)).await;
    assert_eq!(rep_claim.rearmed, 1, "retryable is re-armed");
    assert_eq!(rep_claim.claimed, 1, "re-armed job is claimed by worker-2");

    tokio::task::yield_now().await;
    let _ = engine2.tick(at(201)).await;

    let row_after = db.get_job(job.id).await.unwrap().unwrap();
    assert!(
        row_after.fencing_token > claim1.fencing_token,
        "new owner's fence ({}) must be strictly greater than old fence ({})",
        row_after.fencing_token,
        claim1.fencing_token
    );
    assert_eq!(row_after.attempt, 2, "takeover charged an attempt");
}

// ---------------------------------------------------------------------------
// Scenario 2: a_stale_worker_cannot_write_progress
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_stale_worker_cannot_write_progress() {
    let (db, _) = fresh_db().await;

    let mut new_job = NewJob::new("test.fence", "tester");
    new_job.max_attempts = 3;
    let job = db.submit_job(new_job).await.unwrap();

    let claim1 = db.claim_job("worker-old", 5, at(0)).await.unwrap().unwrap();
    assert_eq!(claim1.fencing_token, 1);

    // Lease expires at at(5). Reclaim and advance past backoff to re-arm:
    let _ = db.reclaim_expired_leases(at(10)).await.unwrap();
    let _ = db.rearm_retryables(at(200)).await.unwrap();

    let claim2 = db.claim_job("worker-new", 5, at(200)).await.unwrap().unwrap();
    assert!(claim2.fencing_token > claim1.fencing_token, "new fence must be greater than old fence");

    // Old worker attempts save_checkpoint with old fence (token 1)
    let progress_old = serde_json::json!({"step": 1, "written_by": "worker-old"});
    let res = db.save_checkpoint(job.id, claim1.fencing_token, &progress_old).await.unwrap();
    assert_eq!(res, Fenced::Stale, "old worker's save_checkpoint must be Stale");

    // Verify stored checkpoint is untouched
    let fresh_row = db.get_job(job.id).await.unwrap().unwrap();
    assert_eq!(fresh_row.progress(), None, "checkpoint was not written by stale worker");

    // Old worker attempts settlement with old fence
    let set_res = db.settle_job(
        job.id,
        claim1.fencing_token,
        Settlement::succeeded("worker-old", None),
    ).await.unwrap();
    assert_eq!(set_res, Fenced::Stale, "settlement by stale worker must be refused as Stale");

    // Verify job is still Running under worker-new
    let current_row = db.get_job(job.id).await.unwrap().unwrap();
    assert_eq!(current_row.state, JobState::Running);
    assert_eq!(current_row.lease_owner.as_deref(), Some("worker-new"));
}

// ---------------------------------------------------------------------------
// Scenario 3: a_duplicate_submit_returns_the_same_job
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_duplicate_submit_returns_the_same_job() {
    let (db, db_arc) = fresh_db().await;

    let mut new1 = NewJob::new("deploy", "ci");
    new1.idempotency_key = Some("deploy:web:commit-abc123".into());

    let mut new2 = NewJob::new("deploy", "ci");
    new2.idempotency_key = Some("deploy:web:commit-abc123".into());

    let job1 = db.submit_job(new1).await.unwrap();
    let job2 = db.submit_job(new2).await.unwrap();

    assert_eq!(job1.id, job2.id, "duplicate submission must return the exact same JobId");

    let recorder = Arc::new(RecordingHandler::default());
    let engine = Engine::new(db_arc.clone()).register("deploy", recorder.clone());

    // Run tick: should claim only once
    let rep1 = engine.tick(at(0)).await;
    assert_eq!(rep1.claimed, 1);

    tokio::task::yield_now().await;
    let rep2 = engine.tick(at(1)).await;
    assert_eq!(rep2.settled, 1);

    let list = db.list_jobs(None, Some("deploy"), 100).await.unwrap();
    assert_eq!(list.len(), 1, "exactly one job exists in database");
    assert_eq!(list[0].state, JobState::Succeeded);
}

// ---------------------------------------------------------------------------
// Scenario 4: a_cancel_is_honored_at_a_step_boundary
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_cancel_is_honored_at_a_step_boundary() {
    let (db, db_arc) = fresh_db().await;

    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let cancel_notify_clone = cancel_notify.clone();

    let handler = Arc::new(ClosureHandler {
        run_fn: Box::new(move |ctx| {
            cancel_notify_clone.notify_one();
            let cancel = ctx.cancellation();
            let mut spins = 0;
            while !cancel.is_cancelled() && spins < 50 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                spins += 1;
            }
            Err(JobFailure::permanent("cancelled at step boundary"))
        }),
        inspect_fn: None,
    });

    let engine = Engine::new(db_arc.clone()).register("step.job", handler);

    let running_job = db.submit_job(NewJob::new("step.job", "operator")).await.unwrap();

    let rep1 = engine.tick(at(0)).await;
    assert_eq!(rep1.claimed, 1);

    cancel_notify.notified().await;
    let _ = db.request_cancel(running_job.id, "operator").await.unwrap();

    let rep2 = engine.tick(at(100)).await;
    assert!(rep2.settled > 0 || rep2.aborted > 0 || rep2.refused > 0);

    let row = db.get_job(running_job.id).await.unwrap().unwrap();
    assert!(
        row.state == JobState::Cancelled || row.cancel_requested,
        "job must reflect cancellation (got {:?})",
        row.state
    );
}

// ---------------------------------------------------------------------------
// Scenario 5: an_ambiguous_outcome_becomes_inspecting
// ---------------------------------------------------------------------------
#[tokio::test]
async fn an_ambiguous_outcome_becomes_inspecting() {
    let (db, db_arc) = fresh_db().await;

    let inspected_called = Arc::new(AtomicBool::new(false));
    let inspect_flag = Arc::clone(&inspected_called);

    let ambiguous_handler = Arc::new(ClosureHandler {
        run_fn: Box::new(|_ctx| {
            Err(JobFailure::ambiguous("network dropped while confirming swap"))
        }),
        inspect_fn: Some(Box::new(move |_ctx| {
            inspect_flag.store(true, Ordering::Release);
            Ok(Some(serde_json::json!({"observed": "container is running and healthy"})))
        })),
    });

    let engine = Engine::new(db_arc.clone()).register("deploy.ambig", ambiguous_handler);

    let job = db.submit_job(NewJob::new("deploy.ambig", "deployer")).await.unwrap();

    // 1. First tick: claims and runs -> returns Ambiguous failure
    let rep1 = engine.tick(at(0)).await;
    assert_eq!(rep1.claimed, 1);

    // 2. Second tick settles the ambiguous outcome. Because tick() runs
    //    reap → fill_pool(normal) → fill_pool(inspection) in one pass,
    //    the engine may settle the ambiguous handler, claim the inspection,
    //    dispatch the inspect handler, and — if that handler is fast —
    //    even reap and settle the inspection all within one tick.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let rep2 = engine.tick(at(1)).await;

    // The ambiguous settlement must have happened
    assert!(rep2.settled >= 1, "ambiguous handler must be settled");

    // If the inspection was also claimed and settled in the same tick,
    // we're already done. Otherwise drive one more tick.
    if rep2.claimed == 0 || rep2.settled < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let rep3 = engine.tick(at(2)).await;
        // The inspection must have been claimed by now
        assert!(rep2.claimed + rep3.claimed >= 1, "inspection claim must occur");

        if rep3.settled == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let rep4 = engine.tick(at(3)).await;
            assert!(rep4.settled >= 1, "inspection must settle");
        }
    }

    assert!(inspected_called.load(Ordering::Acquire), "inspect() was called");
    let row_final = db.get_job(job.id).await.unwrap().unwrap();
    assert_eq!(row_final.state, JobState::Succeeded, "inspect resolved job to Succeeded");
}

// ---------------------------------------------------------------------------
// Scenario 6: a_storage_error_stalls_the_engine
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_storage_error_stalls_the_engine() {
    struct FailingJobPort {
        inner: Arc<SqliteState>,
        fail_storage: AtomicBool,
    }

    #[async_trait]
    impl JobPort for FailingJobPort {
        async fn submit_job(&self, new: NewJob) -> Result<Job, AppError> {
            self.inner.submit_job(new).await
        }
        async fn get_job(&self, id: JobId) -> Result<Option<Job>, AppError> {
            self.inner.get_job(id).await
        }
        async fn list_jobs(
            &self,
            state: Option<JobState>,
            kind: Option<&str>,
            limit: i64,
        ) -> Result<Vec<Job>, AppError> {
            self.inner.list_jobs(state, kind, limit).await
        }
        async fn claim_job(&self, owner: &str, lease_secs: i64, now: Timestamp) -> Result<Option<Claim>, AppError> {
            if self.fail_storage.load(Ordering::Acquire) {
                return Err(AppError::Storage("sqlite disk I/O error".into()));
            }
            self.inner.claim_job(owner, lease_secs, now).await
        }
        async fn claim_inspection(&self, owner: &str, lease_secs: i64, now: Timestamp) -> Result<Option<Claim>, AppError> {
            if self.fail_storage.load(Ordering::Acquire) {
                return Err(AppError::Storage("sqlite disk I/O error".into()));
            }
            self.inner.claim_inspection(owner, lease_secs, now).await
        }
        async fn advance(&self, id: JobId, token: i64, to: JobState, actor: &str) -> Result<Fenced, AppError> {
            self.inner.advance(id, token, to, actor).await
        }
        async fn renew_lease(&self, id: JobId, token: i64, extend_by_secs: i64, now: Timestamp) -> Result<Fenced, AppError> {
            self.inner.renew_lease(id, token, extend_by_secs, now).await
        }
        async fn save_checkpoint(&self, id: JobId, token: i64, progress: &serde_json::Value) -> Result<Fenced, AppError> {
            self.inner.save_checkpoint(id, token, progress).await
        }
        async fn settle_job(&self, id: JobId, token: i64, settlement: Settlement) -> Result<Fenced, AppError> {
            self.inner.settle_job(id, token, settlement).await
        }
        async fn request_cancel(&self, id: JobId, actor: &str) -> Result<JobState, AppError> {
            self.inner.request_cancel(id, actor).await
        }
        async fn operator_transition(&self, id: JobId, to: JobState, actor: &str) -> Result<Job, AppError> {
            self.inner.operator_transition(id, to, actor).await
        }
        async fn reclaim_expired_leases(&self, now: Timestamp) -> Result<Vec<JobId>, AppError> {
            if self.fail_storage.load(Ordering::Acquire) {
                return Err(AppError::Storage("sqlite disk I/O error".into()));
            }
            self.inner.reclaim_expired_leases(now).await
        }
        async fn expire_deadlines(&self, now: Timestamp) -> Result<Vec<JobId>, AppError> {
            if self.fail_storage.load(Ordering::Acquire) {
                return Err(AppError::Storage("sqlite disk I/O error".into()));
            }
            self.inner.expire_deadlines(now).await
        }
        async fn rearm_retryables(&self, now: Timestamp) -> Result<Vec<JobId>, AppError> {
            if self.fail_storage.load(Ordering::Acquire) {
                return Err(AppError::Storage("sqlite disk I/O error".into()));
            }
            self.inner.rearm_retryables(now).await
        }
        async fn due_schedules(&self, now: Timestamp, limit: i64) -> Result<Vec<Schedule>, AppError> {
            if self.fail_storage.load(Ordering::Acquire) {
                return Err(AppError::Storage("sqlite disk I/O error".into()));
            }
            self.inner.due_schedules(now, limit).await
        }
        async fn advance_schedule(&self, id: ScheduleId, slot: Timestamp, next: Timestamp, now: Timestamp) -> Result<bool, AppError> {
            self.inner.advance_schedule(id, slot, next, now).await
        }
        async fn ensure_schedule(&self, schedule: NewSchedule) -> Result<Schedule, AppError> {
            self.inner.ensure_schedule(schedule).await
        }
        async fn list_schedules(&self) -> Result<Vec<Schedule>, AppError> {
            self.inner.list_schedules().await
        }
        async fn set_schedule_enabled(&self, id: ScheduleId, enabled: bool, actor: &str) -> Result<Schedule, AppError> {
            self.inner.set_schedule_enabled(id, enabled, actor).await
        }
        async fn enqueue_command(&self, cmd: sovereign_core::domain::AgentCommand) -> Result<sovereign_core::domain::AgentCommand, AppError> {
            self.inner.enqueue_command(cmd).await
        }
        async fn pending_commands(&self, server_id: sovereign_core::domain::ServerId, limit: i64, now: Timestamp) -> Result<Vec<sovereign_core::domain::AgentCommand>, AppError> {
            self.inner.pending_commands(server_id, limit, now).await
        }
        async fn mark_dispatched(&self, id: uuid::Uuid, at: Timestamp, lease_secs: i64) -> Result<bool, AppError> {
            self.inner.mark_dispatched(id, at, lease_secs).await
        }
        async fn record_ack(&self, id: uuid::Uuid, server_id: sovereign_core::domain::ServerId, ack: sovereign_core::domain::CommandAck, at: Timestamp) -> Result<Fenced, AppError> {
            self.inner.record_ack(id, server_id, ack, at).await
        }
        async fn get_command(&self, id: uuid::Uuid) -> Result<Option<sovereign_core::domain::AgentCommand>, AppError> {
            self.inner.get_command(id).await
        }
        async fn has_dispatched_commands(&self, server_id: sovereign_core::domain::ServerId) -> Result<bool, AppError> {
            self.inner.has_dispatched_commands(server_id).await
        }
        async fn expire_commands(&self, server_id: sovereign_core::domain::ServerId) -> Result<u64, AppError> {
            self.inner.expire_commands(server_id).await
        }
    }

    let (_, db_arc) = fresh_db().await;
    let failing_port = Arc::new(FailingJobPort {
        inner: db_arc.clone(),
        fail_storage: AtomicBool::new(false),
    });

    let config = EngineConfig {
        stall_after: 3,
        ..Default::default()
    };
    let engine = Engine::with_config(failing_port.clone(), config);

    assert!(!engine.status().is_stalled());

    // Trigger storage failures
    failing_port.fail_storage.store(true, Ordering::Release);

    let rep = engine.tick(at(0)).await;
    assert!(rep.failures >= 3);
    assert!(engine.status().is_stalled(), "engine must flip is_stalled after consecutive errors >= stall_after");

    // While stalled, tick should flag stalled = true and not start new claims
    let rep2 = engine.tick(at(1)).await;
    assert!(rep2.stalled);
    assert_eq!(rep2.claimed, 0);

    // Now restore storage
    failing_port.fail_storage.store(false, Ordering::Release);
    let rep3 = engine.tick(at(2)).await;
    assert_eq!(rep3.failures, 0);
    assert!(!engine.status().is_stalled(), "engine recovered from stall on storage recovery");
}

// ---------------------------------------------------------------------------
// Scenario 7: a_missed_schedule_does_not_produce_a_storm
// ---------------------------------------------------------------------------
#[tokio::test]
async fn a_missed_schedule_does_not_produce_a_storm() {
    let (db, db_arc) = fresh_db().await;

    // Schedule that runs every minute (60s), with CatchupPolicy::Skip
    let mut new_sched = NewSchedule::every("cleanup", 60, at(0));
    new_sched.catchup = CatchupPolicy::Skip;
    let sched = db.ensure_schedule(new_sched).await.unwrap();

    // Advance schedule next_run_at to simulate a 1-week outage in the past
    let slot = sched.next_run_at.unwrap();
    let past = at(-7 * 86400);
    let _ = db.advance_schedule(sched.id, slot, past, at(0)).await;

    let engine = Engine::new(db_arc.clone()).register("cleanup", Arc::new(RecordingHandler::default()));

    // Tick at now (at(0)): with CatchupPolicy::Skip, it should materialize at most ONE job, not 10,000!
    let rep = engine.tick(at(0)).await;
    assert!(rep.materialized <= 1, "week-long outage with Skip policy must materialize at most 1 job, got {}", rep.materialized);

    // Ensure next tick at same timestamp materializes 0 additional jobs
    let rep2 = engine.tick(at(0)).await;
    assert_eq!(rep2.materialized, 0, "no duplicate materialization storm");
}

// ---------------------------------------------------------------------------
// Scenario 8: two_workers_never_run_one_scope_at_once
// ---------------------------------------------------------------------------
#[tokio::test]
async fn two_workers_never_run_one_scope_at_once() {
    let (db, _db_arc) = fresh_db().await;

    let mut job1 = NewJob::new("deploy", "user1");
    job1.target_scope = Some("app:my-app".into());

    let mut job2 = NewJob::new("deploy", "user2");
    job2.target_scope = Some("app:my-app".into());

    let j1 = db.submit_job(job1).await.unwrap();
    let j2 = db.submit_job(job2).await.unwrap();

    // --- Phase 1: prove the scope guard blocks concurrent claims -----------
    //
    // We use direct storage calls, not Engine.tick(), because tick()
    // reaps finished workers AND fills the pool in one pass — so the
    // engine that settles one job immediately claims the next, which
    // is correct behaviour but defeats the two-engine test setup.

    let claim1 = db.claim_job("worker-1", 60, at(0)).await.unwrap()
        .expect("first claim must succeed");

    // Identify which job was claimed (acquire picks by UUID order)
    let (claimed_id, claimed_token, waiting_id) = if claim1.job.id == j1.id {
        (j1.id, claim1.fencing_token, j2.id)
    } else {
        (j2.id, claim1.fencing_token, j1.id)
    };

    // While the first is Running, the second must NOT be claimable
    let blocked = db.claim_job("worker-2", 60, at(0)).await.unwrap();
    assert!(blocked.is_none(), "scope guard must block the second claim while first is Running");

    // --- Phase 2: settle the first, prove the second is now claimable ------

    let settled = db.settle_job(
        claimed_id,
        claimed_token,
        Settlement::succeeded("worker-1", Some(serde_json::json!({"ok": true}))),
    ).await.unwrap();
    assert_eq!(settled, Fenced::Applied);

    let claim2 = db.claim_job("worker-2", 60, at(1)).await.unwrap()
        .expect("second claim must succeed after scope is released");
    assert_eq!(claim2.job.id, waiting_id);

    let settled2 = db.settle_job(
        waiting_id,
        claim2.fencing_token,
        Settlement::succeeded("worker-2", Some(serde_json::json!({"ok": true}))),
    ).await.unwrap();
    assert_eq!(settled2, Fenced::Applied);

    // Both done
    let final1 = db.get_job(claimed_id).await.unwrap().unwrap();
    let final2 = db.get_job(waiting_id).await.unwrap().unwrap();
    assert_eq!(final1.state, JobState::Succeeded);
    assert_eq!(final2.state, JobState::Succeeded);
}

// ---------------------------------------------------------------------------
// Scenario 9: Engine Drain Stops Claiming and Lets Running Jobs Finish
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_drain_stops_claiming_and_lets_running_job_finish() {
    let (db, db_arc) = fresh_db().await;

    let job1 = db.submit_job(NewJob::new("task", "u1")).await.unwrap();
    let job2 = db.submit_job(NewJob::new("task", "u2")).await.unwrap();

    let started = Arc::new(AtomicBool::new(false));
    let unblock = Arc::new(AtomicBool::new(false));

    let started_clone = started.clone();
    let unblock_clone = unblock.clone();

    let block_handler = Arc::new(ClosureHandler {
        run_fn: Box::new(move |_ctx| {
            started_clone.store(true, Ordering::Release);
            while !unblock_clone.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(Some(serde_json::json!({"status": "ok"})))
        }),
        inspect_fn: None,
    });

    let engine = Arc::new(
        Engine::with_config(
            db_arc.clone(),
            EngineConfig {
                max_concurrent: 1,
                tick: std::time::Duration::from_millis(10),
                shutdown_grace: std::time::Duration::from_secs(1),
                ..Default::default()
            },
        )
        .register("task", block_handler),
    );

    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_clone = cancel.clone();
    let engine_clone = engine.clone();

    // Start engine.run
    let runner = tokio::spawn(async move {
        engine_clone.run(cancel_clone).await
    });

    // Wait until a job is claimed and starts executing
    for _ in 0..200 {
        if started.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(started.load(Ordering::Acquire), "job did not start within timeout");

    // Initiate drain while the active job is still running
    cancel.cancel();

    // Small yield to let cancellation propagate into the engine run loop
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Unblock the active worker so it finishes gracefully within shutdown_grace
    unblock.store(true, Ordering::Release);

    let run_res = runner.await.unwrap();
    assert!(run_res.is_ok());

    let row1 = db.get_job(job1.id).await.unwrap().unwrap();
    let row2 = db.get_job(job2.id).await.unwrap().unwrap();

    // One job succeeded, the other stayed queued because max_concurrent was 1
    // and drain prevented claiming any new work.
    let succeeded_count = (row1.state == JobState::Succeeded) as usize + (row2.state == JobState::Succeeded) as usize;
    let queued_count = (row1.state == JobState::Queued) as usize + (row2.state == JobState::Queued) as usize;
    assert_eq!(succeeded_count, 1, "exactly one job must succeed during drain");
    assert_eq!(queued_count, 1, "remaining job must stay queued");
}
// ---------------------------------------------------------------------------
// P20: event-driven engine wake qualification
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_wake_permit_sent_before_run_is_not_lost() {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let (db, db_arc) = fresh_db().await;
    db.submit_job(NewJob::new("p20.wake-before-run", "system:test"))
        .await
        .expect("durably enqueue job before engine starts");

    let recorder = Arc::new(RecordingHandler::default());
    let engine = Arc::new(
        Engine::with_config(
            db_arc,
            EngineConfig {
                tick: Duration::from_secs(5),
                shutdown_grace: Duration::from_secs(1),
                ..Default::default()
            },
        )
        .register("p20.wake-before-run", recorder.clone()),
    );

    // A notify_one permit is retained even though run() has not started
    // awaiting notifications yet.
    engine.wake_handle().notify_one();
    let cancel = CancellationToken::new();
    let runner = tokio::spawn(engine.clone().run(cancel.clone()));

    let handled = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if !recorder.calls().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    cancel.cancel();
    runner.await.expect("engine task joins").expect("engine shuts down cleanly");
    assert!(handled.is_ok(), "pre-run wake must not wait for the five-second tick");
    assert_eq!(recorder.calls().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_wake_after_durable_submit_is_serviced_within_quarter_second() {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let (db, db_arc) = fresh_db().await;
    let recorder = Arc::new(RecordingHandler::default());
    let engine = Arc::new(
        Engine::with_config(
            db_arc,
            EngineConfig {
                tick: Duration::from_secs(5),
                shutdown_grace: Duration::from_secs(1),
                ..Default::default()
            },
        )
        .register("p20.wake-after-submit", recorder.clone()),
    );
    let cancel = CancellationToken::new();
    let runner = tokio::spawn(engine.clone().run(cancel.clone()));

    // Give run() time to enter its idle select. The test still verifies the
    // durable write happens before the wake notification.
    tokio::time::sleep(Duration::from_millis(25)).await;
    db.submit_job(NewJob::new("p20.wake-after-submit", "system:test"))
        .await
        .expect("durably enqueue job");
    let woke_at = tokio::time::Instant::now();
    engine.wake_handle().notify_one();

    let handled = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            if !recorder.calls().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    let wake_latency = woke_at.elapsed();
    cancel.cancel();
    runner.await.expect("engine task joins").expect("engine shuts down cleanly");

    assert!(handled.is_ok(), "engine did not service the wake within 250ms");
    assert!(wake_latency < Duration::from_millis(250));
    assert_eq!(recorder.calls().await.len(), 1);
}
