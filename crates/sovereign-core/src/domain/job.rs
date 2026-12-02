// `Job` — the durable unit of at-least-once execution.
//
// Every async, restart-surviving piece of work (a deploy, a certificate
// issuance, a periodic sweep) is a row here *before* the caller is
// answered. The row is the intent; the engine that runs it is
// disposable. Per `docs/plans/sovereign-production-master-plan.md` §8:
//
//   * **at-least-once + idempotent effects + checkpointed progress** —
//     never an "exactly once" claim about an external call;
//   * **fencing** — every lease acquire bumps `fencing_token`, and every
//     progress write is a CAS on it, so an evicted worker's writes fail
//     closed instead of clobbering the new owner's;
//   * **per-`target_scope` serialization** — two jobs that touch the same
//     resource (`app:<id>`) never run at the same time;
//   * **`state` is execution state only** — it is *not* the domain status
//     (`Deployment.status`) and not the desired state
//     (`proxy_route_state.generation`). A failed `deploy` job with the app
//     still serving the old version is a legitimate, expected outcome.

use super::id::{JobId, ScheduleId, ServerId};
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

/// Where a job is in its execution lifecycle.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum JobState {
    /// Durable, waiting to be claimed.
    Queued,
    /// Lease held by a worker.
    Running,
    /// Waiting for a human (RBAC-gated) approve before it may run.
    AwaitingApproval,
    /// The outcome of an external call is unknown; it must be observed,
    /// never blindly reissued.
    Ambiguous,
    /// Actively reconciling an `Ambiguous` job against the real world.
    Inspecting,
    /// Backoff elapsed-eligible: waits for `not_before`, then `Queued`.
    FailedRetryable,
    /// Will not be retried. The caller was notified.
    FailedPermanent,
    /// Parked for a human: bad credentials, unresolvable conflict.
    NeedsOperator,
    /// Deadline passed. The effect may or may not have happened, so this
    /// is an inspection entry point, not a failure.
    TimedOut,
    /// Verified done.
    Succeeded,
    /// Someone cancelled it. No further attempts.
    Cancelled,
    /// An operator closed a parked job without running it.
    Closed,
}

/// Every state, in lifecycle order. The exhaustive transition snapshot in
/// `sovereign-core/tests/fsm_transitions.rs` indexes into this array —
/// inserting a state in the middle deliberately breaks that snapshot.
pub const JOB_STATES: &[JobState] = &[
    JobState::Queued,           // 0
    JobState::Running,          // 1
    JobState::AwaitingApproval, // 2
    JobState::Ambiguous,        // 3
    JobState::Inspecting,       // 4
    JobState::FailedRetryable,  // 5
    JobState::FailedPermanent,  // 6
    JobState::NeedsOperator,    // 7
    JobState::TimedOut,         // 8
    JobState::Succeeded,        // 9
    JobState::Cancelled,        // 10
    JobState::Closed,           // 11
];

impl JobState {
    pub fn can_transition_to(self, other: Self) -> bool {
        use JobState::*;
        matches!(
            (self, other),
            // The claim edge, and a cancel that lands before a worker ever
            // picks the job up.
            (Queued, Running)
                | (Queued, Cancelled)
                // Approval is the only way out of the approval gate.
                | (AwaitingApproval, Queued)
                | (AwaitingApproval, Cancelled)
                // A worker reports one of these five when its step returns.
                | (Running, Succeeded)
                | (Running, FailedRetryable)
                | (Running, FailedPermanent)
                | (Running, Ambiguous)
                | (Running, NeedsOperator)
                // Cancel is observed at a step boundary: no external effect
                // is in flight, so `Cancelled` is honest. (With an effect in
                // flight the handler returns `Ambiguous` instead.)
                | (Running, Cancelled)
                // The sweeper closes past-deadline jobs; it does not assume
                // the effect did not happen.
                | (Running, TimedOut)
                // Backoff elapsed: eligible to be claimed again.
                | (FailedRetryable, Queued)
                | (FailedRetryable, Cancelled)
                // "May this run again?" can also be answered *no* because
                // the attempt budget ran out. That verdict is made by the
                // sweeper, not by the worker, so a handler cannot grant
                // itself more attempts by declaring its own failure retryable.
                | (FailedRetryable, FailedPermanent)
                // A started job whose deadline passed has an unknown effect,
                // whatever state it was sitting in.
                | (FailedRetryable, TimedOut)
                // A requeued job nobody got to before its deadline: an
                // earlier attempt may still have landed something, so it
                // takes the inspect path rather than the trash.
                | (Queued, TimedOut)
                // An operator parked a job and nobody acted before the
                // deadline: same unknown-effect reasoning as above.
                | (NeedsOperator, TimedOut)
                // An unknown outcome is only ever resolved by observation.
                | (Ambiguous, Inspecting)
                | (Inspecting, Succeeded)
                | (Inspecting, FailedRetryable)
                | (Inspecting, NeedsOperator)
                // A timed-out job is inspected before anything else.
                | (TimedOut, Inspecting)
                // Operator resume requeues; operator close ends it.
                | (NeedsOperator, Queued)
                | (NeedsOperator, Closed)
        )
    }

    /// States from which nothing further will ever happen.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::FailedPermanent | Self::Cancelled | Self::Closed
        )
    }

    /// States in which a worker is expected to be making progress (and so
    /// holds a lease that must not be allowed to go stale silently).
    pub fn holds_lease(self) -> bool {
        matches!(self, Self::Running | Self::Inspecting)
    }

    /// `as_str` mirrors `Display` for the DTO layer.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Ambiguous => "ambiguous",
            Self::Inspecting => "inspecting",
            Self::FailedRetryable => "failed_retryable",
            Self::FailedPermanent => "failed_permanent",
            Self::NeedsOperator => "needs_operator",
            Self::TimedOut => "timed_out",
            Self::Succeeded => "succeeded",
            Self::Cancelled => "cancelled",
            Self::Closed => "closed",
        }
    }

    /// Inverse of [`JobState::as_str`]. Unknown strings are an error, not a
    /// silent default: a corrupt `state` column must stop the engine rather
    /// than make it think it is looking at a `queued` job.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "awaiting_approval" => Self::AwaitingApproval,
            "ambiguous" => Self::Ambiguous,
            "inspecting" => Self::Inspecting,
            "failed_retryable" => Self::FailedRetryable,
            "failed_permanent" => Self::FailedPermanent,
            "needs_operator" => Self::NeedsOperator,
            "timed_out" => Self::TimedOut,
            "succeeded" => Self::Succeeded,
            "cancelled" => Self::Cancelled,
            "closed" => Self::Closed,
            _ => return None,
        })
    }
}

