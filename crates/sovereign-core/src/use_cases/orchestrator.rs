// The orchestrator engine — the only thing in the system that turns a
// durable `job` row into an executed effect (plan §8.2).
//
// Everything the engine knows about work lives in the database. It owns no
// queue, no "currently deploying" set, no in-memory attempt counters: those
// would be a second, unofficial copy of the truth that a restart silently
// empties. What it does own is the *shape* of execution — claim, run,
// settle, sweep, materialize — and the two invariants only a process can
// hold:
//
//   1. **A worker never outruns its lease.** Storage hands a reclaimed
//      job's `target_scope` to a replacement as soon as the sweeper requeues
//      it, and a replacement running beside the worker it replaces is
//      exactly the deploy-racing-rollback race the scope exists to prevent.
//      So the engine cancels its own stale workers and, after a bounded
//      grace, aborts them. Fencing is the backstop for a handler that
//      ignores the cancel; the abort is what keeps invariant I3 true inside
//      this process too.
//   2. **Exactly one task settles a job.** Handlers run on worker tasks and
//      write only checkpoints; the state transition is applied by the tick
//      task from the settlement the worker returned. There is therefore no
//      moment in which two tasks both believe they closed the row.
//
// The failure taxonomy is dispatched by `settle_for`, a pure function:
// retryable → backoff, permanent → terminal, ambiguous → the inspect path,
// compensatable → the handler's own compensation or escalation,
// needs-operator → parked. No branch mentions `max_attempts`, because
// exhaustion is the sweeper's decision (`rearm_retryables`) — a handler that
// could grant itself retries by declaring its own failure retryable would
// make the budget meaningless.
//
// `tick(now)` takes its clock as an argument, and all lease, deadline and
// schedule arithmetic is relative to that instant. That is what makes the
// crash matrix of §9.3 testable without sleeping — and the reason
// `JobContext` holds no clock at all: a worker asks the engine (through its
// cancellation token) whether it still owns the job rather than reasoning
// about time on its own.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::domain::{backoff_secs, ErrorClass, Job, JobId, JobState, NewSchedule, Timestamp};
use crate::error::AppError;
use crate::ports::jobs::{Claim, Fenced, JobPort, Settlement};

/// The audit actor for every transition the engine itself causes. It starts
/// with `system` so `Actor::from_str_loose` resolves it to `Actor::System`,
/// the only identity that may move a job without a human.
pub const ENGINE_ACTOR: &str = "system:orchestrator";

/// How long a worker gets to notice its lease was taken and return an
/// honest settlement before it is aborted.
///
/// A real-time constant, not a tick-scaled one: it is paid once, only by a
/// tick whose worker actually lapsed, and its whole purpose is to bound how
/// long a hung handler can hold a concurrency slot.
const LEASE_GRACE: Duration = Duration::from_secs(2);

/// Poll interval inside the shutdown drain.
const DRAIN_POLL: Duration = Duration::from_millis(50);

/// The default `lease_owner` identity. Multi-host execution (plan §13) needs
/// every claimer distinguishable in that column, which is why this is a
/// constructor knob and not a constant.
fn default_owner() -> String {
    format!("engine:{}", std::process::id())
}

/// Engine policy. Every field is a knob the daemon's composition root may
/// turn; the defaults are the plan's.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Time between ticks. Idle ticks are a handful of indexed reads, so
    /// this is also the latency from "an operator submitted a job" to "a
    /// worker holds it".
    pub tick: Duration,
    /// Lease TTL handed to the claim. A handler needing longer must call
    /// `JobContext::renew_lease`.
    pub lease_secs: i64,
    /// Worker pool ceiling. Small on purpose: the reference host is 2 vCPU,
    /// and the effects that matter are already serialized per app.
    pub max_concurrent: usize,
    /// Consecutive storage-shaped failures before the engine stops
    /// *starting* work and readiness flips false (§9.3's disk-full row).
    pub stall_after: u32,
    /// Backoff base and ceiling for a retryable failure. `backoff_secs`
    /// gives the shape; the engine adds the jitter.
    pub backoff_base_secs: i64,
    pub backoff_max_secs: i64,
    /// Upper bound on jitter, in seconds. Enough to de-phase a hundred apps
    /// that all failed on the same tick.
    pub jitter_max_secs: i64,
    /// Schedules materialized per tick — the bound that keeps a month-long
    /// outage from becoming a month-long batch.
    pub schedule_batch: i64,
    /// How long `run` waits for in-flight handlers on shutdown before
    /// aborting them (the bounded drain, §9.3's last row).
    pub shutdown_grace: Duration,
    /// Filesystem to guard before starting new work. `None` disables the
    /// guard (used by unit tests and non-daemon embedders).
    pub disk_path: Option<PathBuf>,
    /// Minimum available space in MiB before new work is paused.
    pub min_free_mb: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(5),
            lease_secs: 60,
            max_concurrent: 4,
            stall_after: 5,
            backoff_base_secs: 5,
            backoff_max_secs: 300,
            jitter_max_secs: 5,
            schedule_batch: 32,
            shutdown_grace: Duration::from_secs(10),
            disk_path: None,
            min_free_mb: 512,
        }
    }
}

/// Why a worker stopped doing its handler's work. Four answers, because the
/// engine must not confuse them: an operator cancel, a daemon shutdown, a
/// lost lease, and an unreadable row are different *settlements*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbortReason {
    /// An operator asked this job to stop, observed at a step boundary.
    Operator,
    /// The engine tripped the token because the daemon is shutting down.
    Shutdown,
    /// The lease or deadline lapsed: this worker no longer owns the row, so
    /// its answer is not recorded and the sweeper (or the new owner)
    /// settles it.
    FenceLost,
    /// The job's own state could not be read. Not a verdict on the work.
    Storage(String),
}

impl AbortReason {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Shutdown => "shutdown",
            Self::FenceLost => "fence_lost",
            Self::Storage(_) => "storage",
        }
    }

    /// The text recorded on the row. Operator-facing, so it says what
    /// happened to the job, not which internal flag fired.
    fn detail(&self) -> String {
        match self {
            Self::Operator => "cancelled on request at a step boundary".to_string(),
            Self::Shutdown => "daemon shut down during this attempt".to_string(),
            Self::FenceLost => {
                "this worker's lease lapsed; another owner (or the sweeper) answered for it"
                    .to_string()
            }
            Self::Storage(e) => format!("the job's cancel flag could not be read: {e}"),
        }
    }
}

impl From<AbortReason> for JobFailure {
    fn from(reason: AbortReason) -> Self {
        // The class is a fallback for a handler that forwards the reason
        // itself; `settle_for` dispatches on the recorded reason first.
        let class = match reason {
            AbortReason::Operator => ErrorClass::Permanent,
            AbortReason::Shutdown | AbortReason::FenceLost => ErrorClass::Ambiguous,
            AbortReason::Storage(_) => ErrorClass::Retryable,
        };
        Self {
            class,
            error: reason.detail(),
        }
    }
}

/// A handler's failure, classified. Choosing `Retryable` for something that
/// will fail identically forever is the handler's tax to pay — the budget
/// ends it — which is why the taxonomy is worth the enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFailure {
    pub class: ErrorClass,
    pub error: String,
}

