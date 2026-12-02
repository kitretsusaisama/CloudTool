// `JobPort` — durable, at-least-once execution.
//
// `StoragePort` owns *inventory* (what the fleet looks like). This port
// owns *work* (what the daemon has been asked to do and whether it has
// done it). The split is deliberate: the orchestrator's concurrency
// machinery (leases, fences, sweeps) would bloat every storage adapter
// for the 20 methods the inventory actually uses, and the two have
// different failure semantics — an inventory write is a single CAS, a job
// write is one step of a resumable sequence.
//
// Every method here is safe to call from several workers on several tasks
// at once. Correctness rests on three mechanisms, not on caller
// discipline:
//
//   1. **Idempotency keys.** `submit_job` with a key that already exists
//      returns that job. Re-submitting a trigger never creates a second
//      unit of work.
//   2. **Leases with fencing tokens.** `claim_job` is one short write
//      transaction that hands a job to exactly one worker and bumps its
//      fence. Fenced writes carrying an older fence report `Stale`, so an
//      evicted worker cannot corrupt the new owner's progress.
//   3. **The job FSM.** Every state change is checked against
//      `JobState::can_transition_to` *in the same statement* as the write,
//      so an illegal transition is unrepresentable rather than merely
//      discouraged.

use async_trait::async_trait;
use std::sync::Arc;
use std::time::Instant;

use crate::domain::{
    AgentCommand, CommandAck, ErrorClass, Job, JobId, JobState, NewJob, NewSchedule, Schedule,
    ScheduleId, ServerId, Timestamp,
};
use crate::error::AppError;

/// What a fencing-guarded write did.
///
/// `Stale` is the interesting one: it is not an error to report and it is
/// not a retry. It means *this worker no longer owns the job*, and the only
/// correct response is to stop writing. A worker that retried a `Stale`
/// write would be the exact bug fencing exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fenced {
    /// The fence matched; the write happened.
    Applied,
    /// Someone else owns the job now. Abandon this attempt.
    Stale,
    /// The job is gone, or its state no longer permits this write.
    ///
    /// Distinct from `Stale` because the engine must not treat a
    /// structural impossibility as a race it lost: `Stale` is normal
    /// backoff, `Absent` is a bug or a deleted row.
    Absent,
}

impl Fenced {
    pub fn is_applied(self) -> bool {
        self == Self::Applied
    }
}

/// A narrow, fence-bound writer that lets a use case publish durable progress
/// without receiving the full job context or authority to settle the job.
#[derive(Clone)]
pub struct JobProgressWriter {
    jobs: Arc<dyn JobPort>,
    job_id: JobId,
    fencing_token: i64,
    started_at: Instant,
    elapsed_offset_ms: Arc<tokio::sync::Mutex<Option<u64>>>,
}

impl std::fmt::Debug for JobProgressWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobProgressWriter")
            .field("job_id", &self.job_id)
            .field("fencing_token", &self.fencing_token)
            .finish_non_exhaustive()
    }
}

impl JobProgressWriter {
    pub(crate) fn new(jobs: Arc<dyn JobPort>, job_id: JobId, fencing_token: i64) -> Self {
        Self { jobs, job_id, fencing_token, started_at: Instant::now(), elapsed_offset_ms: Arc::new(tokio::sync::Mutex::new(None)) }
    }