impl std::fmt::Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a step failed. The engine routes each class down a different
/// recovery path (§8.2); a handler that cannot tell the difference returns
/// `Retryable` — the conservative default, since a spurious requeue is
/// cheaper than a lost effect.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum ErrorClass {
    /// Transient: storage busy, network blip, container still starting.
    Retryable,
    /// Will fail the same way forever: bad config, unknown app, authz.
    Permanent,
    /// The call may have succeeded and we cannot tell. Inspect.
    Ambiguous,
    /// Failed, but the declared compensation is safe to run.
    Compensatable,
    /// Needs a human: revoked credentials, an unresolvable conflict.
    NeedsOperator,
}

impl ErrorClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Permanent => "permanent",
            Self::Ambiguous => "ambiguous",
            Self::Compensatable => "compensatable",
            Self::NeedsOperator => "needs_operator",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "retryable" => Self::Retryable,
            "permanent" => Self::Permanent,
            "ambiguous" => Self::Ambiguous,
            "compensatable" => Self::Compensatable,
            "needs_operator" => Self::NeedsOperator,
            _ => return None,
        })
    }

    /// The state the engine moves the job to for this class, assuming the
    /// attempt budget is not exhausted. Exhaustion is deliberately not
    /// encoded here — the engine owns `max_attempts`, this owns the shape.
    pub fn failure_state(self) -> JobState {
        match self {
            Self::Retryable | Self::Compensatable => JobState::FailedRetryable,
            Self::Permanent => JobState::FailedPermanent,
            Self::Ambiguous => JobState::Ambiguous,
            Self::NeedsOperator => JobState::NeedsOperator,
        }
    }
}

impl std::fmt::Display for ErrorClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Well-known job kinds. A kind is a *string* — the handler registry is
/// open, so an adapter crate can add one without touching this list. These
/// constants are the ones the engine ships with.
pub mod kind {
    /// Wrap a deploy (slice 1-B enqueues these).
    pub const DEPLOY: &str = "deploy";
    /// One routing-table convergence tick.
    pub const ROUTES_RECONCILE: &str = "routes.reconcile";
    /// One certificate-renewal sweep.
    pub const CERTS_RENEW: &str = "certs.renew";
    /// One prober-supervisor reconcile tick.
    pub const HEALTH_PROBE: &str = "health.probe";
    /// One bounded retention prune.
    pub const RETENTION_PRUNE: &str = "retention.prune";
    /// Poll a git source remote for changes.
    pub const GIT_POLL: &str = "git.poll";
    /// Execute on-host sandboxed OCI build.
    pub const BUILD: &str = "build";
    /// Drain queued platform events from the outbox to configured channels.
    pub const DELIVERY: &str = "delivery";
    /// Swap the running binary for a newly fetched release (06.3).
    pub const SELF_UPDATE: &str = "self_update";
    /// Scheduled check for available updates, report-only (06.4).
    pub const UPDATE_CHECK: &str = "update.check";
    /// Replace an app's running version with an older one (07.2).
    pub const ROLLBACK: &str = "rollback";
    /// Restore a backup set with epoch guard (10.2).
    pub const BACKUP_RESTORE: &str = "backup.restore";
    /// Periodic sweep marking unresponsive agents Unreachable (11.3).
    pub const FLEET_SWEEP: &str = "fleet.sweep";
    /// Dispatch deploy execution step to remote agent worker (11.4).
    pub const DEPLOY_REMOTE: &str = "deploy.remote";
    /// Dispatch rollback execution step to remote agent worker (11.4).
    pub const ROLLBACK_REMOTE: &str = "rollback.remote";
    /// Park stale/ambiguous remote deployment sagas instead of replaying effects (11.19).
    pub const REMOTE_DEPLOY_RECOVER: &str = "remote_deploy.recover";
    /// Stop application running on remote agent worker (11.4).
    pub const APP_STOP: &str = "app.stop";
    /// Query application status on remote agent worker (11.4).
    pub const APP_DESCRIBE: &str = "app.describe";
    /// Fetch container or service logs from remote agent worker (11.4).
    pub const LOG_FETCH: &str = "log.fetch";
    /// Provision a real cloud server and enroll credentials (12.3).
    pub const SERVER_PROVISION: &str = "server.provision";
    /// Create or converge a preview environment for a PR or branch (Phase 15.2).
    pub const PREVIEW_UP: &str = "preview.up";
    /// Teardown and destroy an ephemeral preview environment (Phase 15.2).
    pub const PREVIEW_DOWN: &str = "preview.down";
    /// Scheduled sweep of expired and over-cap preview environments (Phase 15.4).
    pub const PREVIEW_REAP: &str = "preview.reap";
}

/// Typed parameter payload for a [`kind::PREVIEW_UP`] or [`kind::PREVIEW_DOWN`] job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewJobParams {
    pub preview_id: super::id::PreviewId,
    pub base_app_id: super::AppId,
    pub branch: String,
    pub commit_sha: Option<String>,
}

/// Typed parameter payload for a [`kind::BACKUP_RESTORE`] job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupRestoreJobParams {
    pub set_id: super::id::BackupId,
    pub to: Option<String>,
    pub force: bool,
    pub reason: Option<String>,
    pub actor: String,
}

/// Typed parameter payload for a [`kind::BUILD`] job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildJobParams {
    pub app_id: super::AppId,
    pub commit_sha: String,
    pub repo_url: String,
    pub subpath: Option<String>,
    pub dockerfile: String,
    pub network: Option<String>,
}

/// Typed parameter payload for a [kind::DEPLOY] job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeployJobParams {
    pub app_id: super::AppId,
    pub image_ref: Option<String>,
    pub strategy: Option<String>,
    pub commit: Option<String>,
    pub repo: Option<String>,
    pub source: String,
    /// Whether an operator explicitly accepted policy WARN results.
    /// Missing in previously persisted job payloads means false.
    #[serde(default)]
    pub policy_warn_allow: bool,
}

impl DeployJobParams {
    pub fn new(app_id: super::AppId, source: impl Into<String>) -> Self {
        Self {
            app_id,
            image_ref: None,
            strategy: None,
            commit: None,
            repo: None,
            source: source.into(),
            policy_warn_allow: false,
        }
    }
}