impl JobFailure {
    pub fn new(class: ErrorClass, error: impl Into<String>) -> Self {
        Self {
            class,
            error: error.into(),
        }
    }
    pub fn retryable(error: impl Into<String>) -> Self {
        Self::new(ErrorClass::Retryable, error)
    }
    pub fn permanent(error: impl Into<String>) -> Self {
        Self::new(ErrorClass::Permanent, error)
    }
    pub fn ambiguous(error: impl Into<String>) -> Self {
        Self::new(ErrorClass::Ambiguous, error)
    }
    pub fn compensatable(error: impl Into<String>) -> Self {
        Self::new(ErrorClass::Compensatable, error)
    }
    pub fn needs_operator(error: impl Into<String>) -> Self {
        Self::new(ErrorClass::NeedsOperator, error)
    }
}

/// The honest default for an error a handler did not classify (§8.2):
/// anything that will fail the same way forever is permanent, everything
/// else is retryable. `Validation`/`Unauthorized`/`NotFound`/an illegal
/// transition are caller bugs; `Upstream`/`Storage` may genuinely be
/// transient.
impl From<AppError> for JobFailure {
    fn from(e: AppError) -> Self {
        let class = match &e {
            AppError::Validation(_)
            | AppError::Unauthorized(_)
            | AppError::Unauthenticated(_)
            | AppError::NotFound(_)
            | AppError::InvalidTransition(_, _, _)
            | AppError::DeploymentInProgress(_) => ErrorClass::Permanent,
            _ => ErrorClass::Retryable,
        };
        Self {
            class,
            error: e.to_string(),
        }
    }
}

/// What a handler produced: an optional success payload (redacted — it lands
/// in `job.result_json` and in the audit), or a classified failure.
pub type HandlerResult = Result<Option<serde_json::Value>, JobFailure>;

/// Everything a handler may know and do.
///
/// The fields are the job as it was at claim time; the methods are the only
/// routes to the database. A handler cannot rewrite `params` (the port
/// merges progress and preserves them), cannot settle its own job, and
/// cannot keep working once the engine has taken the row back —
/// `check_cancel` is the step boundary, and calling it is cheap.
pub struct JobContext {
    pub job_id: JobId,
    pub kind: String,
    pub scope: Option<String>,
    /// Attempts started, *including* this one.
    pub attempt: i64,
    pub max_attempts: i64,
    pub fencing_token: i64,
    pub lease_secs: i64,
    pub params: Option<serde_json::Value>,
    /// The progress a previous attempt checkpointed, if any — the resume
    /// point, not a hint.
    pub progress: Option<serde_json::Value>,
    jobs: Arc<dyn JobPort>,
    cancel: CancellationToken,
    draining: Arc<AtomicBool>,
    lease_deadline: Arc<AtomicI64>,
    fenced_out: AtomicBool,
    abort: StdMutex<Option<AbortReason>>,
}

impl JobContext {
    /// Durable progress. `Ok(Fenced::Stale)` means the row is somebody
    /// else's now: the handler must stop, and the engine will not record
    /// whatever it goes on to return.
    pub async fn save_progress(&self, progress: &serde_json::Value) -> Result<Fenced, AppError> {
        let answer = self
            .jobs
            .save_checkpoint(self.job_id, self.fencing_token, progress)
            .await?;
        if answer == Fenced::Applied {
            sovereign_faults::at(sovereign_faults::JOB_AFTER_CHECKPOINT);
        }
        self.note_fence(answer);
        Ok(answer)
    }

    /// Give a nested use case only the authority to append progress for this
    /// exact job claim. It cannot settle or reassign the durable job.
    pub fn progress_writer(&self) -> crate::ports::JobProgressWriter {
        crate::ports::JobProgressWriter::new(
            Arc::clone(&self.jobs),
            self.job_id,
            self.fencing_token,
        )
    }

    /// Extend the lease. A long handler is expected to call this between
    /// steps; the alternative is being cancelled mid-effect by a watchdog
    /// that cannot tell slow from dead.
    pub async fn renew_lease(&self) -> Result<Fenced, AppError> {
        let answer = self
            .jobs
            .renew_lease(
                self.job_id,
                self.fencing_token,
                self.lease_secs,
                // The durable lease is stamped from the real clock because
                // that is the instant every other reader (the sweeper, the
                // CLI, a second daemon) compares against. `tick(now)` passes
                // `Timestamp::now()` too, so in a running engine the two
                // bases are the same one.
                Timestamp::now(),
            )
            .await?;
        if answer.is_applied() {
            // Advanced in the engine's own time base by exactly what the
            // port was asked for, so the watchdog and the row agree that
            // this worker is still current.
            self.lease_deadline
                .fetch_add(self.lease_secs.max(1), Ordering::AcqRel);
        } else {
            self.note_fence(answer);
        }
        Ok(answer)
    }

    /// The step boundary. `Err` as soon as this worker's right to continue
    /// is gone, and it stays `Err`: the first reason wins, so a cancel that
    /// arrives after a shutdown cannot rewrite history.
    pub async fn check_cancel(&self) -> Result<(), AbortReason> {
        if let Some(reason) = self.abort_reason() {
            return Err(reason);
        }
        if self.draining.load(Ordering::Acquire) {
            return Err(self.record(AbortReason::Shutdown));
        }
        // The engine trips this token only when the lease or deadline
        // lapsed — which means the row is no longer ours to answer.
        if self.cancel.is_cancelled() {
            return Err(self.record(AbortReason::FenceLost));
        }
        // The expensive half: an operator's cancel is only visible in the
        // database, and a step boundary is where it is affordable to look.
        match self.jobs.get_job(self.job_id).await {
            Ok(Some(row)) if row.cancel_requested => Err(self.record(AbortReason::Operator)),
            Ok(_) => Ok(()),
            Err(e) => Err(self.record(AbortReason::Storage(e.to_string()))),
        }
    }

    /// Await the cancellation instead of polling it — for a handler sitting
    /// on a long external call that wants to come back promptly.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn is_fenced_out(&self) -> bool {
        self.fenced_out.load(Ordering::Acquire)
    }

    pub fn abort_reason(&self) -> Option<AbortReason> {
        self.abort.lock().expect("job context abort slot").clone()
    }

    fn record(&self, reason: AbortReason) -> AbortReason {
        let mut slot = self.abort.lock().expect("job context abort slot");
        if slot.is_none() {
            *slot = Some(reason.clone());
        }
        slot.clone().expect("assigned above")
    }

    fn note_fence(&self, answer: Fenced) {
        if answer == Fenced::Stale {
            self.fenced_out.store(true, Ordering::Release);
            self.record(AbortReason::FenceLost);
        }
    }
}

/// What a worker is asked to do for one kind.
///
/// `run` is at-least-once: it may be entered again after a crash, resuming
/// from `ctx.progress`, so every effect must be idempotent, checkpointed, or
/// both. `inspect` answers a different question — *did the effect land?* —
/// and must not reissue it. Its default parks the job for a human, which is
/// the conservative answer: an adapter that cannot observe may not guess.
#[async_trait]
pub trait JobHandler: Send + Sync {
    async fn run(&self, ctx: &JobContext) -> HandlerResult;

    async fn inspect(&self, _ctx: &JobContext) -> HandlerResult {
        Err(JobFailure::needs_operator(
            "this job kind has no inspect() implementation, so an ambiguous outcome \
             cannot be observed here; resolve it by hand or add the observation",
        ))
    }

    /// Undo the effect `run` started. Called only after `run` returned
    /// `Compensatable`; the default declines, which escalates to an operator
    /// instead of pretending the world was restored.
    async fn compensate(&self, _ctx: &JobContext) -> HandlerResult {
        Err(JobFailure::needs_operator(
            "the handler reported a compensatable failure but declares no \
             compensation; the half-applied effect needs an operator",
        ))
    }

    /// Which handler is speaking, for messages.
    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
}