    /// Append a bounded step receipt and persist the current progress under
    /// the claim's fence. A stale/absent claim is an error: callers must stop
    /// before starting another external effect.
    pub async fn save_progress(&self, progress: &serde_json::Value) -> Result<(), AppError> {
        let current = self.jobs.get_job(self.job_id).await?
            .ok_or_else(|| AppError::not_found("job"))?;
        let mut next = progress.clone();
        if let Some(object) = next.as_object_mut() {
            let mut history = current.progress()
                .and_then(|value| value.get("history").cloned())
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
            // Persist a duration measured by Instant, not wall-clock time. Keep
            // the accumulated offset when a job is reclaimed by a new worker so
            // retries cannot make the displayed timeline run backwards.
            let previous_elapsed = history.iter()
                .filter_map(|entry| {
                    entry.get("elapsed_ms").and_then(serde_json::Value::as_u64)
                        .or_else(|| entry.get("recorded_at").and_then(serde_json::Value::as_i64)
                            .map(|seconds| seconds.saturating_sub(current.created_at.as_secs()).max(0) as u64 * 1000))
                })
                .max()
                .unwrap_or(0);
            let base_elapsed = {
                let mut offset = self.elapsed_offset_ms.lock().await;
                *offset.get_or_insert(previous_elapsed)
            };
            if let Some(step) = object.get("step").and_then(|value| value.as_str()) {
                let already_recorded = history.iter()
                    .any(|value| value.get("step").and_then(serde_json::Value::as_str) == Some(step));
                if !already_recorded {
                    let elapsed_ms = base_elapsed.saturating_add(
                        self.started_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    );
                    history.push(serde_json::json!({
                        "step": step,
                        "recorded_at": crate::domain::Timestamp::now().as_secs(),
                        "elapsed_ms": elapsed_ms,
                    }));
                }
            }
            // The step vocabulary is bounded, but cap the persisted list as a
            // defensive invariant if a future caller supplies a bad sequence.
            if history.len() > 16 {
                history.drain(0..history.len() - 16);
            }
            object.insert("history".to_string(), serde_json::Value::Array(history));
        }

        match self.jobs.save_checkpoint(self.job_id, self.fencing_token, &next).await? {
            Fenced::Applied => Ok(()),
            Fenced::Stale => Err(AppError::Conflict("job lease", self.fencing_token)),
            Fenced::Absent => Err(AppError::not_found("job")),
        }
    }
}

/// A job handed to a worker by `claim_job`, with the fence that authorizes
/// every subsequent write this worker makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub job: Job,
    /// The fence this claim minted. `job.fencing_token` already equals it.
    pub fencing_token: i64,
    /// When this claim's lease expires. The worker must finish or renew
    /// before then.
    pub lease_expires_at: Timestamp,
}

/// Aggregated, identifier-free job counts for operational metrics.
/// The database adapter computes this with one grouped query so a Prometheus
/// scrape never hydrates an unbounded number of full job rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobMetricsSnapshot {
    pub counts_by_state: std::collections::BTreeMap<JobState, u64>,
    pub oldest_queued_at: Option<Timestamp>,
}

impl JobMetricsSnapshot {
    pub fn count(&self, state: JobState) -> u64 {
        self.counts_by_state.get(&state).copied().unwrap_or(0)
    }

    pub fn in_flight(&self) -> u64 {
        self.count(JobState::Running) + self.count(JobState::Inspecting)
    }
}

/// The outcome a worker reports when its attempt ends and its lease is
/// released.
///
/// `not_before` is only meaningful for `FailedRetryable`: it is where the
/// backoff puts the job. Leaving it `None` there requeues immediately,
/// which is how a hot loop is born — the engine computes the backoff and
/// the port enforces that the field is present when it matters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    /// The state this attempt ended in. Must be reachable from `running`
    /// or `inspecting` per the FSM.
    pub to: JobState,
    /// When the job may be claimed again. `None` clears the column.
    pub not_before: Option<Timestamp>,
    pub error_class: Option<ErrorClass>,
    /// Operator-facing failure text. Must be redacted: it lands in a
    /// readable row and in the audit payload.
    pub error: Option<String>,
    /// Handler's success payload, for `to == Succeeded`.
    pub result: Option<serde_json::Value>,
    /// Who to record in the audit row. A worker's actor is the engine, not
    /// the human who submitted — the submit audit already names the human.
    pub actor: String,
}

impl Settlement {
    /// Verified done.
    pub fn succeeded(actor: impl Into<String>, result: Option<serde_json::Value>) -> Self {
        Self {
            to: JobState::Succeeded,
            not_before: None,
            error_class: None,
            error: None,
            result,
            actor: actor.into(),
        }
    }

    /// Transient failure; retry at `not_before`.
    pub fn retryable(
        actor: impl Into<String>,
        not_before: Timestamp,
        error_class: ErrorClass,
        error: impl Into<String>,
    ) -> Self {
        Self {
            to: JobState::FailedRetryable,
            not_before: Some(not_before),
            error_class: Some(error_class),
            error: Some(error.into()),
            result: None,
            actor: actor.into(),
        }
    }