/// Typed parameter payload for a [kind::SELF_UPDATE] job (06.3).
///
/// The durable intent of a self-update: which release this host should
/// be running, on which channel, for which target, and whether the
/// operator asked for staging only (`--no-swap`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SelfUpdateJobParams {
    /// The release this host is supposed to be running.
    pub target_version: String,
    /// The channel the release was resolved on.
    pub channel: String,
    /// The Rust target triple the release artifact was fetched for.
    pub target_triple: String,
    /// Staging only: fetch + verify, never swap.
    pub no_swap: bool,
}

impl SelfUpdateJobParams {
    pub fn new(
        target_version: impl Into<String>,
        channel: impl Into<String>,
        target_triple: impl Into<String>,
        no_swap: bool,
    ) -> Self {
        Self {
            target_version: target_version.into(),
            channel: channel.into(),
            target_triple: target_triple.into(),
            no_swap,
        }
    }
}

/// Typed parameter payload for a [kind::ROLLBACK] job (07.2).
///
/// The durable intent of a rollback: which app, back to which
/// deployment, why, and who asked. The job row is the evidence, so the
/// actor and the reason belong to the *intent* rather than being
/// invented by whichever process eventually runs it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RollbackJobParams {
    pub app_id: super::AppId,
    /// The deployment to put back. `None` means "the previous healthy
    /// one", and is deliberately resolved at run time rather than frozen
    /// here: a job queued against a target that gets superseded before it
    /// runs must not roll the app back to a version nobody chose.
    pub target_deployment_id: Option<super::DeploymentId>,
    /// Why this rollback is happening. Recorded on the job and copied
    /// into the marker row's audit payload.
    pub reason: String,
    /// `cli`, `system:auto-rollback` — the actor in the
    /// `deployment.triggered_by` vocabulary.
    pub triggered_by: String,
}

impl RollbackJobParams {
    pub fn new(
        app_id: super::AppId,
        target_deployment_id: Option<super::DeploymentId>,
        reason: impl Into<String>,
        triggered_by: impl Into<String>,
    ) -> Self {
        Self {
            app_id,
            target_deployment_id,
            reason: reason.into(),
            triggered_by: triggered_by.into(),
        }
    }
}

/// The durable intent plus everything a recovery path needs to reason
/// about it without consulting any other system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub kind: String,
    /// Resource key for serialization (`app:<uuid>`, `server:<uuid>`).
    /// `None` means the job serializes with nothing — safe only for jobs
    /// whose effects are idempotent *globally* (a route converge, a
    /// retention prune).
    pub target_scope: Option<String>,
    /// Optional worker server affinity (11.4). None executes locally on control plane.
    pub target_server: Option<ServerId>,
    /// Duplicate-submission guard. `INSERT` conflicts on it and the
    /// existing row is returned instead of a second job.
    pub idempotency_key: Option<String>,
    pub state: JobState,
    /// Attempts *started*, so `attempt` is the count of lease acquisitions.
    pub attempt: i64,
    pub max_attempts: i64,
    /// Not claimable until this instant. Backoff and schedule slots both
    /// live here — one column, so "when may this run" has one answer.
    pub not_before: Option<Timestamp>,
    /// Past this instant the sweeper moves the job to `timed_out`. `None`
    /// means no deadline.
    pub deadline: Option<Timestamp>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<Timestamp>,
    /// Bumped on every acquire. Progress writes CAS on it.
    pub fencing_token: i64,
    /// Set by `job cancel`, honored by the worker at the next step
    /// boundary — a cancel cannot reach into an in-flight external call.
    pub cancel_requested: bool,
    /// Durable progress per step, so a requeue resumes rather than restarts.
    pub checkpoint_json: Option<serde_json::Value>,
    /// Handler's success payload (redacted).
    pub result_json: Option<serde_json::Value>,
    pub error_class: Option<ErrorClass>,
    /// Last failure, operator-facing (redacted).
    pub error: Option<String>,
    /// Ties every transition of this job to one audit chain.
    pub audit_correlation_id: Option<String>,
    pub created_by: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Job {
    /// The row a submission becomes. The storage adapter calls this so the
    /// "what does a fresh job look like" rule lives in exactly one place:
    /// `attempt` starts at 0, the fence at 0 (the first claim makes it 1),
    /// and the approval gate decides the initial state.
    pub fn new(id: JobId, spec: NewJob, now: Timestamp) -> Self {
        let state = spec.initial_state();
        let checkpoint = NewJob::checkpoint_for(spec.params.as_ref());
        Self {
            id,
            kind: spec.kind,
            target_scope: spec.target_scope,
            target_server: spec.target_server,
            idempotency_key: spec.idempotency_key,
            state,
            attempt: 0,
            max_attempts: spec.max_attempts,
            not_before: spec.not_before,
            deadline: spec.deadline,
            lease_owner: None,
            lease_expires_at: None,
            fencing_token: 0,
            cancel_requested: false,
            checkpoint_json: checkpoint,
            result_json: None,
            error_class: None,
            error: None,
            audit_correlation_id: spec.audit_correlation_id,
            created_by: spec.created_by,
            created_at: now,
            updated_at: now,
        }
    }

    /// The `target_scope` convention for an app's work: everything that can
    /// mutate one app's runtime shares this key.
    pub fn app_scope(app_id: super::AppId) -> String {
        format!("app:{app_id}")
    }

    /// Whether a worker's lease still vouches for it at `now`.
    pub fn lease_is_live(&self, now: Timestamp) -> bool {
        self.state.holds_lease()
            && matches!(self.lease_expires_at, Some(exp) if exp > now)
    }

    /// Whether the engine may claim this job right now.
    pub fn is_claimable(&self, now: Timestamp) -> bool {
        self.state == JobState::Queued
            && self.not_before.map(|n| n <= now).unwrap_or(true)
            && !self.lease_is_live(now)
    }

    /// Whether `deadline` has passed.
    pub fn is_past_deadline(&self, now: Timestamp) -> bool {
        self.deadline.map(|d| d <= now).unwrap_or(false)
    }

    /// The submission parameters, read back out of the checkpoint
    /// document. Immutable for the life of the job.
    pub fn params(&self) -> Option<serde_json::Value> {
        Self::checkpoint_field(self.checkpoint_json.as_ref(), NewJob::PARAMS_KEY)
    }

    /// Read typed parameters from the job's checkpoint if present and valid.
    pub fn typed_params<T: serde::de::DeserializeOwned>(&self) -> Option<Result<T, serde_json::Error>> {
        self.params().map(|val| serde_json::from_value(val))
    }

    /// The durable progress written by a handler, if it wrote any.
    pub fn progress(&self) -> Option<serde_json::Value> {
        Self::checkpoint_field(self.checkpoint_json.as_ref(), NewJob::PROGRESS_KEY)
    }

    /// One field of the checkpoint document. A JSON `null` counts as
    /// absent: the writer keeps the key's slot filled to preserve the
    /// document shape, and the reader must not mistake that for data.
    fn checkpoint_field(
        doc: Option<&serde_json::Value>,
        key: &str,
    ) -> Option<serde_json::Value> {
        doc.and_then(|d| d.get(key))
            .filter(|v| !v.is_null())
            .cloned()
    }

    /// Whether another attempt would exceed the budget. A job whose
    /// `attempt` is already at `max_attempts` is not retried — it fails
    /// permanently rather than reappearing in the queue forever.
    pub fn attempts_exhausted(&self) -> bool {
        self.attempt >= self.max_attempts
    }
}