/// What a worker task came back with — the only channel between it and the
/// tick task.
#[derive(Debug, Clone)]
struct WorkerDone {
    result: HandlerResult,
    abort: Option<AbortReason>,
    fenced_out: bool,
}

/// One running worker's engine-side bookkeeping.
struct Worker {
    claim: Claim,
    cancel: CancellationToken,
    /// Lease deadline in the tick's time base: `Claim::lease_expires_at`,
    /// extended by `JobContext::renew_lease`.
    lease_deadline: Arc<AtomicI64>,
    handle: JoinHandle<WorkerDone>,
}

impl Worker {
    /// The instant this worker must have stopped by: its lease, or the job's
    /// absolute deadline, whichever comes first.
    fn hard_deadline(&self) -> i64 {
        let lease = self.lease_deadline.load(Ordering::Acquire);
        match self.claim.job.deadline {
            Some(deadline) => lease.min(deadline.as_secs()),
            None => lease,
        }
    }
}

/// What one tick did. Returned rather than logged so the tests (and
/// `sovereign job tick`) assert on behavior instead of prose, in the same
/// shape as `ReconcileOutcome`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Settlements that landed.
    pub settled: usize,
    /// Settlements the fence refused — correct, and the whole point of
    /// fencing, so counted apart from `failures`.
    pub refused: usize,
    pub reclaimed: usize,
    pub expired: usize,
    pub rearmed: usize,
    pub materialized: usize,
    pub claimed: usize,
    /// Workers aborted for outrunning their lease.
    pub aborted: usize,
    /// Port calls that failed.
    pub failures: usize,
    pub stalled: bool,
    /// New work was paused because free disk space is below policy or could
    /// not be measured. Existing work was still settled before this check.
    pub disk_low: bool,
}

/// The readiness surface for §19's `/readyz`: a handle the HTTP layer holds
/// without reaching into the engine.
#[derive(Debug, Default)]
pub struct EngineStatus {
    stalled: AtomicBool,
    workers: AtomicUsize,
    consecutive_errors: AtomicU32,
    storage_errors: AtomicU64,
    ticks: AtomicU64,
    last_tick_at: AtomicI64,
    disk_low: AtomicBool,
}

impl EngineStatus {
    /// Whether the engine has paused *starting* work on storage failures.
    pub fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::Acquire)
    }

    pub fn workers(&self) -> usize {
        self.workers.load(Ordering::Acquire)
    }

    pub fn ticks(&self) -> u64 {
        self.ticks.load(Ordering::Acquire)
    }

    pub fn storage_errors(&self) -> u64 {
        self.storage_errors.load(Ordering::Acquire)
    }

    /// Whether new work is paused by the disk watermark guard.
    pub fn disk_low(&self) -> bool {
        self.disk_low.load(Ordering::Acquire)
    }

    /// The last tick that completed, in the tick's own time base (`None`
    /// until the first one).
    pub fn last_tick_at(&self) -> Option<Timestamp> {
        let raw = self.last_tick_at.load(Ordering::Acquire);
        (raw > 0).then_some(Timestamp(raw))
    }

    /// Full readiness calculation with closed reason enum.
    pub fn readiness(&self, now: Timestamp, tolerance: Duration) -> Readiness {
        let mut reasons = Vec::new();
        if self.is_stalled() {
            reasons.push(ReadinessReason::Stalled);
        }
        if self.disk_low() {
            reasons.push(ReadinessReason::Disk);
        }
        match self.last_tick_at() {
            None => reasons.push(ReadinessReason::NoTick),
            Some(last) => {
                if (now - last).as_secs().max(0) as u64 > tolerance.as_secs() {
                    reasons.push(ReadinessReason::TickOverdue);
                }
            }
        }
        Readiness {
            ready: reasons.is_empty(),
            reasons,
        }
    }

    /// Ready = not stalled on storage errors, and having ticked within
    /// `tolerance`. A wedged loop fails the second half even when every
    /// individual call succeeded, which is what a watchdog needs: §19.1
    /// splits liveness ("the process is up") from this ("the process is
    /// still doing its job").
    pub fn is_ready(&self, now: Timestamp, tolerance: Duration) -> bool {
        self.readiness(now, tolerance).ready
    }
}

/// A closed enum of reasons why readiness failed. Never free text with internal detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessReason {
    Stalled,
    NoTick,
    TickOverdue,
    Storage,
    Disk,
}

/// The structured answer to "can the process still do its job?".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    pub ready: bool,
    pub reasons: Vec<ReadinessReason>,
}

/// A readable snapshot for the CLI and TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSnapshot {
    pub stalled: bool,
    pub disk_low: bool,
    pub workers: usize,
    pub last_tick_at: Option<Timestamp>,
    pub ticks: u64,
    pub storage_errors: u64,
}

/// Map open-set job kinds to a bounded metrics label domain.
/// Registered kinds come from the finite engine handler registry; unknown
/// kinds are untrusted persisted input and share one fixed bucket.
fn bounded_job_kind_label<'a>(kind: &'a str, registered: bool) -> &'a str {
    if registered { kind } else { "unregistered" }
}

/// The engine.
pub struct Engine {
    jobs: Arc<dyn JobPort>,
    config: EngineConfig,
    registry: HashMap<String, Arc<dyn JobHandler>>,
    owner: String,
    workers: Mutex<HashMap<JobId, Worker>>,
    draining: Arc<AtomicBool>,
    status: Arc<EngineStatus>,
    wake: Arc<tokio::sync::Notify>,
}

impl Engine {
    pub fn new(jobs: Arc<dyn JobPort>) -> Self {
        Self::with_config(jobs, EngineConfig::default())
    }