    /// Will fail the same way forever.
    pub fn permanent(
        actor: impl Into<String>,
        error_class: ErrorClass,
        error: impl Into<String>,
    ) -> Self {
        Self {
            to: JobState::FailedPermanent,
            not_before: None,
            error_class: Some(error_class),
            error: Some(error.into()),
            result: None,
            actor: actor.into(),
        }
    }

    /// The external call's outcome is unknown. The job goes to
    /// `ambiguous`, and only an observation may resolve it.
    pub fn ambiguous(actor: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            to: JobState::Ambiguous,
            not_before: None,
            error_class: Some(ErrorClass::Ambiguous),
            error: Some(error.into()),
            result: None,
            actor: actor.into(),
        }
    }

    /// Park for a human.
    pub fn needs_operator(actor: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            to: JobState::NeedsOperator,
            not_before: None,
            error_class: Some(ErrorClass::NeedsOperator),
            error: Some(error.into()),
            result: None,
            actor: actor.into(),
        }
    }

    /// The worker honored a cancel request at a step boundary. No external
    /// effect is in flight — if one is, report `ambiguous` instead.
    pub fn cancelled(actor: impl Into<String>) -> Self {
        Self {
            to: JobState::Cancelled,
            not_before: None,
            error_class: None,
            error: None,
            result: None,
            actor: actor.into(),
        }
    }
}

/// The orchestrator's durable state: jobs, their leases, and the schedules
/// that materialize them.
#[async_trait]
pub trait JobPort: Send + Sync {
    // --- submission ----------------------------------------------------

    /// Persist a job *before* the caller is answered (invariant I1).
    ///
    /// If `new.idempotency_key` is `Some` and a job with that key already
    /// exists, the existing job is returned unchanged — no second row, no
    /// error. That is the whole duplicate-submission story: callers cannot
    /// double-enqueue by retrying.
    async fn submit_job(&self, new: NewJob) -> Result<Job, AppError>;

    async fn get_job(&self, id: JobId) -> Result<Option<Job>, AppError>;