/// Submitting a job. Everything optional stays optional so the engine's
/// defaults are the only policy.
#[derive(Debug, Clone)]
pub struct NewJob {
    pub kind: String,
    pub target_scope: Option<String>,
    pub target_server: Option<ServerId>,
    pub idempotency_key: Option<String>,
    /// `None` means "no explicit idempotency key" — a genuinely one-shot
    /// submission. Idempotency *always* applies to schedule materialization.
    pub max_attempts: i64,
    pub not_before: Option<Timestamp>,
    pub deadline: Option<Timestamp>,
    /// The step parameters, written once at submission.
    pub params: Option<serde_json::Value>,
    /// Park the job in `awaiting_approval` instead of `queued`.
    pub requires_approval: bool,
    pub audit_correlation_id: Option<String>,
    pub created_by: String,
}

impl NewJob {
    /// `checkpoint_json` has exactly one document shape, fixed here:
    ///
    /// ```json
    /// {"params": {…}, "progress": {…}}
    /// ```
    ///
    /// Splitting input from progress matters: a requeued job resumes from
    /// its `progress` while keeping the `params` that produced it, and a
    /// handler that overwrote the whole document would destroy the
    /// parameters the next attempt needs.
    pub const PARAMS_KEY: &'static str = "params";
    pub const PROGRESS_KEY: &'static str = "progress";

    /// The initial checkpoint document for `params`, or `None` when there
    /// are none — an argument-less job keeps a NULL column, not an `{}`.
    pub fn checkpoint_for(params: Option<&serde_json::Value>) -> Option<serde_json::Value> {
        params.map(|p| serde_json::json!({ Self::PARAMS_KEY: p }))
    }

    /// The checkpoint a handler writes: parameters preserved, progress
    /// replaced.
    pub fn checkpoint_with_progress(
        params: Option<&serde_json::Value>,
        progress: &serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            Self::PARAMS_KEY: params.cloned().unwrap_or(serde_json::Value::Null),
            Self::PROGRESS_KEY: progress,
        })
    }

    /// A one-shot job of `kind` with default policy: 3 attempts, no
    /// deadline, no approval gate.
    pub fn new(kind: impl Into<String>, created_by: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            target_scope: None,
            target_server: None,
            idempotency_key: None,
            max_attempts: 3,
            not_before: None,
            deadline: None,
            params: None,
            requires_approval: false,
            audit_correlation_id: None,
            created_by: created_by.into(),
        }
    }

    pub fn target_server(mut self, server: ServerId) -> Self {
        self.target_server = Some(server);
        self
    }

    pub fn scoped(mut self, scope: impl Into<String>) -> Self {
        self.target_scope = Some(scope.into());
        self
    }

    pub fn idempotent(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    pub fn attempts(mut self, max_attempts: i64) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    pub fn not_before(mut self, at: Timestamp) -> Self {
        self.not_before = Some(at);
        self
    }

    pub fn deadline(mut self, at: Timestamp) -> Self {
        self.deadline = Some(at);
        self
    }

    pub fn params(mut self, params: serde_json::Value) -> Self {
        self.params = Some(params);
        self
    }

    pub fn awaiting_approval(mut self) -> Self {
        self.requires_approval = true;
        self
    }

    pub fn correlated(mut self, correlation_id: impl Into<String>) -> Self {
        self.audit_correlation_id = Some(correlation_id.into());
        self
    }

    /// The state a job of this shape starts in.
    pub fn initial_state(&self) -> JobState {
        if self.requires_approval {
            JobState::AwaitingApproval
        } else {
            JobState::Queued
        }
    }
}

/// What the engine fires instead of a job. A schedule is a *trigger*, never
/// the work itself: it materializes one job per due slot and advances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: ScheduleId,
    /// The job kind to materialize.
    pub kind: String,
    /// Free-form parameters copied into each materialized job.
    pub params: Option<serde_json::Value>,
    /// Optional cron text, for the human-facing `schedule list`. Interval
    /// schedules leave it `None`; §8.4 deliberately makes cron the
    /// exception, not the base case.
    pub cron_text: Option<String>,
    /// Fixed period in seconds. `None` with `cron_text == None` is a
    /// manual-only schedule: it exists so an operator can fire it, and the
    /// engine never materializes it.
    pub interval_secs: Option<i64>,
    pub enabled: bool,
    pub last_run_at: Option<Timestamp>,
    /// The slot the next job will be stamped with. Also the idempotency
    /// input (`schedule:<id>:<slot>`), which is what makes materialization
    /// restart-safe.
    pub next_run_at: Option<Timestamp>,
    pub catchup: CatchupPolicy,
    pub created_by: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// What to do with slots missed while the daemon was down (§8.4). Bounded
/// either way: an unbounded catch-up storm is an outage of its own.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum CatchupPolicy {
    /// Fire the next slot and forget the misses. Right for anything whose
    /// effect is a convergence to current intent (routes, certs, probes).
    Skip,
    /// Fire exactly one run for all the missed slots. Right for anything
    /// that must not be skipped entirely (retention, a daily report).
    Once,
}