    pub fn with_config(jobs: Arc<dyn JobPort>, config: EngineConfig) -> Self {
        Self {
            jobs,
            config,
            registry: HashMap::new(),
            owner: default_owner(),
            workers: Mutex::new(HashMap::new()),
            draining: Arc::new(AtomicBool::new(false)),
            status: Arc::new(EngineStatus::default()),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Wake notification handle so events that submit work can wake the engine immediately.
    pub fn wake_handle(&self) -> Arc<tokio::sync::Notify> {
        self.wake.clone()
    }

    /// Name this claimer reports as `job.lease_owner`.
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    /// Register a handler for one kind. The registry is an open set (a kind
    /// is a string), which is what lets an adapter crate add work without a
    /// migration — but an unregistered kind is still *claimed*, and a claim
    /// starts an attempt. Register everything before you start.
    pub fn register(mut self, kind: impl Into<String>, handler: Arc<dyn JobHandler>) -> Self {
        self.registry.insert(kind.into(), handler);
        self
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// The readiness handle, cheap to clone.
    pub fn status(&self) -> Arc<EngineStatus> {
        Arc::clone(&self.status)
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        EngineSnapshot {
            stalled: self.status.is_stalled(),
            disk_low: self.status.disk_low(),
            workers: self.status.workers(),
            last_tick_at: self.status.last_tick_at(),
            ticks: self.status.ticks(),
            storage_errors: self.status.storage_errors(),
        }
    }

    pub fn registered_kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.registry.keys().cloned().collect();
        kinds.sort();
        kinds
    }

    /// Declare the periodic work this daemon runs. Called from the
    /// composition root on every start: `ensure_schedule` is idempotent on
    /// (kind, cron_text) and never rewinds `next_run_at`, so restarting does
    /// not reschedule a slot that already fired.
    pub async fn install_schedules(&self, specs: Vec<NewSchedule>) -> Result<usize, AppError> {
        let mut installed = 0;
        for spec in specs {
            self.jobs.ensure_schedule(spec).await?;
            installed += 1;
        }
        info!(
            schedules = installed,
            kinds = ?self.registered_kinds(),
            "orchestrator: schedules installed"
        );
        Ok(installed)
    }

    /// One full tick. `now` is the tick's clock; lease, deadline and schedule
    /// arithmetic are all relative to it.
    ///
    /// Infallible by construction. A supervisor that returned `Err` on a
    /// storage failure would have to be re-spawned by something else with
    /// the same storage, so failures are counted (and flip the stall flag)
    /// instead of propagated.
    pub async fn tick(&self, now: Timestamp) -> TickReport {
        let mut report = TickReport::default();

        // 1. Workers that finished: settle them before anything new starts.
        self.reap(now, &mut report).await;

        // 2. Workers that outran their lease or deadline: cancel, grace,
        //    abort. Before the sweep, so this process never runs two jobs
        //    for one scope at the same time.
        self.enforce_leases(now, &mut report).await;

        // 3. The sweep — everything that has to be true for the queue to
        //    make sense. It runs even while stalled, because it is also the
        //    probe that ends the stall.
        self.sweep(now, &mut report).await;

        if self.status.is_stalled() {
            // §9.3's storage-full row: pause *starting* work. Reaping,
            // lease enforcement and sweeping already ran above.
            report.stalled = true;
            debug!("orchestrator: stalled on storage errors, not starting new work");
            self.finish(now, &report);
            return report;
        }

        if let Some(path) = self.config.disk_path.as_deref() {
            let available = crate::use_cases::disk::free_mb(path);
            let low = available.map(|free| free < self.config.min_free_mb).unwrap_or(true);
            self.status.disk_low.store(low, Ordering::Release);
            if low {
                report.disk_low = true;
                metrics::gauge!("sovereign_engine_disk_low").set(1.0);
                warn!(
                    path = %path.display(),
                    available_mb = ?available,
                    min_free_mb = self.config.min_free_mb,
                    "orchestrator: disk watermark reached; pausing new work"
                );
                self.finish(now, &report);
                return report;
            }
            metrics::gauge!("sovereign_engine_disk_low").set(0.0);
        }

        // 4. Due slots become jobs — before the claim, so this tick can run
        //    the work its own schedule just produced.
        self.materialize(now, &mut report).await;

        // 5. Fill the pool: queued work first, then unresolved outcomes.
        self.fill_pool(now, false, &mut report).await;
        self.fill_pool(now, true, &mut report).await;

        self.finish(now, &report);
        report
    }

    /// Run until `cancel` is tripped, then drain.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) -> Result<(), AppError> {
        info!(
            tick = ?self.config.tick,
            lease_secs = self.config.lease_secs,
            max_concurrent = self.config.max_concurrent,
            owner = %self.owner,
            kinds = ?self.registered_kinds(),
            "orchestrator started"
        );
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.wake.notified() => {
                    let _ = self.tick(Timestamp::now()).await;
                }
                _ = sleep(self.config.tick) => {
                    let report = self.tick(Timestamp::now()).await;
                    if report.stalled {
                        warn!(
                            failures = report.failures,
                            errors = self.snapshot().storage_errors,
                            "orchestrator tick ran while stalled"
                        );
                    } else if report.claimed + report.settled + report.materialized > 0 {
                        debug!(
                            claimed = report.claimed,
                            settled = report.settled,
                            materialized = report.materialized,
                            reclaimed = report.reclaimed,
                            refused = report.refused,
                            "orchestrator tick"
                        );
                    }
                }
            }
        }
        self.drain().await;
        info!("orchestrator stopped");
        Ok(())
    }

    // --- internals -------------------------------------------------------

    /// Bounded shutdown: stop starting work, ask every worker to stop, give
    /// them `shutdown_grace` to come back with an honest answer, abort the
    /// rest.
    ///
    /// An aborted worker is deliberately *not* settled. We cannot know
    /// whether its external call landed, and `failed_retryable` would
    /// reissue it; leaving the row `running` means its lease expires on
    /// restart and the sweeper resumes it from its checkpoint, which is
    /// §8.1's contract. A worker that did return reports why it stopped, and
    /// `settle_for` routes the shutdown case to `ambiguous` — the inspect
    /// path — because that handler knows it was interrupted.
    async fn drain(&self) {
        self.draining.store(true, Ordering::Release);
        let pending: Vec<CancellationToken> = {
            let workers = self.workers.lock().await;
            workers.values().map(|w| w.cancel.clone()).collect()
        };
        if pending.is_empty() {
            return;
        }
        info!(
            workers = pending.len(),
            grace = ?self.config.shutdown_grace,
            "orchestrator: draining in-flight jobs"
        );
        for cancel in &pending {
            cancel.cancel();
        }
        let deadline = tokio::time::Instant::now() + self.config.shutdown_grace;
        loop {
            let mut report = TickReport::default();
            self.reap(Timestamp::now(), &mut report).await;
            if self.workers.lock().await.is_empty() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            sleep(DRAIN_POLL).await;
        }
        let stuck: Vec<JobId> = self.workers.lock().await.keys().copied().collect();
        for id in stuck {
            let worker = self.workers.lock().await.remove(&id);
            let Some(worker) = worker else { continue };
            worker.handle.abort();
            self.status.workers.fetch_sub(1, Ordering::AcqRel);
            warn!(
                job = %id,
                kind = %worker.claim.job.kind,
                "orchestrator: shutdown grace expired with the worker still inside a step; \
                 leaving the row to its lease so the next start inspects instead of reissuing"
            );
        }
    }

    /// Settle every worker that has returned.
    ///
    /// `JoinHandle::await` on a *finished* handle resolves without yielding,
    /// which is what makes it safe to remove and await under the map lock:
    /// no other tick can interleave a claim between the two.
    async fn reap(&self, now: Timestamp, report: &mut TickReport) {
        let finished: Vec<JobId> = {
            let workers = self.workers.lock().await;
            workers
                .iter()
                .filter(|(_, w)| w.handle.is_finished())
                .map(|(id, _)| *id)
                .collect()
        };
        for id in finished {
            let worker = match self.workers.lock().await.remove(&id) {
                Some(w) => w,
                None => continue,
            };
            self.status.workers.fetch_sub(1, Ordering::AcqRel);
            let job = &worker.claim.job;
            let done = match worker.handle.await {
                Ok(done) => done,
                Err(join) if join.is_panic() => {
                    // A panicking handler is a bug, and the effect it was
                    // mid-way through is unknown. Retry is the conservative
                    // answer (§8.2) and the budget ends it; the panic text is
                    // what an operator needs on the row.
                    let set = Settlement::retryable(
                        ENGINE_ACTOR,
                        self.backoff_at(now, job.attempt),
                        ErrorClass::Retryable,
                        format!("worker panicked: {}", clip(&join.to_string(), 512)),
                    );
                    report.settled += self.settle(job, set, report).await;
                    continue;
                }
                Err(_) => {
                    // Aborted by us — see `enforce_leases`. No answer, and
                    // no settle: the row is the sweeper's to answer.
                    debug!(job = %id, "orchestrator: worker aborted; leaving its row to the sweeper");
                    continue;
                }
            };
            let backoff = |attempt: i64| self.backoff_at(now, attempt);
            match settle_for(job, &done, &backoff) {
                Some(set) => report.settled += self.settle(job, set, report).await,
                None => {
                    report.refused += 1;
                    debug!(
                        job = %id,
                        abort = ?done.abort.as_ref().map(AbortReason::as_str),
                        "orchestrator: not settling — this worker no longer owns the row"
                    );
                }
            }
        }
    }

    /// Cancel, then abort, the workers whose lease or deadline lapsed.
    async fn enforce_leases(&self, now: Timestamp, report: &mut TickReport) {
        let lapsing: Vec<JobId> = {
            let workers = self.workers.lock().await;
            workers
                .iter()
                .filter(|(_, w)| !w.handle.is_finished() && now.as_secs() >= w.hard_deadline())
                .map(|(id, _)| *id)
                .collect()
        };
        if lapsing.is_empty() {
            return;
        }
        for id in &lapsing {
            let workers = self.workers.lock().await;
            if let Some(worker) = workers.get(id) {
                warn!(
                    job = %id,
                    kind = %worker.claim.job.kind,
                    lease_deadline = worker.hard_deadline(),
                    now = now.as_secs(),
                    "orchestrator: worker is past its lease; cancelling it"
                );
                worker.cancel.cancel();
            }
        }
        // The polite window, in real time: a handler that respects
        // `check_cancel` returns and settles itself with the fence it still
        // holds.
        sleep(LEASE_GRACE).await;
        let still_open: Vec<JobId> = {
            let workers = self.workers.lock().await;
            lapsing
                .iter()
                .filter(|id| {
                    workers
                        .get(id)
                        .map(|w| !w.handle.is_finished())
                        .unwrap_or(false)
                })
                .copied()
                .collect()
        };
        for id in still_open {
            let worker = self.workers.lock().await.remove(&id);
            let Some(worker) = worker else { continue };
            worker.handle.abort();
            self.status.workers.fetch_sub(1, Ordering::AcqRel);
            report.aborted += 1;
            warn!(
                job = %id,
                kind = %worker.claim.job.kind,
                scope = ?worker.claim.job.target_scope,
                "orchestrator: worker ignored its cancellation and was aborted; the sweeper \
                 will reclaim its lease, so this scope cannot be double-run here"
            );
        }
        // Whatever came back during the grace is settled in this same tick,
        // before the sweep looks at it.
        self.reap(now, report).await;
    }

    /// The three sweeps, in the order that makes one tick enough: a dead
    /// worker's job is requeued, past-deadline jobs are ended, and backed-off
    /// jobs are re-armed — all before the claim looks for work. That ordering
    /// is why a scope freed by a crash waits one tick rather than a lease
    /// TTL.
    async fn sweep(&self, now: Timestamp, report: &mut TickReport) {
        match self.jobs.reclaim_expired_leases(now).await {
            Ok(ids) => {
                report.reclaimed = ids.len();
                if !ids.is_empty() {
                    metrics::counter!("sovereign_lease_reclaims_total")
                        .increment(ids.len() as u64);
                    info!(count = ids.len(), "orchestrator: reclaimed expired leases");
                }
            }
            Err(e) => report.failures += self.note_error("reclaim_expired_leases", &e),
        }
        match self.jobs.expire_deadlines(now).await {
            Ok(ids) => report.expired = ids.len(),
            Err(e) => report.failures += self.note_error("expire_deadlines", &e),
        }
        match self.jobs.rearm_retryables(now).await {
            Ok(ids) => report.rearmed = ids.len(),
            Err(e) => report.failures += self.note_error("rearm_retryables", &e),
        }
    }

    /// Turn due slots into jobs.
    ///
    /// Submit *then* advance: a crash between the two re-materializes the
    /// same slot and the slot key makes that a no-op. The reverse order loses
    /// the run, which is the one thing a durable schedule must not do.
    async fn materialize(&self, now: Timestamp, report: &mut TickReport) {
        let due = match self.jobs.due_schedules(now, self.config.schedule_batch).await {
            Ok(due) => due,
            Err(e) => {
                report.failures += self.note_error("due_schedules", &e);
                return;
            }
        };
        for schedule in due {
            let Some(stored) = schedule.next_run_at else {
                continue;
            };
            let Some(fired) = schedule.fire(now) else {
                continue;
            };
            if let Some(slot) = fired.slot {
                let kind = schedule.kind.clone();
                let new = schedule.job_for_slot(slot);
                if let Err(e) = self.jobs.submit_job(new).await {
                    // Without the job we must not advance: the slot would be
                    // lost.
                    report.failures += self.note_error("materialize", &e);
                    continue;
                }
                report.materialized += 1;
                debug!(
                    schedule = %schedule.id,
                    kind = %kind,
                    slot = slot.as_secs(),
                    "orchestrator: materialized a schedule slot"
                );
            }
            match self
                .jobs
                .advance_schedule(schedule.id, stored, fired.next, now)
                .await
            {
                // Someone else (another tick, another daemon) moved the
                // clock: this slot is already accounted for.
                Ok(_) => {}
                Err(e) => report.failures += self.note_error("advance_schedule", &e),
            }
        }
    }

    /// Claim until the pool is full or the queue is empty.
    ///
    /// The capacity check *is* the semaphore: claims happen only here, on one
    /// task, and each successful claim registers its worker before the next
    /// iteration, so `max_concurrent` cannot be overshot.
    async fn fill_pool(&self, now: Timestamp, inspection: bool, report: &mut TickReport) {
        loop {
            if self.draining.load(Ordering::Acquire) {
                return;
            }
            if self.workers.lock().await.len() >= self.config.max_concurrent {
                return;
            }
            let claim = if inspection {
                self.jobs
                    .claim_inspection(&self.owner, self.config.lease_secs, now)
                    .await
            } else {
                self.jobs
                    .claim_job(&self.owner, self.config.lease_secs, now)
                    .await
            };
            let claim = match claim {
                Ok(Some(claim)) => claim,
                Ok(None) => return,
                Err(e) => {
                    let what = if inspection {
                        "claim_inspection"
                    } else {
                        "claim_job"
                    };
                    report.failures += self.note_error(what, &e);
                    return;
                }
            };
            report.claimed += 1;
            self.dispatch(claim, inspection, report).await;
        }
    }

    /// Hand a claim to a handler — or, if nothing can run this kind, record
    /// that at once rather than leaving the job to be re-claimed forever.
    async fn dispatch(&self, claim: Claim, inspection: bool, report: &mut TickReport) {
        let handler = self.registry.get(&claim.job.kind).cloned();
        let Some(handler) = handler else {
            let unregistered = format!(
                "no handler registered for kind {}; this daemon cannot run it",
                claim.job.kind
            );
            // An outcome we cannot observe must not be reissued by
            // guesswork, so the inspection path parks instead of failing.
            let set = if inspection {
                Settlement::needs_operator(ENGINE_ACTOR, unregistered)
            } else {
                Settlement::permanent(ENGINE_ACTOR, ErrorClass::Permanent, unregistered)
            };
            report.settled += self.settle(&claim.job, set, report).await;
            return;
        };

        let cancel = CancellationToken::new();
        let lease_deadline = Arc::new(AtomicI64::new(claim.lease_expires_at.as_secs()));
        let ctx = JobContext {
            job_id: claim.job.id,
            kind: claim.job.kind.clone(),
            scope: claim.job.target_scope.clone(),
            attempt: claim.job.attempt,
            max_attempts: claim.job.max_attempts,
            fencing_token: claim.fencing_token,
            lease_secs: self.config.lease_secs,
            params: claim.job.params(),
            progress: claim.job.progress(),
            jobs: Arc::clone(&self.jobs),
            cancel: cancel.clone(),
            draining: Arc::clone(&self.draining),
            lease_deadline: Arc::clone(&lease_deadline),
            fenced_out: AtomicBool::new(false),
            abort: StdMutex::new(None),
        };
        let job_id = claim.job.id;
        let worker = Worker {
            claim,
            cancel,
            lease_deadline,
            handle: tokio::spawn(run_handler(handler, ctx, inspection)),
        };
        debug!(
            job = %job_id,
            kind = %worker.claim.job.kind,
            attempt = worker.claim.job.attempt,
            fence = worker.claim.fencing_token,
            scope = ?worker.claim.job.target_scope,
            inspection,
            "orchestrator: claimed and spawned"
        );
        self.workers.lock().await.insert(job_id, worker);
        self.status.workers.fetch_add(1, Ordering::AcqRel);
    }

    /// Apply one settlement with the fence the claim minted. A `Stale` or
    /// `Absent` answer is not a failure — it is the system working: somebody
    /// else got there first, and their answer is the one on the row.
    async fn settle(&self, job: &Job, set: Settlement, report: &mut TickReport) -> usize {
        if set.to == JobState::FailedRetryable {
            if let Some(class) = set.error_class {
                metrics::counter!("sovereign_job_retries_total", "class" => class.as_str())
                    .increment(1);
            }
        }
        match self
            .jobs
            .settle_job(job.id, job.fencing_token, set.clone())
            .await
        {
            Ok(Fenced::Applied) => {
                if set.to.is_terminal() {
                    // A job row may carry an open-set kind that this daemon
                    // does not register. Never turn caller-controlled strings
                    // into Prometheus label values: known kinds have a bounded
                    // registry, and all unknown kinds collapse into one bucket.
                    let kind_label = bounded_job_kind_label(
                        &job.kind,
                        self.registry.contains_key(&job.kind),
                    );
                    metrics::counter!(
                        "sovereign_job_settled_total",
                        "kind" => kind_label.to_string(),
                        "state" => set.to.as_str()
                    )
                    .increment(1);
                }
                1
            },
            Ok(answer) => {
                report.refused += 1;
                debug!(
                    job = %job.id,
                    fence = job.fencing_token,
                    ?answer,
                    to = set.to.as_str(),
                    "orchestrator: settlement refused — the row is owned elsewhere"
                );
                0
            }
            Err(e) => {
                report.failures += self.note_error("settle_job", &e);
                0
            }
        }
    }

    /// `not_before` for a retryable failure: the pure exponential shape from
    /// the domain, plus the engine's jitter.
    fn backoff_at(&self, now: Timestamp, attempt: i64) -> Timestamp {
        let shape = backoff_secs(
            self.config.backoff_base_secs,
            self.config.backoff_max_secs,
            attempt,
        );
        let jitter = if self.config.jitter_max_secs > 0 {
            rand::thread_rng().gen_range(0..=self.config.jitter_max_secs)
        } else {
            0
        };
        now + Timestamp(shape + jitter)
    }

    /// Count a port failure, returning 1 so the caller can add it to the
    /// report. Only storage-shaped errors feed the stall streak: an
    /// `Upstream` failure from Docker is that job's problem, not a reason to
    /// stop the whole queue.
    fn note_error(&self, what: &str, e: &AppError) -> usize {
        if !is_storage_error(e) {
            warn!(error = %e, call = what, "orchestrator: call failed");
            return 1;
        }
        let streak = self.status.consecutive_errors.fetch_add(1, Ordering::AcqRel) + 1;
        self.status.storage_errors.fetch_add(1, Ordering::AcqRel);
        if streak >= self.config.stall_after && !self.status.is_stalled() {
            self.status.stalled.store(true, Ordering::Release);
            metrics::gauge!("sovereign_engine_stalled").set(1.0);
            warn!(
                streak,
                error = %e,
                call = what,
                "orchestrator: stalled — storage has failed {streak} times in a row, so new \
                 work is paused and readiness is false"
            );
        } else {
            warn!(error = %e, call = what, streak, "orchestrator: storage call failed");
        }
        1
    }

    /// Any storage success ends the streak. Split out from `note_error`
    /// because the tick counts failures per phase, not per call.
    fn note_ok(&self, report: &TickReport) {
        if report.failures > 0 {
            return;
        }
        if self.status.consecutive_errors.swap(0, Ordering::AcqRel) > 0 {
            if self.status.is_stalled() {
                info!("orchestrator: storage recovered; resuming work");
            }
            self.status.stalled.store(false, Ordering::Release);
        }
        metrics::gauge!("sovereign_engine_stalled").set(0.0);
    }

    fn finish(&self, now: Timestamp, report: &TickReport) {
        self.note_ok(report);
        self.status.ticks.fetch_add(1, Ordering::AcqRel);
        self.status
            .last_tick_at
            .store(now.as_secs(), Ordering::Release);
    }
}