    /// Newest-first listing for `sovereign job list`. `limit` bounds the
    /// read; there is no offset paging in V0 because nobody may resize a
    /// table under a running daemon.
    async fn list_jobs(
        &self,
        state: Option<JobState>,
        kind: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Job>, AppError>;

    /// Return bounded-cardinality aggregate counts for one registered job kind.
    /// Adapters should use a grouped database query; the default fails closed
    /// rather than loading an unbounded job table during a metrics scrape.
    async fn metrics_for_kind(&self, _kind: &str) -> Result<JobMetricsSnapshot, AppError> {
        Err(AppError::unsupported(
            "this job adapter does not expose aggregate metrics",
        ))
    }

    // --- execution -----------------------------------------------------

    /// Hand exactly one due job to `owner`.
    ///
    /// One short write transaction, no network I/O anywhere near it. The
    /// claim:
    ///   * takes `queued` rows only, and only once `not_before` has elapsed;
    ///   * skips a job whose `target_scope` already has a job in a
    ///     lease-holding state — that is post-crash invariant I3, enforced
    ///     here rather than negotiated between workers. A stale lease still
    ///     holds its scope until `reclaim_expired_leases` frees it, so an
    ///     abandoned job cannot be run in parallel with its own replacement;
    ///   * bumps `fencing_token`, so a worker that survives its own lease
    ///     expiry is provably the stale one.
    ///
    /// `Ok(None)` means nothing was due. That is not an error and must not
    /// be retried in a tight loop.
    async fn claim_job(
        &self,
        owner: &str,
        lease_secs: i64,
        now: Timestamp,
    ) -> Result<Option<Claim>, AppError>;

    /// Hand an *unresolved* job to an inspector: `ambiguous` or `timed_out`
    /// becomes `inspecting`.
    ///
    /// This is a second acquire path, not a state edit, because `inspecting`
    /// holds a lease: it needs an owner and a fence like any claim. A caller
    /// that merely wrote the state would leave a leaseless `inspecting` row
    /// the schema refuses and no settle could ever finish.
    ///
    /// `attempt` does **not** move. An inspection is an observation, not
    /// another try at the effect, and charging it to the retry budget would
    /// let a slow external system consume the attempts a job never used.
    async fn claim_inspection(
        &self,
        owner: &str,
        lease_secs: i64,
        now: Timestamp,
    ) -> Result<Option<Claim>, AppError>;

    /// Durable progress mid-step, CAS'd on the fence. A `Stale` answer
    /// means the worker must stop; it must *not* re-read and rewrite.
    ///
    /// `progress` is the *progress* half of the checkpoint. The port merges
    /// it into the stored document and preserves the submission's `params`:
    /// a handler that could write the whole document could also destroy the
    /// input its next attempt resumes from.
    async fn save_checkpoint(
        &self,
        id: JobId,
        fencing_token: i64,
        progress: &serde_json::Value,
    ) -> Result<Fenced, AppError>;

    /// Move a *leased* job to another leased state without giving the lease
    /// up — the engine's `running -> inspecting` edge.
    async fn advance(
        &self,
        id: JobId,
        fencing_token: i64,
        to: JobState,
        actor: &str,
    ) -> Result<Fenced, AppError>;

    /// Extend this claim's lease. `Stale` means the lease already expired
    /// and was taken: stop.
    async fn renew_lease(
        &self,
        id: JobId,
        fencing_token: i64,
        lease_secs: i64,
        now: Timestamp,
    ) -> Result<Fenced, AppError>;

    /// Report the end of an attempt and release the lease.
    async fn settle_job(&self, id: JobId, fencing_token: i64, set: Settlement) -> Result<Fenced, AppError>;

    // --- operator surface ----------------------------------------------

    /// Request cancellation.
    ///
    /// A `queued` job is cancelled outright; a `running` one gets
    /// `cancel_requested` set and is expected to honor it at its next step
    /// boundary — a cancel cannot reach into an external call already in
    /// flight. `awaiting_approval` is cancelled outright too: it has done
    /// nothing.
    ///
    /// Returns the state the job is in after the request.
    async fn request_cancel(&self, id: JobId, actor: &str) -> Result<JobState, AppError>;

    /// An operator action on a non-leased job: `approve`
    /// (`awaiting_approval -> queued`), `resume` (`needs_operator ->
    /// queued`), `close` (`needs_operator -> closed`).
    ///
    /// The FSM decides legality; a transition the machine refuses is
    /// `AppError::InvalidTransition`, which the CLI reports as a conflict
    /// rather than a failure.
    async fn operator_transition(
        &self,
        id: JobId,
        to: JobState,
        actor: &str,
    ) -> Result<Job, AppError>;

    // --- sweeping ------------------------------------------------------

    /// Requeue jobs whose lease expired: the worker died, paused past its
    /// lease, or was partitioned. `attempt` counts the abandoned try, so
    /// the budget cannot be evaded by crashing on purpose.
    ///
    /// Returns the requeued ids (for the audit summary and for tests).
    async fn reclaim_expired_leases(&self, now: Timestamp) -> Result<Vec<JobId>, AppError>;

    /// End the jobs whose `deadline` has passed.
    ///
    /// Two answers, split by whether anybody ever started the work: a job
    /// that never ran has no unknown effect and is `cancelled`; one that did
    /// may have landed something, so it becomes `timed_out` and only an
    /// observation may resolve it. A deadline is not a failure verdict.
    async fn expire_deadlines(&self, now: Timestamp) -> Result<Vec<JobId>, AppError>;

    /// Re-arm retryable jobs whose backoff has elapsed, and fail
    /// permanently the ones that have run out of attempts.
    ///
    /// Both halves are one method because they are one decision: "may this
    /// run again?" The answer must not depend on which loop got there
    /// first.
    async fn rearm_retryables(&self, now: Timestamp) -> Result<Vec<JobId>, AppError>;

    // --- schedules ------------------------------------------------------

    /// Insert or update the schedule for `new.kind` (one schedule per kind
    /// is the materialization contract: the engine ensures its set on
    /// startup and cannot duplicate it by doing so twice).
    async fn ensure_schedule(&self, new: NewSchedule) -> Result<Schedule, AppError>;

    async fn list_schedules(&self) -> Result<Vec<Schedule>, AppError>;

    /// Enabled schedules whose `next_run_at` has elapsed, oldest slot
    /// first. Bounded so a long outage cannot produce an unbounded batch.
    ///
    /// Only interval schedules are listed. A cron-only row is a
    /// declaration for the operator to read; nothing here parses it, so
    /// listing it would make it due on every tick forever.
    async fn due_schedules(&self, now: Timestamp, limit: i64) -> Result<Vec<Schedule>, AppError>;

    /// CAS-advance a schedule past `slot`. Returns `false` when
    /// `next_run_at` had already moved on — i.e. another tick (or another
    /// daemon) materialized this slot, which is exactly the duplicate the
    /// stored slot is there to catch.
    ///
    /// `next` must be strictly after `slot`: an advance that does not move
    /// the clock forward is a schedule that fires the same slot forever,
    /// and the port refuses it rather than trusting the caller's arithmetic.
    async fn advance_schedule(
        &self,
        id: ScheduleId,
        slot: Timestamp,
        next: Timestamp,
        now: Timestamp,
    ) -> Result<bool, AppError>;

    async fn set_schedule_enabled(
        &self,
        id: ScheduleId,
        enabled: bool,
        actor: &str,
    ) -> Result<Schedule, AppError>;

    // --- agent commands (Phase 11.4) -----------------------------------

    /// Enqueue a command for an agent worker. Idempotent on (job_id, fencing_token).
    async fn enqueue_command(&self, cmd: AgentCommand) -> Result<AgentCommand, AppError>;

    /// Fetch pending commands for a server, up to limit.
    async fn pending_commands(
        &self,
        server_id: ServerId,
        limit: i64,
        now: Timestamp,
    ) -> Result<Vec<AgentCommand>, AppError>;

    /// Atomically validate the current server-agent lease and claim due
    /// commands whose job is still in a lease-holding state and whose command
    /// fence exactly matches the job's current fence and the job lease has
    /// not expired. `None` means the caller's agent epoch is stale; `Some([])` means it owns the session but no
    /// currently authorized command was due. Stale-attempt commands remain
    /// inert even when their delivery lease is pending/expired.
    async fn claim_agent_commands(
        &self,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _instance_epoch: i64,
        _limit: i64,
        _now: Timestamp,
        _delivery_lease_secs: i64,
    ) -> Result<Option<Vec<AgentCommand>>, AppError> {
        Err(AppError::unsupported("session-fenced command claiming is not supported by this job adapter"))
    }

    /// Claim first delivery or reclaim an expired delivery lease for the same
    /// command ID. This never creates a second command/effect identity.
    async fn mark_dispatched(
        &self,
        id: uuid::Uuid,
        at: Timestamp,
        lease_secs: i64,
    ) -> Result<bool, AppError>;

    /// Record an ack from an agent. Validates fencing_token against current job.
    async fn record_ack(
        &self,
        id: uuid::Uuid,
        server_id: ServerId,
        ack: CommandAck,
        at: Timestamp,
    ) -> Result<Fenced, AppError>;

    /// Record an acknowledgement only while the exact authenticated agent
    /// instance epoch still owns the server lease. Durable adapters must
    /// validate the lease and write the acknowledgement in one transaction.
    async fn record_ack_for_instance(
        &self,
        _id: uuid::Uuid,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _instance_epoch: i64,
        _ack: CommandAck,
        _at: Timestamp,
    ) -> Result<Fenced, AppError> {
        Err(AppError::unsupported("session-fenced command acknowledgement is not supported by this job adapter"))
    }

    /// Look up an agent command by id.
    async fn get_command(&self, id: uuid::Uuid) -> Result<Option<AgentCommand>, AppError>;

    /// Atomically authorize the last pre-effect inspection for an agent.
    /// Adapters must return a command only when its delivery state is still
    /// `dispatched`, its fencing token still matches the active job lease,
    /// and the exact authenticated agent instance still owns an unexpired
    /// server lease. This is deliberately stronger than `get_command`, which
    /// is only an administrative read and must never authorize a side effect.
    async fn get_executable_command_for_instance(
        &self,
        _id: uuid::Uuid,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _instance_epoch: i64,
        _at: Timestamp,
    ) -> Result<Option<AgentCommand>, AppError> {
        Err(AppError::unsupported("atomic session/job-fenced command inspection is not supported by this job adapter"))
    }

    /// Return true while any command has crossed the dispatch boundary and
    /// has not reached a terminal state. Decommission must wait for these rows.
    async fn has_dispatched_commands(&self, server_id: ServerId) -> Result<bool, AppError>;

    /// Expire commands that are still pending for a server. Dispatched commands
    /// remain ackable so an in-flight effect can settle during drain.
    async fn expire_commands(&self, server_id: ServerId) -> Result<u64, AppError>;
}