impl CatchupPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Once => "once",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "skip" => Self::Skip,
            "once" => Self::Once,
            _ => return None,
        })
    }
}

impl std::fmt::Display for CatchupPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Submitting a schedule. `interval_secs` is the default shape; `cron_text`
/// is opt-in.
#[derive(Debug, Clone)]
pub struct NewSchedule {
    pub kind: String,
    pub params: Option<serde_json::Value>,
    pub cron_text: Option<String>,
    pub interval_secs: Option<i64>,
    pub catchup: CatchupPolicy,
    /// First slot. `None` means "one interval from now".
    pub next_run_at: Option<Timestamp>,
    pub enabled: bool,
    pub created_by: String,
}

impl NewSchedule {
    /// A periodic schedule firing every `interval_secs`, starting one
    /// interval from `now`.
    pub fn every(kind: impl Into<String>, interval_secs: i64, now: Timestamp) -> Self {
        Self {
            kind: kind.into(),
            params: None,
            cron_text: None,
            interval_secs: Some(interval_secs),
            catchup: CatchupPolicy::Skip,
            next_run_at: Some(now + Timestamp(interval_secs)),
            enabled: true,
            created_by: "system".to_string(),
        }
    }

    pub fn catchup(mut self, policy: CatchupPolicy) -> Self {
        self.catchup = policy;
        self
    }

    pub fn params(mut self, params: serde_json::Value) -> Self {
        self.params = Some(params);
        self
    }

    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    pub fn created_by(mut self, actor: impl Into<String>) -> Self {
        self.created_by = actor.into();
        self
    }
}

impl Schedule {
    /// The idempotency key for one slot. Stamping the *stored*
    /// `next_run_at` is what makes re-materializing the same slot — after
    /// a crash, or twice from two ticks — a no-op.
    pub fn slot_key(&self, slot: Timestamp) -> String {
        format!("schedule:{}:{}", self.id, slot.as_secs())
    }

    /// The job this schedule would materialize for `slot`. The engine
    /// submits it, so slot advance and job creation stay one decision.
    pub fn job_for_slot(&self, slot: Timestamp) -> NewJob {
        NewJob {
            kind: self.kind.clone(),
            target_scope: None,
            target_server: None,
            idempotency_key: Some(self.slot_key(slot)),
            // Bounded, like everything else the engine starts. A schedule
            // whose handler always fails must end in `failed_permanent` for
            // that slot, and let the *next* slot try again — an unlimited
            // budget here is a hot loop with a timer attached.
            max_attempts: 3,
            not_before: Some(slot),
            // A fired slot is superseded by the next one, so it must not sit
            // queued behind a stalled sibling forever: its deadline is the
            // arrival of the slot that replaces it.
            deadline: self.interval_secs.map(|interval| slot + Timestamp(interval)),
            params: self.params.clone(),
            requires_approval: false,
            audit_correlation_id: None,
            created_by: format!("schedule:{}", self.id),
        }
    }

    /// Whether this schedule is due at `now`. A manual-only schedule
    /// (no interval, no cron) is never due.
    pub fn is_due(&self, now: Timestamp) -> bool {
        self.enabled
            && self.interval_secs.is_some()
            && matches!(self.next_run_at, Some(next) if next <= now)
    }

    /// What to do with this schedule at `now`: which slot (if any) becomes
    /// a job, and what to store as the new `next_run_at`.
    ///
    /// Both policies advance past *every* elapsed slot, so a daemon that
    /// was down for a week cannot produce a week of jobs on boot. They
    /// differ only in whether the missed work is run at all — and on a
    /// normal tick (nothing missed) they agree, which is what makes the
    /// policy invisible until it matters.
    pub fn fire(&self, now: Timestamp) -> Option<ScheduleFire> {
        if !self.enabled {
            return None;
        }
        let interval = self.interval_secs?;
        let stored = self.next_run_at?;
        if stored > now {
            return None;
        }
        let elapsed = (now - stored).as_secs();
        // Whole intervals that have gone by since the stored slot. `0`
        // means the stored slot is simply due; `3` means three further
        // slots passed while nobody was looking at them.
        let elapsed_slots = elapsed / interval;
        let last_due = stored + Timestamp(elapsed_slots.saturating_mul(interval));
        let next = last_due + Timestamp(interval);
        let slot = match self.catchup {
            // Nothing was missed: run the due slot like any other tick.
            CatchupPolicy::Skip if elapsed_slots == 0 => Some(stored),
            // Slots went by while we were not looking; let them.
            CatchupPolicy::Skip => None,
            // One run for all of them, stamped with the newest missed slot
            // so a `not_before` in the past makes it immediately claimable.
            CatchupPolicy::Once => Some(last_due),
        };
        Some(ScheduleFire { slot, next })
    }
}

/// The two numbers a schedule tick produces. Split out so the engine
/// cannot materialize a job and forget to advance, or advance and forget
/// to materialize — the pair is one decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleFire {
    /// The slot to submit a job for. `None` means "advance, do not run".
    pub slot: Option<Timestamp>,
    /// The value to store as `next_run_at`. Always strictly future, which
    /// is what bounds a catch-up storm.
    pub next: Timestamp,
}