/// The worker body: run, compensate if the failure says it can, report.
async fn run_handler(handler: Arc<dyn JobHandler>, ctx: JobContext, inspection: bool) -> WorkerDone {
    let started = std::time::Instant::now();
    let outcome = if inspection {
        handler.inspect(&ctx).await
    } else {
        handler.run(&ctx).await
    };
    // §8.2: `compensatable` means the failure is undoable *if the handler
    // says how*. A compensation that lands restores the world, so the effect
    // may be attempted again; no compensation — or a failed one — escalates.
    let outcome = match outcome {
        Err(failure) if failure.class == ErrorClass::Compensatable && !ctx.is_fenced_out() => {
            match handler.compensate(&ctx).await {
                Ok(_) => Err(failure),
                Err(after) => Err(JobFailure::needs_operator(format!(
                    "{}: the failure was compensatable but the compensation did not land ({})",
                    failure.error, after.error
                ))),
            }
        }
        other => other,
    };
    metrics::histogram!(
        "sovereign_job_runtime_seconds",
        "kind" => ctx.kind.clone(),
        "phase" => if inspection { "inspect" } else { "run" }
    )
    .record(started.elapsed().as_secs_f64());
    WorkerDone {
        result: outcome,
        abort: ctx.abort_reason(),
        fenced_out: ctx.is_fenced_out(),
    }
}

/// The taxonomy dispatch, as a pure function: given what a worker came back
/// with, what settlement (if any) does the engine write?
///
/// `None` means "this worker may not answer": it was fenced out, or its
/// lease lapsed. A different owner — or the sweeper — holds the row's truth,
/// and writing anyway is the exact bug fencing exists to prevent. So the
/// rule that matters most here is testable as data, without a database.
/// `backoff` is injected rather than computed here because the engine's
/// retry instant carries jitter, and jitter inside a dispatch table makes
/// the table untestable. The engine passes its own; the tests pass a
/// deterministic one.
fn settle_for(
    job: &Job,
    done: &WorkerDone,
    backoff: &dyn Fn(i64) -> Timestamp,
) -> Option<Settlement> {
    if done.fenced_out || done.abort == Some(AbortReason::FenceLost) {
        return None;
    }
    // A worker's actor is the engine, never the human who submitted: the
    // submission audit row already names them.
    let actor = ENGINE_ACTOR;
    match (&done.result, done.abort.as_ref()) {
        // Completion outranks any signal that arrived while it was running:
        // the handler finished, so the effect exists. Reporting `cancelled`
        // for work that landed would lose real state to a bookkeeping signal.
        (Ok(result), _) => Some(Settlement::succeeded(actor, result.clone())),
        // The human stopped it at a boundary, so no external effect is in
        // flight — which is the only reason `cancelled` is an honest answer
        // here (see §9.2).
        (Err(_), Some(AbortReason::Operator)) => Some(Settlement::cancelled(actor)),
        // Interrupted mid-attempt with an outcome we cannot see: only an
        // observation may credit this (§9.3's shutdown row).
        (Err(failure), Some(AbortReason::Shutdown)) => Some(Settlement::ambiguous(
            actor,
            format!(
                "{} — the attempt ended when the daemon stopped",
                failure.error
            ),
        )),
        // We could not read our own row. The work is fine; the *evidence* is
        // missing, so come back after a normal backoff.
        (Err(_), Some(AbortReason::Storage(e))) => Some(Settlement::retryable(
            actor,
            backoff(job.attempt),
            ErrorClass::Retryable,
            e.clone(),
        )),
        (Err(failure), None) => Some(match failure.class {
            ErrorClass::Permanent => {
                Settlement::permanent(actor, ErrorClass::Permanent, failure.error.clone())
            }
            ErrorClass::NeedsOperator => Settlement::needs_operator(actor, failure.error.clone()),
            ErrorClass::Ambiguous => Settlement::ambiguous(actor, failure.error.clone()),
            // Includes `Compensatable` whose compensation landed: the world
            // is as it was, so the effect may be tried again.
            ErrorClass::Retryable | ErrorClass::Compensatable => Settlement::retryable(
                actor,
                backoff(job.attempt),
                failure.class,
                failure.error.clone(),
            ),
        }),
        // Unreachable: the guard at the top returns for this reason. Spelled
        // out rather than folded into a wildcard so a future `AbortReason`
        // variant has to be decided here instead of being absorbed silently.
        (Err(_), Some(AbortReason::FenceLost)) => None,
    }
}