/// `min(max_backoff, base * 2^attempt)`, in seconds, saturating.
///
/// Pure and deterministic on purpose: the engine adds the jitter, so a
/// test can assert the *shape* of the schedule without racing a random
/// number. `attempt` is the count of attempts already *started*.
pub fn backoff_secs(base: i64, max_backoff: i64, attempt: i64) -> i64 {
    if attempt <= 0 {
        return base.max(0);
    }
    // `1 << shift` overflows long before the value does, so clamp the
    // shift first: beyond 62 doublings anything is already at the ceiling.
    let shift = attempt.min(62) as u32;
    base.max(0)
        .saturating_mul(1i64 << shift)
        .min(max_backoff.max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_names_roundtrip() {
        for &s in JOB_STATES {
            assert_eq!(JobState::parse(s.as_str()), Some(s), "{s} must round-trip");
        }
        assert_eq!(JobState::parse("running; DROP TABLE job"), None);
        assert_eq!(JobState::parse(""), None);
    }

    #[test]
    fn error_class_names_roundtrip() {
        use ErrorClass::*;
        for class in [Retryable, Permanent, Ambiguous, Compensatable, NeedsOperator] {
            assert_eq!(ErrorClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(ErrorClass::parse("flaky"), None);
    }

    #[test]
    fn ambiguous_never_resolves_to_success_without_inspection() {
        // The load-bearing rule of §9.3: an unknown outcome is only ever
        // credited by observation. Nothing jumps from a failure/unknown
        // state straight to `succeeded` except the `inspecting` state,
        // which *is* the observation.
        assert!(!JobState::Ambiguous.can_transition_to(JobState::Succeeded));
        assert!(!JobState::TimedOut.can_transition_to(JobState::Succeeded));
        assert!(!JobState::FailedRetryable.can_transition_to(JobState::Succeeded));
        assert!(!JobState::NeedsOperator.can_transition_to(JobState::Succeeded));
        assert!(JobState::Inspecting.can_transition_to(JobState::Succeeded));
        assert!(JobState::Ambiguous.can_transition_to(JobState::Inspecting));
        assert!(JobState::TimedOut.can_transition_to(JobState::Inspecting));
    }

    #[test]
    fn terminal_states_have_no_exits() {
        for &terminal in &[
            JobState::Succeeded,
            JobState::FailedPermanent,
            JobState::Cancelled,
            JobState::Closed,
        ] {
            assert!(terminal.is_terminal(), "{terminal} must be terminal");
            for &to in JOB_STATES {
                assert!(
                    !terminal.can_transition_to(to),
                    "{terminal} is terminal but allows a transition to {to}"
                );
            }
        }
    }

    #[test]
    fn a_cancelled_running_job_is_not_requeued_implicitly() {
        // Recovery after a cancel goes through the operator, never through
        // the queue: `cancelled -> queued` would resurrect work a human
        // deliberately stopped.
        assert!(!JobState::Cancelled.can_transition_to(JobState::Queued));
        assert!(!JobState::Running.can_transition_to(JobState::Queued));
        assert!(JobState::FailedRetryable.can_transition_to(JobState::Queued));
    }

    #[test]
    fn approval_gate_is_the_only_way_into_the_queue_for_gated_jobs() {
        // A gated job cannot be *claimed*: the claim edge starts at
        // `queued`, so approving is a real transition, not a flag flip.
        assert!(!JobState::AwaitingApproval.can_transition_to(JobState::Running));
        assert!(JobState::AwaitingApproval.can_transition_to(JobState::Queued));
        assert!(JobState::AwaitingApproval.can_transition_to(JobState::Cancelled));
    }

    #[test]
    fn lease_holders_are_the_states_with_live_progress_writes() {
        assert!(JobState::Running.holds_lease());
        assert!(JobState::Inspecting.holds_lease());
        assert!(!JobState::Queued.holds_lease());
        assert!(!JobState::Ambiguous.holds_lease());
    }

    #[test]
    fn claimability_respects_not_before_and_the_lease() {
        let now = Timestamp(1_000);
        let job = Job {
            id: JobId::generate(),
            kind: kind::DEPLOY.to_string(),
            target_scope: Some("app:x".into()),
            target_server: None,
            idempotency_key: None,
            state: JobState::Queued,
            attempt: 0,
            max_attempts: 3,
            not_before: None,
            deadline: None,
            lease_owner: None,
            lease_expires_at: None,
            fencing_token: 0,
            cancel_requested: false,
            checkpoint_json: None,
            result_json: None,
            error_class: None,
            error: None,
            audit_correlation_id: None,
            created_by: "cli".into(),
            created_at: now,
            updated_at: now,
        };
        assert!(job.is_claimable(now));

        // Backoff has not elapsed.
        let later = Job {
            not_before: Some(now + Timestamp(30)),
            ..job.clone()
        };
        assert!(!later.is_claimable(now));
        assert!(later.is_claimable(now + Timestamp(31)));

        // A lease is only ever live on a state that holds one. A `queued`
        // row carrying a lease is unrepresentatable (the schema's CHECK
        // refuses it), which is why `is_claimable` does not have to ask.
        let leased = Job {
            state: JobState::Running,
            lease_expires_at: Some(now + Timestamp(5)),
            ..job.clone()
        };
        assert!(leased.lease_is_live(now));
        assert!(!leased.lease_is_live(now + Timestamp(6)));
        assert!(!leased.is_claimable(now), "a live lease means an owner exists");
        assert!(
            !Job {
                state: JobState::Queued,
                lease_expires_at: Some(now + Timestamp(5)),
                ..job.clone()
            }
            .lease_is_live(now),
            "a requeued row's stale expiry instant must not count as a lease"
        );

        // Only `queued` is ever claimable.
        let running = Job {
            state: JobState::Running,
            lease_expires_at: None,
            ..job.clone()
        };
        assert!(!running.is_claimable(now));
        assert!(!Job {
            state: JobState::NeedsOperator,
            ..job
        }
        .is_claimable(now));
    }

    #[test]
    fn backoff_is_exponential_saturating_and_capped() {
        // base 2s, ceiling 300s.
        assert_eq!(backoff_secs(2, 300, 0), 2);
        assert_eq!(backoff_secs(2, 300, 1), 4);
        assert_eq!(backoff_secs(2, 300, 2), 8);
        assert_eq!(backoff_secs(2, 300, 7), 256);
        assert_eq!(backoff_secs(2, 300, 8), 300, "must clamp at the ceiling");
        assert_eq!(
            backoff_secs(2, 300, 120),
            300,
            "a huge attempt count must saturate, not overflow"
        );
        assert_eq!(backoff_secs(0, 300, 10), 0, "a zero base stays zero");
        assert_eq!(backoff_secs(5, 0, 3), 0, "a zero ceiling means no wait");
    }

    #[test]
    fn attempts_exhaust_at_the_budget_not_after_it() {
        let job = Job {
            id: JobId::generate(),
            kind: kind::DEPLOY.to_string(),
            target_scope: None,
            target_server: None,
            idempotency_key: None,
            state: JobState::FailedRetryable,
            attempt: 2,
            max_attempts: 3,
            not_before: None,
            deadline: None,
            lease_owner: None,
            lease_expires_at: None,
            fencing_token: 2,
            cancel_requested: false,
            checkpoint_json: None,
            result_json: None,
            error_class: Some(ErrorClass::Retryable),
            error: None,
            audit_correlation_id: None,
            created_by: "cli".into(),
            created_at: Timestamp(1),
            updated_at: Timestamp(1),
        };
        assert!(!job.attempts_exhausted());
        assert!(Job { attempt: 3, ..job.clone() }.attempts_exhausted());
        assert!(Job { attempt: 9, ..job }.attempts_exhausted());
    }

    #[test]
    fn deadline_comparison_is_inclusive() {
        let now = Timestamp(500);
        let job = Job {
            id: JobId::generate(),
            kind: kind::ROUTES_RECONCILE.to_string(),
            target_scope: None,
            target_server: None,
            idempotency_key: None,
            state: JobState::Running,
            attempt: 1,
            max_attempts: 1,
            not_before: None,
            deadline: Some(now),
            lease_owner: Some("w".into()),
            lease_expires_at: Some(now + Timestamp(10)),
            fencing_token: 1,
            cancel_requested: false,
            checkpoint_json: None,
            result_json: None,
            error_class: None,
            error: None,
            audit_correlation_id: None,
            created_by: "cli".into(),
            created_at: now,
            updated_at: now,
        };
        assert!(!job.is_past_deadline(now - Timestamp(1)));
        assert!(job.is_past_deadline(now));
        assert!(job.is_past_deadline(now + Timestamp(1)));
        assert!(!Job {
            deadline: None,
            ..job
        }
        .is_past_deadline(now));
    }

    #[test]
    fn new_job_defaults_are_conservative() {
        let j = NewJob::new(kind::DEPLOY, "cli");
        assert_eq!(j.initial_state(), JobState::Queued);
        assert_eq!(j.max_attempts, 3);
        assert_eq!(j.deadline, None);
        assert_eq!(j.idempotency_key, None);
        assert!(j.target_scope.is_none());
        assert_eq!(j.awaiting_approval().initial_state(), JobState::AwaitingApproval);
    }

    #[test]
    fn schedule_slot_keys_are_stable_and_scoped_to_the_slot() {
        let now = Timestamp(1_700_000_000);
        let s = Schedule {
            id: ScheduleId::from_bytes([7; 16]),
            kind: kind::RETENTION_PRUNE.to_string(),
            params: Some(serde_json::json!({"days": 30})),
            cron_text: None,
            interval_secs: Some(86_400),
            enabled: true,
            last_run_at: None,
            next_run_at: Some(now),
            catchup: CatchupPolicy::Once,
            created_by: "system".into(),
            created_at: now,
            updated_at: now,
        };
        assert_eq!(
            s.slot_key(now),
            format!("schedule:{}:1700000000", s.id),
            "the slot key must be reproducible from stored state alone"
        );
        assert_ne!(s.slot_key(now), s.slot_key(now + Timestamp(1)));
        assert!(!s.is_due(now - Timestamp(1)));
        assert!(s.is_due(now));
        assert!(Job::new(JobId::generate(), s.job_for_slot(now), now).idempotency_key
            .as_deref()
            == Some(s.slot_key(now).as_str()));
        let fired = Job::new(JobId::generate(), s.job_for_slot(now), now);
        assert_eq!(fired.not_before, Some(now));
        assert_eq!(fired.kind, kind::RETENTION_PRUNE);
        assert_eq!(fired.state, JobState::Queued);
        assert!(!fired.cancel_requested);
        assert_eq!(fired.fencing_token, 0);
        assert_eq!(fired.attempt, 0);

        // A disabled schedule is never due, and a manual one has no slot.
        assert!(!Schedule {
            enabled: false,
            ..s.clone()
        }
        .is_due(now));
        assert!(!Schedule {
            interval_secs: None,
            ..s
        }
        .is_due(now));
    }

    #[test]
    fn catchup_policy_roundtrips() {
        for p in [CatchupPolicy::Skip, CatchupPolicy::Once] {
            assert_eq!(CatchupPolicy::parse(p.as_str()), Some(p));
        }
        assert_eq!(CatchupPolicy::parse("always"), None);
    }

    /// A daily prune, first slot at `T`, `interval = 86_400`.
    fn daily(catchup: CatchupPolicy, next_run_at: Timestamp) -> Schedule {
        Schedule {
            id: ScheduleId::from_bytes([3; 16]),
            kind: kind::RETENTION_PRUNE.to_string(),
            params: None,
            cron_text: None,
            interval_secs: Some(86_400),
            enabled: true,
            last_run_at: None,
            next_run_at: Some(next_run_at),
            catchup,
            created_by: "system".into(),
            created_at: next_run_at,
            updated_at: next_run_at,
        }
    }

    #[test]
    fn a_normal_tick_fires_its_slot_for_either_catchup_policy() {
        let t = Timestamp(1_000_000);
        for policy in [CatchupPolicy::Skip, CatchupPolicy::Once] {
            let s = daily(policy, t);
            let fired = s.fire(t).expect("the slot is due exactly at now");
            assert_eq!(fired.slot, Some(t), "{policy} must run the due slot");
            assert_eq!(fired.next, t + Timestamp(86_400));
            // Not yet due: nothing happens and nothing advances.
            assert!(s.fire(t - Timestamp(1)).is_none());
        }
    }

    #[test]
    fn catchup_once_runs_the_missed_window_exactly_once() {
        // Down for three days: three slots elapsed, one run.
        let start = Timestamp(1_000_000);
        let s = daily(CatchupPolicy::Once, start);
        let now = start + Timestamp(3 * 86_400 + 60);
        let fired = s.fire(now).expect("a catch-up run is due");
        assert_eq!(
            fired.slot,
            Some(start + Timestamp(3 * 86_400)),
            "the run is stamped with the newest missed slot"
        );
        assert_eq!(fired.next, start + Timestamp(4 * 86_400));
        assert!(
            fired.next > now,
            "the next slot must be in the future, or the tick re-fires forever"
        );
        // The slot is in the past, so the materialized job is claimable
        // immediately — that is the point of a catch-up run.
        assert!(fired.slot.unwrap() <= now);
    }

    #[test]
    fn catchup_skip_advances_without_running_anything() {
        let start = Timestamp(1_000_000);
        let s = daily(CatchupPolicy::Skip, start);
        let now = start + Timestamp(3 * 86_400 + 60);
        let fired = s.fire(now).expect("the schedule still advances");
        assert_eq!(
            fired.slot, None,
            "skip means the missed work is missed; no job is created"
        );
        assert_eq!(fired.next, start + Timestamp(4 * 86_400));
        assert!(fired.next > now);
    }

    #[test]
    fn neither_policy_can_produce_a_catchup_storm() {
        // A month down, a fifteen-second reconciler: 172_800 slots elapsed.
        // Neither policy may return more than one job, and both must land
        // strictly in the future.
        let start = Timestamp(1_000_000);
        let now = start + Timestamp(30 * 86_400);
        for policy in [CatchupPolicy::Skip, CatchupPolicy::Once] {
            let s = Schedule {
                interval_secs: Some(15),
                ..daily(policy, start)
            };
            let fired = s.fire(now).unwrap_or_else(|| panic!("{policy} must be due"));
            assert!(fired.slot.map(|slot| slot <= now).unwrap_or(true));
            assert!(fired.next > now, "{policy} advanced into the past");
            // And the advance is idempotent: re-firing at `now` after
            // storing `next` finds nothing due.
            let after = Schedule {
                next_run_at: Some(fired.next),
                ..s
            };
            assert!(after.fire(now).is_none(), "{policy} would re-fire");
        }
    }

    #[test]
    fn a_disabled_or_manual_schedule_never_fires() {
        let t = Timestamp(1_000_000);
        assert!(Schedule {
            enabled: false,
            ..daily(CatchupPolicy::Once, t)
        }
        .fire(t)
        .is_none());
        // No interval = nothing to compute a slot from.
        assert!(Schedule {
            interval_secs: None,
            ..daily(CatchupPolicy::Once, t)
        }
        .fire(t)
        .is_none());
        // No stored slot = nothing due.
        assert!(Schedule {
            next_run_at: None,
            ..daily(CatchupPolicy::Once, t)
        }
        .fire(t)
        .is_none());
    }

    #[test]
    fn deadline_outcome_depends_on_whether_work_started() {
        // The honest rule the sweeper implements: a job that never started
        // has no unknown effect, so it is simply cancelled; a job that
        // started may have done something, so it goes to the inspect path.
        let started = JobState::FailedRetryable;
        let never = JobState::AwaitingApproval;
        assert!(started.can_transition_to(JobState::TimedOut));
        assert!(started.can_transition_to(JobState::Cancelled));
        assert!(!never.can_transition_to(JobState::TimedOut));
        assert!(never.can_transition_to(JobState::Cancelled));
        // And `timed_out` cannot claim success: only inspection can.
        assert!(!JobState::TimedOut.can_transition_to(JobState::Succeeded));
        assert!(JobState::TimedOut.can_transition_to(JobState::Inspecting));
    }

    #[test]
    fn fire_never_returns_a_slot_at_or_after_its_next_instant() {
        // The invariant that keeps the engine from double-materializing:
        // the slot it runs is the one it is replacing, and the value it
        // stores is strictly later.
        let start = Timestamp(1_000_000);
        for elapsed in [0, 1, 14, 15, 16, 86_399, 86_400, 200_000] {
            for policy in [CatchupPolicy::Skip, CatchupPolicy::Once] {
                let s = Schedule {
                    interval_secs: Some(15),
                    ..daily(policy, start)
                };
                let now = start + Timestamp(elapsed);
                let Some(fired) = s.fire(now) else {
                    continue;
                };
                assert!(fired.next > now, "elapsed {elapsed}: next must be future");
                if let Some(slot) = fired.slot {
                    assert!(slot <= now, "elapsed {elapsed}: a future slot cannot run");
                    assert!(slot < fired.next, "the slot must be the one being replaced");
                }
            }
        }
    }

    #[test]
    fn app_scope_namespaces_the_resource_key() {
        let app = super::super::AppId::from_bytes([1; 16]);
        assert_eq!(Job::app_scope(app), format!("app:{app}"));
        assert_ne!(Job::app_scope(app), app.to_string());
    }

    /// `Job` is not constructible from `NewJob` inside core (the storage
    /// adapter assigns timestamps and ids), but the *shape* must survive:
    /// every field `NewJob` carries reappears on the row.
    #[test]
    fn checkpoint_document_keeps_params_and_progress_apart() {
        let params = serde_json::json!({"image": "nginx:1.27"});

        // Submission writes params only; an argument-less job keeps NULL.
        let initial = NewJob::checkpoint_for(Some(&params));
        assert_eq!(
            initial.as_ref().and_then(|d| d.get("progress")),
            None,
            "a fresh job has no progress"
        );
        assert_eq!(NewJob::checkpoint_for(None), None, "no params, no document");

        let job = Job::new(
            JobId::generate(),
            NewJob::new(kind::DEPLOY, "cli").params(params.clone()),
            Timestamp(10),
        );
        assert_eq!(job.params(), Some(params.clone()));
        assert_eq!(job.progress(), None);

        // A resume rewrites the progress and must not lose the params:
        // without them the next attempt cannot tell what it was asked to do.
        let resumed = NewJob::checkpoint_with_progress(job.params().as_ref(), &serde_json::json!({"step": 2}));
        let after = Job {
            checkpoint_json: Some(resumed),
            ..job
        };
        assert_eq!(after.params(), Some(params), "params survive a progress write");
        assert_eq!(after.progress(), Some(serde_json::json!({"step": 2})));

        // A handler that writes progress with no params at all keeps the
        // shape readable: the null slot must read back as absent, not as
        // `Some(Value::Null)`.
        let bare = NewJob::checkpoint_with_progress(None, &serde_json::json!({"step": 1}));
        let after = Job {
            checkpoint_json: Some(bare),
            ..Job::new(JobId::generate(), NewJob::new(kind::DEPLOY, "cli"), Timestamp(1))
        };
        assert_eq!(after.params(), None);
        assert_eq!(after.progress(), Some(serde_json::json!({"step": 1})));
    }

    #[test]
    fn new_job_carries_every_submission_input() {
        let j = NewJob::new(kind::DEPLOY, "actor:u1:owner")
            .scoped("app:abc")
            .idempotent("deploy:app:abc:sha")
            .attempts(5)
            .deadline(Timestamp(99))
            .params(serde_json::json!({"image": "x"}))
            .correlated("corrid");
        assert_eq!(j.target_scope.as_deref(), Some("app:abc"));
        assert_eq!(j.idempotency_key.as_deref(), Some("deploy:app:abc:sha"));
        assert_eq!(j.max_attempts, 5);
        assert_eq!(j.deadline, Some(Timestamp(99)));
        assert_eq!(j.audit_correlation_id.as_deref(), Some("corrid"));
        assert_eq!(j.created_by, "actor:u1:owner");
        assert!(j.params.is_some());
    }
}