impl EngineConfig {
    /// `not_before` for a retryable failure at `attempt`, without jitter.
    /// Exposed for the tests that assert the backoff *shape*.
    pub fn backoff_at(&self, now: Timestamp, attempt: i64) -> Timestamp {
        now + Timestamp(backoff_secs(
            self.backoff_base_secs,
            self.backoff_max_secs,
            attempt,
        ))
    }
}

/// A failure that should pause the queue. `Audit` counts because the audit
/// table is in the same database: if it cannot be written, no job can be
/// honestly recorded either.
fn is_storage_error(e: &AppError) -> bool {
    matches!(e, AppError::Storage(_) | AppError::Audit(_))
}

fn clip(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max {
        return trimmed.to_string();
    }
    let mut end = max;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(state: JobState, attempt: i64) -> Job {
        Job {
            id: JobId::generate(),
            kind: crate::domain::job_kind::DEPLOY.to_string(),
            target_scope: Some("app:abc".into()),
            target_server: None,
            idempotency_key: None,
            state,
            attempt,
            max_attempts: 3,
            not_before: None,
            deadline: None,
            lease_owner: Some("engine:test".into()),
            lease_expires_at: Some(Timestamp(1_000_060)),
            fencing_token: attempt,
            cancel_requested: false,
            checkpoint_json: None,
            result_json: None,
            error_class: None,
            error: None,
            audit_correlation_id: None,
            created_by: "cli".into(),
            created_at: Timestamp(1_000_000),
            updated_at: Timestamp(1_000_000),
        }
    }

    fn done(result: HandlerResult, abort: Option<AbortReason>) -> WorkerDone {
        WorkerDone {
            result,
            abort,
            fenced_out: false,
        }
    }

    /// The fixture instant. Every lease, backoff and deadline in these tests
    /// is relative to it, which is the same rule `tick(now)` runs under.
    const NOW: Timestamp = Timestamp(1_000_000);

    #[test]
    fn unregistered_job_kinds_share_one_metrics_label() {
        assert_eq!(bounded_job_kind_label("deploy", true), "deploy");
        assert_eq!(bounded_job_kind_label("attacker-generated-kind-a", false), "unregistered");
        assert_eq!(bounded_job_kind_label("attacker-generated-kind-b", false), "unregistered");
    }

    /// The dispatch table with a deterministic backoff: attempt `n` lands
    /// 100*(n+1) seconds out, so a test can read which attempt's slot a
    /// settlement carries instead of fighting the engine's jitter.
    fn decide(job: &Job, done: WorkerDone) -> Option<Settlement> {
        settle_for(job, &done, &|attempt| NOW + Timestamp(100 * (attempt + 1)))
    }

    #[test]
    fn each_failure_class_lands_on_its_own_state() {
        let job = job(JobState::Running, 1);
        let expected = [
            (ErrorClass::Retryable, JobState::FailedRetryable),
            (ErrorClass::Compensatable, JobState::FailedRetryable),
            (ErrorClass::Permanent, JobState::FailedPermanent),
            (ErrorClass::Ambiguous, JobState::Ambiguous),
            (ErrorClass::NeedsOperator, JobState::NeedsOperator),
        ];
        for (class, to) in expected {
            let set = decide(&job, done(Err(JobFailure::new(class, "boom")), None))
                .unwrap_or_else(|| panic!("{class:?} produced no settlement at all"));
            assert_eq!(set.to, to, "{class:?} must route to {to:?}");
            assert_eq!(
                set.error.as_deref(),
                Some("boom"),
                "{class:?} must carry the handler's own text"
            );
            assert_eq!(set.actor, ENGINE_ACTOR, "a worker writes as the engine");
        }
    }

    #[test]
    fn a_retryable_settlement_always_carries_a_backoff_instant() {
        // The port enforces this: `FailedRetryable` with a NULL `not_before`
        // is claimable on the same tick, which is how a hot loop is born.
        let cfg = EngineConfig::default();
        for attempt in 0..4 {
            let job = job(JobState::Running, attempt);
            let set = decide(&job, done(Err(JobFailure::retryable("flaky")), None))
                .expect("a retryable failure settles");
            assert_eq!(set.not_before, Some(NOW + Timestamp(100 * (attempt + 1))));
            assert_eq!(set.error_class, Some(ErrorClass::Retryable));
            let pure = cfg.backoff_at(NOW, attempt);
            assert!(pure > NOW, "attempt {attempt} must not be claimable again now");
            assert_eq!(
                (pure - NOW).as_secs(),
                backoff_secs(cfg.backoff_base_secs, cfg.backoff_max_secs, attempt),
                "the engine's slot is the domain's shape, jitter or not"
            );
        }
    }

    #[test]
    fn a_fenced_out_worker_writes_nothing() {
        let job = job(JobState::Running, 2);
        let success = done(Ok(Some(serde_json::json!({"deployed": true}))), None);
        assert!(decide(&job, success.clone()).is_some(), "a normal success settles");
        assert!(
            decide(&job, WorkerDone { fenced_out: true, ..success.clone() }).is_none(),
            "a success that is no longer ours still may not be written"
        );

        let lost = done(Err(JobFailure::retryable("boom")), Some(AbortReason::FenceLost));
        assert!(decide(&job, lost.clone()).is_none(), "the reason alone silences it");
        assert!(
            decide(
                &job,
                WorkerDone {
                    // A handler that kept going after a `Stale` checkpoint
                    // write and came back with a failure: it noticed nothing,
                    // the flag is the only thing that stops the write.
                    fenced_out: true,
                    abort: None,
                    ..lost
                },
            )
            .is_none(),
            "and the flag alone does too"
        );
    }

    #[test]
    fn success_outranks_a_signal_that_arrived_while_it_ran() {
        let job = job(JobState::Running, 1);
        for abort in [AbortReason::Operator, AbortReason::Shutdown] {
            let set = decide(
                &job,
                done(Ok(Some(serde_json::json!(7))), Some(abort.clone())),
            )
            .expect("a finished handler always settles");
            assert_eq!(
                set.to,
                JobState::Succeeded,
                "{abort:?} must not erase work that landed"
            );
            assert_eq!(set.result, Some(serde_json::json!(7)));
            assert_eq!(set.error, None);
        }
    }

    #[test]
    fn an_operator_cancel_at_a_boundary_is_cancelled_not_failed() {
        let job = job(JobState::Running, 1);
        let set = decide(
            &job,
            done(
                Err(JobFailure::permanent("stopped by the engine")),
                Some(AbortReason::Operator),
            ),
        )
        .expect("a boundary cancel settles");
        assert_eq!(set.to, JobState::Cancelled);
        assert_eq!(set.error_class, None, "a cancel is not a failure class");
        assert_eq!(set.error, None, "and it leaves no error text behind");
    }

    #[test]
    fn shutdown_routes_to_the_inspect_path() {
        let job = job(JobState::Running, 1);
        let set = decide(
            &job,
            done(
                Err(JobFailure::retryable("docker call in flight")),
                Some(AbortReason::Shutdown),
            ),
        )
        .expect("an interrupted attempt settles");
        assert_eq!(
            set.to,
            JobState::Ambiguous,
            "the effect may have landed; only an observation may credit it"
        );
        assert_eq!(set.error_class, Some(ErrorClass::Ambiguous));
        assert_eq!(set.not_before, None, "an ambiguous row is inspected, not requeued");
        let text = set.error.expect("shutdown keeps the handler's cause");
        assert!(text.contains("docker call in flight"), "{text}");
        assert!(text.contains("daemon stopped"), "{text}");
    }

    #[test]
    fn an_unreadable_cancel_flag_retries_instead_of_failing() {
        let job = job(JobState::Running, 3);
        let set = decide(
            &job,
            done(
                Err(JobFailure::retryable("halfway through")),
                Some(AbortReason::Storage("io: no space left on device".into())),
            ),
        )
        .expect("a missing read settles as a retry");
        assert_eq!(set.to, JobState::FailedRetryable);
        assert_eq!(set.not_before, Some(NOW + Timestamp(400)));
        assert_eq!(
            set.error.as_deref(),
            Some("io: no space left on device"),
            "the storage cause is what an operator needs, not the handler's mid-work status"
        );
    }

    #[test]
    fn unclassified_errors_default_conservatively() {
        for e in [
            AppError::validation("bad params"),
            AppError::not_found("app"),
            AppError::Unauthenticated("missing token".into()),
            AppError::Unauthorized("no permission".into()),
            AppError::InvalidTransition("job", "running".into(), "queued".into()),
            AppError::DeploymentInProgress("api".into()),
        ] {
            let failure = JobFailure::from(e);
            assert_eq!(
                failure.class,
                ErrorClass::Permanent,
                "a caller bug will fail identically forever: {:?}",
                failure.error
            );
        }
        for e in [
            AppError::upstream("docker refused"),
            AppError::Storage("io: busy".into()),
            AppError::Audit("append-only".into()),
            AppError::Conflict("app", 3),
            AppError::internal("unreachable"),
        ] {
            let text = e.to_string();
            assert_eq!(
                JobFailure::from(e).class,
                ErrorClass::Retryable,
                "a transient-shaped error must be tried again: {text}"
            );
        }
    }

    #[test]
    fn only_storage_errors_count_toward_a_stall() {
        assert!(is_storage_error(&AppError::Storage("disk full".into())));
        assert!(
            is_storage_error(&AppError::Audit("append-only".into())),
            "the audit table is the same database: if it cannot be written, no verdict can be recorded"
        );
        assert!(!is_storage_error(&AppError::upstream("docker refused")));
        assert!(
            !is_storage_error(&AppError::validation("bad")),
            "one bad job may not stop the queue"
        );
        assert!(!is_storage_error(&AppError::not_found("job")));
    }

    #[test]
    fn backoff_grows_and_clamps() {
        let cfg = EngineConfig::default();
        let slots: Vec<i64> = (0..9)
            .map(|attempt| (cfg.backoff_at(NOW, attempt) - NOW).as_secs())
            .collect();
        assert_eq!(
            slots,
            vec![5, 10, 20, 40, 80, 160, 300, 300, 300],
            "5s base, doubling, clamped at the 300s ceiling"
        );
        assert_eq!(
            cfg.backoff_at(NOW, 62),
            cfg.backoff_at(NOW, 9_000),
            "a huge attempt count must not overflow the shift"
        );
    }

    #[test]
    fn defaults_match_the_plan() {
        let cfg = EngineConfig::default();
        assert_eq!(cfg.max_concurrent, 4, "the bounded pool defaults to four");
        assert_eq!(cfg.lease_secs, 60);
        assert_eq!(cfg.tick, Duration::from_secs(5));
        assert_eq!(cfg.stall_after, 5, "a bounded streak, not one bad tick");
        assert_eq!(cfg.schedule_batch, 32);
        assert_eq!(ENGINE_ACTOR, "system:orchestrator");
        assert_eq!(
            default_owner().split_once(':').expect("owner is engine:pid").0,
            "engine"
        );
    }

    #[test]
    fn readiness_is_false_until_the_first_tick() {
        let status = EngineStatus::default();
        assert!(
            !status.is_ready(NOW, Duration::from_secs(30)),
            "a loop that has not ticked is not doing its job"
        );
        assert_eq!(status.last_tick_at(), None);
        assert_eq!(status.workers(), 0);
        assert!(!status.is_stalled());
        assert_eq!(status.ticks(), 0);
    }

    #[tokio::test]
    async fn hard_deadline_is_the_sooneer_of_lease_and_job_deadline() {
        fn worker(deadline: Option<Timestamp>) -> Worker {
            let mut job = job(JobState::Running, 1);
            job.deadline = deadline;
            let claim = Claim {
                fencing_token: 1,
                lease_expires_at: NOW + Timestamp(60),
                job,
            };
            Worker {
                lease_deadline: Arc::new(AtomicI64::new(claim.lease_expires_at.as_secs())),
                cancel: CancellationToken::new(),
                handle: tokio::spawn(async { WorkerDone {
                    result: Ok(None),
                    abort: None,
                    fenced_out: false,
                } }),
                claim,
            }
        }
        assert_eq!(worker(None).hard_deadline(), (NOW + Timestamp(60)).as_secs());
        assert_eq!(
            worker(Some(NOW + Timestamp(20))).hard_deadline(),
            (NOW + Timestamp(20)).as_secs(),
            "a job about to expire must not be kept alive by its lease"
        );
        assert_eq!(
            worker(Some(NOW + Timestamp(900))).hard_deadline(),
            (NOW + Timestamp(60)).as_secs(),
            "a long deadline does not extend the lease"
        );
        // A renewal moves the watchdog in the tick's own time base, which is
        // why `JobContext` carries no clock of its own.
        let renewed = worker(None);
        renewed.lease_deadline.fetch_add(30, Ordering::AcqRel);
        assert_eq!(renewed.hard_deadline(), (NOW + Timestamp(90)).as_secs());
    }

    #[test]
    fn clip_keeps_utf8_intact() {
        assert_eq!(clip("  docker refused  ", 40), "docker refused");
        assert_eq!(clip("short", 40), "short");
        assert_eq!(clip("", 10), "");
        assert_eq!(clip("héllo", 2), "h", "a multi-byte lead must not be cut mid-character");
        assert_eq!(clip("日本語です", 4), "日");
        assert_eq!(clip("日本語です", 9).len(), 9, "an exact fit is not clipped");
    }
}

