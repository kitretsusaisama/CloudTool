// `JobPort` on SQLite — the orchestrator's durable state (migration 0029).
//
// Three rules shape every method in this file.
//
// **A claim is one statement.** SQLite has no `SKIP LOCKED`, and the plan
// (§8.2) does not need it: a single-writer engine whose claim bumps the
// fencing token *in the same statement* that selects the row gives each
// would-be owner a distinct row, and does it without a second round trip.
// The whole claim is `UPDATE … FROM (SELECT … LIMIT 1) … RETURNING`, so no
// window exists in which two workers can both believe they won.
//
// **Fencing is a failed write, not an error.** `Stale` is the answer a
// worker gets when it no longer owns the job. It must never be retried
// with a different fence: the point of the fence is that the *new* owner's
// writes are the only ones that land.
//
// **The FSM is enforced here, in the CAS.** `sovereign-core` owns the
// transition table; this file refuses any write whose current state has no
// edge to the requested one. A use case cannot reach an illegal state by
// forgetting to check, because the row is read and written inside one
// transaction and the write is conditional on what was read.
//
// Auditing follows `is_evidence`: a scheduled job converging on its
// fifteen-second tick is a heartbeat, and the audit table is the one table
// retention never prunes. Human submissions and anything that did not
// simply succeed are evidence and get a row.

use async_trait::async_trait;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, Transaction};

use sovereign_core::domain::{
    backoff_secs, kind::JOB_CLAIM, kind::JOB_SUBMIT, kind::JOB_TRANSITION, kind::SCHEDULE_CHANGE,
    derive_command_id, derive_step_command_id, validate_command_step_key, AgentCommand,
    AgentCommandState, AuditEvent, CatchupPolicy, CommandAck, ErrorClass, Job, JobId,
    JobState, NewJob, NewSchedule, Schedule, ScheduleId, ServerId, Timestamp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::jobs::{Claim, Fenced, JobMetricsSnapshot, JobPort, Settlement};

use crate::app::append_audit;
use crate::{
    SqliteState, WRITE_TX_BACKOFF_BASE_MS, WRITE_TX_BACKOFF_MAX_MS, WRITE_TX_BUSY_RETRIES,
};

/// The base and ceiling for the backoff a *reclaimed* job gets.
///
/// Distinct from a handler's own retry policy on purpose: the sweeper does
/// not know why a worker vanished (pause, crash, partition), and re-claiming
/// the job instantly would re-create whatever condition killed it.
const RECLAIM_BACKOFF_BASE_SECS: i64 = 5;
const RECLAIM_BACKOFF_MAX_SECS: i64 = 5 * 60;

/// The columns a `Job` reads back from. One list, so a `SELECT` and a
/// `RETURNING` clause cannot drift apart.
const JOB_COLUMNS: &str = "id, kind, target_scope, target_server, idempotency_key, state, attempt, max_attempts, \
     not_before, deadline, lease_owner, lease_expires_at, fencing_token, cancel_requested, \
     checkpoint_json, result_json, error_class, error, audit_correlation_id, created_by, \
     created_at, updated_at";

const SCHEDULE_COLUMNS: &str = "id, kind, params, cron_text, interval_secs, enabled, last_run_at, \
     next_run_at, catchup, created_by, created_at, updated_at";

/// A corrupt `state`/`error_class` value: the CHECK constraints should make
/// this impossible, so if it happens the database was edited by hand or a
/// migration was skipped. Saying "unknown value in column" is the whole
/// point — guessing a default here would let the engine settle a job it
/// cannot classify.
fn corrupt(column: &str, value: &str) -> AppError {
    AppError::Storage(format!(
        "job table has an unreadable {column}: `{value}`; run `sovereign doctor` \
         and check for a schema that does not match migration 0029"
    ))
}

fn json_col(row: &SqliteRow, column: &'static str) -> Result<Option<serde_json::Value>, AppError> {
    let raw: Option<String> = row
        .try_get(column)
        .map_err(|e| AppError::Storage(format!("read {column}: {e}")))?;
    match raw {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| AppError::Storage(format!("{column} is not valid JSON: {e}"))),
    }
}

fn ts_col(row: &SqliteRow, column: &'static str) -> Result<Option<Timestamp>, AppError> {
    let raw: Option<i64> = row
        .try_get(column)
        .map_err(|e| AppError::Storage(format!("read {column}: {e}")))?;
    Ok(raw.map(Timestamp))
}

fn job_from_row(row: &SqliteRow) -> Result<Job, AppError> {
    let state_txt: String = row
        .try_get("state")
        .map_err(|e| AppError::Storage(format!("read state: {e}")))?;
    let state = JobState::parse(&state_txt).ok_or_else(|| corrupt("state", &state_txt))?;

    let error_class_txt: Option<String> = row
        .try_get("error_class")
        .map_err(|e| AppError::Storage(format!("read error_class: {e}")))?;
    let error_class = match error_class_txt.as_deref() {
        None => None,
        Some(s) => Some(ErrorClass::parse(s).ok_or_else(|| corrupt("error_class", s))?),
    };

    Ok(Job {
        id: row
            .try_get("id")
            .map_err(|e| AppError::Storage(format!("read id: {e}")))?,
        kind: row
            .try_get("kind")
            .map_err(|e| AppError::Storage(format!("read kind: {e}")))?,
        target_scope: row
            .try_get("target_scope")
            .map_err(|e| AppError::Storage(format!("read target_scope: {e}")))?,
        target_server: {
            let s: Option<uuid::Uuid> = row
                .try_get("target_server")
                .map_err(|e| AppError::Storage(format!("read target_server: {e}")))?;
            s.map(ServerId)
        },
        idempotency_key: row
            .try_get("idempotency_key")
            .map_err(|e| AppError::Storage(format!("read idempotency_key: {e}")))?,
        state,
        attempt: row
            .try_get("attempt")
            .map_err(|e| AppError::Storage(format!("read attempt: {e}")))?,
        max_attempts: row
            .try_get("max_attempts")
            .map_err(|e| AppError::Storage(format!("read max_attempts: {e}")))?,
        not_before: ts_col(row, "not_before")?,
        deadline: ts_col(row, "deadline")?,
        lease_owner: row
            .try_get("lease_owner")
            .map_err(|e| AppError::Storage(format!("read lease_owner: {e}")))?,
        lease_expires_at: ts_col(row, "lease_expires_at")?,
        fencing_token: row
            .try_get("fencing_token")
            .map_err(|e| AppError::Storage(format!("read fencing_token: {e}")))?,
        cancel_requested: row
            .try_get("cancel_requested")
            .map_err(|e| AppError::Storage(format!("read cancel_requested: {e}")))?,
        checkpoint_json: json_col(row, "checkpoint_json")?,
        result_json: json_col(row, "result_json")?,
        error_class,
        error: row
            .try_get("error")
            .map_err(|e| AppError::Storage(format!("read error: {e}")))?,
        audit_correlation_id: row
            .try_get("audit_correlation_id")
            .map_err(|e| AppError::Storage(format!("read audit_correlation_id: {e}")))?,
        created_by: row
            .try_get("created_by")
            .map_err(|e| AppError::Storage(format!("read created_by: {e}")))?,
        created_at: Timestamp(
            row.try_get("created_at")
                .map_err(|e| AppError::Storage(format!("read created_at: {e}")))?,
        ),
        updated_at: Timestamp(
            row.try_get("updated_at")
                .map_err(|e| AppError::Storage(format!("read updated_at: {e}")))?,
        ),
    })
}

fn schedule_from_row(row: &SqliteRow) -> Result<Schedule, AppError> {
    let catchup_txt: String = row
        .try_get("catchup")
        .map_err(|e| AppError::Storage(format!("read catchup: {e}")))?;
    Ok(Schedule {
        id: row
            .try_get("id")
            .map_err(|e| AppError::Storage(format!("read schedule id: {e}")))?,
        kind: row
            .try_get("kind")
            .map_err(|e| AppError::Storage(format!("read schedule kind: {e}")))?,
        params: json_col(row, "params")?,
        cron_text: row
            .try_get("cron_text")
            .map_err(|e| AppError::Storage(format!("read cron_text: {e}")))?,
        interval_secs: row
            .try_get("interval_secs")
            .map_err(|e| AppError::Storage(format!("read interval_secs: {e}")))?,
        enabled: row
            .try_get("enabled")
            .map_err(|e| AppError::Storage(format!("read enabled: {e}")))?,
        last_run_at: ts_col(row, "last_run_at")?,
        next_run_at: ts_col(row, "next_run_at")?,
        catchup: CatchupPolicy::parse(&catchup_txt)
            .ok_or_else(|| corrupt("catchup", &catchup_txt))?,
        created_by: row
            .try_get("created_by")
            .map_err(|e| AppError::Storage(format!("read schedule created_by: {e}")))?,
        created_at: Timestamp(
            row.try_get("created_at")
                .map_err(|e| AppError::Storage(format!("read schedule created_at: {e}")))?,
        ),
        updated_at: Timestamp(
            row.try_get("updated_at")
                .map_err(|e| AppError::Storage(format!("read schedule updated_at: {e}")))?,
        ),
    })
}

/// Evidence, not heartbeat. See the module header.
///
/// A job that a *schedule* started and that ended in `succeeded` is the
/// daemon confirming it is still alive — a row per tick, in the one table
/// retention never prunes. Everything else (a human's submission, any
/// failure, any ambiguity) is evidence and gets written.
fn is_evidence(created_by: &str, to: JobState) -> bool {
    !(created_by.starts_with("schedule:") && to == JobState::Succeeded)
}

fn job_target(id: JobId, kind: &str) -> String {
    format!("job:{kind}:{id}")
}

/// What a fenced write needs to know about the row before it decides.
struct Guard {
    state: JobState,
    fencing_token: i64,
    kind: String,
    created_by: String,
    /// The stored checkpoint document, so a progress write can merge into it
    /// instead of overwriting the submission parameters it carries.
    checkpoint_json: Option<serde_json::Value>,
}

impl SqliteState {
    /// Read the row a fenced write is about to change, inside its
    /// transaction. `None` means the job is gone.
    async fn guard(
        tx: &mut Transaction<'_, sqlx::Sqlite>,
        id: JobId,
    ) -> Result<Option<Guard>, AppError> {
        let row = sqlx::query(
            "SELECT state, fencing_token, kind, created_by, checkpoint_json \
             FROM job WHERE id = ?",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| AppError::Storage(format!("job guard: {e}")))?;
        let Some(row) = row else { return Ok(None) };
        let state_txt: String = row.try_get("state").map_err(AppError::from)?;
        let state = JobState::parse(&state_txt).ok_or_else(|| corrupt("state", &state_txt))?;
        Ok(Some(Guard {
            state,
            fencing_token: row.try_get("fencing_token").map_err(AppError::from)?,
            kind: row.try_get("kind").map_err(AppError::from)?,
            created_by: row.try_get("created_by").map_err(AppError::from)?,
            checkpoint_json: json_col(&row, "checkpoint_json")?,
        }))
    }

    /// One write transaction, with the bounded retry §9.3 asks for.
    ///
    /// The retry is on **opening** the transaction only. Once a write has
    /// started, a busy error means something else holds the file and the
    /// correct move is to let the caller see it — retrying inside an open
    /// transaction is how a stale read gets baked into a write.
    async fn write_tx(&self) -> Result<Transaction<'_, sqlx::Sqlite>, AppError> {
        let mut attempts = 0u32;
        loop {
            match self.pool.begin().await {
                Ok(tx) => return Ok(tx),
                Err(e) if is_busy(&e) && attempts < WRITE_TX_BUSY_RETRIES => {
                    attempts += 1;
                    let wait_ms = busy_backoff_ms(attempts - 1);
                    tracing::debug!(
                        attempts,
                        wait_ms,
                        "sqlite refused a write transaction; retrying"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                }
                Err(e) => return Err(AppError::from(e)),
            }
        }
    }
}

/// The busy-retry ladder, in milliseconds.
///
/// Deliberately not [`backoff_secs`]: a job's backoff is a durable,
/// operator-visible delay stored in `not_before`, while this is a
/// sub-tick contention hint. Sleeping whole seconds here would stall every
/// other due job for the sake of one locked file.
fn busy_backoff_ms(attempt: u32) -> u64 {
    (WRITE_TX_BACKOFF_BASE_MS << attempt.min(6)).min(WRITE_TX_BACKOFF_MAX_MS)
}

/// Whether a sqlx error is SQLite saying "not while that other writer is
/// open" — the transient class worth a bounded retry.
fn is_busy(err: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = err else {
        return false;
    };
    // SQLite's primary codes are 5 (BUSY) and 6 (LOCKED); the extended
    // forms (e.g. 261 BUSY_SNAPSHOT) share the primary in the low bits, so
    // masking is what makes the check stable across sqlx patch versions.
    if let Some(code) = db.code() {
        if let Ok(raw) = code.parse::<i64>() {
            if matches!(raw & 0xff, 5 | 6) {
                return true;
            }
        }
    }
    let text = db.to_string();
    text.contains("database is locked") || text.contains("database table is locked")
}

fn encode_json(value: &Option<serde_json::Value>) -> Result<Option<String>, AppError> {
    match value {
        None => Ok(None),
        Some(v) => serde_json::to_string(v)
            .map(Some)
            .map_err(|e| AppError::internal(format!("encode job json: {e}"))),
    }
}

/// Clamp operator-facing failure text to the column's CHECK limit, so a
/// 200 KB stack trace from an adapter cannot fail the very write that is
/// trying to record the failure.
///
/// The budget leaves room for the "omitted" marker: a clamp that produces a
/// string *longer* than the limit it is enforcing would fail the write and
/// lose the failure it was recording.
fn clamp_error(error: Option<String>) -> Option<String> {
    const MAX: usize = 2000;
    const RESERVE: usize = 64;
    error.map(|e| {
        if e.len() <= MAX {
            return e;
        }
        let mut cut = MAX - RESERVE;
        while !e.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…[{} bytes omitted]", &e[..cut], e.len() - cut)
    })
}

#[async_trait]
impl JobPort for SqliteState {
    async fn submit_job(&self, new: NewJob) -> Result<Job, AppError> {
        let id = JobId::generate();
        let now = Timestamp::now();
        let job = Job::new(id, new, now);

        let mut tx = self.write_tx().await?;

        // Idempotent retries must continue to fold onto the original job even
        // when the queue is full. Only a genuinely new live job consumes a
        // capacity slot.
        let duplicate_exists = if let Some(key) = job.idempotency_key.as_deref() {
            sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM job WHERE idempotency_key = ?)")
                .bind(key)
                .fetch_one(&mut *tx)
                .await
                .map_err(AppError::from)? != 0
        } else {
            false
        };
        if !duplicate_exists {
            let live: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job WHERE state IN ('queued','running')",
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(AppError::from)?;
            if live >= self.max_live_jobs {
                return Err(AppError::Overloaded {
                    capacity: "jobs",
                    retry_after_secs: 5,
                });
            }
        }

        // `ON CONFLICT DO NOTHING` plus `RETURNING`: a conflicted row is
        // not returned, so "did I create it, or was it already there?" is
        // answered by the same statement that did the work.
        let inserted: Option<(JobId,)> = sqlx::query_as(
            "INSERT INTO job (id, kind, target_scope, target_server, idempotency_key, state, attempt, \
             max_attempts, not_before, deadline, fencing_token, cancel_requested, \
             checkpoint_json, audit_correlation_id, created_by, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, 0, 0, ?, ?, ?, ?, ?) \
             ON CONFLICT (idempotency_key) DO NOTHING \
             RETURNING id",
        )
        .bind(job.id.as_uuid())
        .bind(&job.kind)
        .bind(&job.target_scope)
        .bind(job.target_server.map(|s| s.as_uuid()))
        .bind(&job.idempotency_key)
        .bind(job.state.as_str())
        .bind(job.max_attempts)
        .bind(job.not_before.map(|t| t.as_secs()))
        .bind(job.deadline.map(|t| t.as_secs()))
        .bind(encode_json(&job.checkpoint_json)?)
        .bind(&job.audit_correlation_id)
        .bind(&job.created_by)
        .bind(job.created_at.as_secs())
        .bind(job.updated_at.as_secs())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("submit_job: {e}")))?;

        if inserted.is_some() {
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: job.created_by.clone(),
                    kind: JOB_SUBMIT,
                    target: Some(job_target(job.id, &job.kind)),
                    payload: serde_json::json!({
                        "job_id": job.id.to_string(),
                        "job_kind": job.kind,
                        "target_scope": job.target_scope,
                        "idempotency_key": job.idempotency_key,
                        "state": job.state.as_str(),
                        "max_attempts": job.max_attempts,
                    }),
                    policy_decision: None,
                },
            )
            .await?;
            tx.commit().await.map_err(AppError::from)?;
            return Ok(job);
        }

        // Duplicate submission: fold onto the job that already exists, and
        // record that it happened. This is the §9.3 row "duplicate
        // submission — idempotency_key UNIQUE returns the existing job".
        let key = job.idempotency_key.clone().ok_or_else(|| {
            AppError::internal("submit_job: an insert without an idempotency key cannot conflict")
        })?;
        let row = sqlx::query(&format!("SELECT {JOB_COLUMNS} FROM job WHERE idempotency_key = ?"))
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("submit_job (dup read): {e}")))?
            .ok_or_else(|| {
                AppError::Storage(format!(
                    "idempotency key `{key}` conflicted but no row carries it"
                ))
            })?;
        let existing = job_from_row(&row)?;
        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: existing.created_by.clone(),
                kind: JOB_SUBMIT,
                target: Some(job_target(existing.id, &existing.kind)),
                payload: serde_json::json!({
                    "job_id": existing.id.to_string(),
                    "idempotency_key": key,
                    "duplicate": true,
                    "state": existing.state.as_str(),
                }),
                policy_decision: Some(serde_json::json!({
                    "allow": false,
                    "reason": "a job with this idempotency key already exists",
                })),
            },
        )
        .await?;
        tx.commit().await.map_err(AppError::from)?;
        Ok(existing)
    }

    async fn get_job(&self, id: JobId) -> Result<Option<Job>, AppError> {
        let row = sqlx::query(&format!("SELECT {JOB_COLUMNS} FROM job WHERE id = ?"))
            .bind(id.as_uuid())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("get_job: {e}")))?;
        row.map(|r| job_from_row(&r)).transpose()
    }

    async fn metrics_for_kind(&self, kind: &str) -> Result<JobMetricsSnapshot, AppError> {
        let rows = sqlx::query(
            "SELECT state, COUNT(*) AS row_count, \
             MIN(CASE WHEN state = 'queued' THEN created_at END) AS oldest_queued_at \
             FROM job WHERE kind = ? GROUP BY state",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("job metrics snapshot: {e}")))?;

        let mut snapshot = JobMetricsSnapshot::default();
        for row in rows {
            let state_raw: String = row
                .try_get("state")
                .map_err(|e| AppError::Storage(format!("job metrics state: {e}")))?;
            let state = JobState::parse(&state_raw)
                .ok_or_else(|| corrupt("state", &state_raw))?;
            let count: i64 = row
                .try_get("row_count")
                .map_err(|e| AppError::Storage(format!("job metrics count: {e}")))?;
            if count < 0 {
                return Err(AppError::Storage("job metrics count was negative".into()));
            }
            snapshot.counts_by_state.insert(state, count as u64);
            if state == JobState::Queued {
                let oldest: Option<i64> = row
                    .try_get("oldest_queued_at")
                    .map_err(|e| AppError::Storage(format!("job metrics oldest queued: {e}")))?;
                snapshot.oldest_queued_at = oldest.map(Timestamp);
            }
        }
        Ok(snapshot)
    }

    async fn list_jobs(
        &self,
        state: Option<JobState>,
        kind: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Job>, AppError> {
        let mut sql = format!("SELECT {JOB_COLUMNS} FROM job WHERE 1 = 1");
        if state.is_some() {
            sql.push_str(" AND state = ?");
        }
        if kind.is_some() {
            sql.push_str(" AND kind = ?");
        }
        sql.push_str(" ORDER BY created_at DESC, id LIMIT ?");

        let mut query = sqlx::query(&sql);
        if let Some(s) = state {
            query = query.bind(s.as_str());
        }
        if let Some(k) = kind {
            query = query.bind(k);
        }
        // Bounded, always: an unbounded listing of a table the engine writes
        // every tick is how a read turns into a stall.
        query = query.bind(limit.clamp(1, 1000));

        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("list_jobs: {e}")))?;
        rows.iter().map(job_from_row).collect()
    }

    async fn claim_job(
        &self,
        owner: &str,
        lease_secs: i64,
        now: Timestamp,
    ) -> Result<Option<Claim>, AppError> {
        // A claim starts an attempt, so the budget moves with it.
        self.acquire(
            owner,
            lease_secs,
            now,
            &[JobState::Queued],
            JobState::Running,
            true,
        )
        .await
    }

    async fn claim_inspection(
        &self,
        owner: &str,
        lease_secs: i64,
        now: Timestamp,
    ) -> Result<Option<Claim>, AppError> {
        // The two states whose whole answer is "go and look". An inspection
        // observes; it does not try again, so `attempt` stays put.
        self.acquire(
            owner,
            lease_secs,
            now,
            &[JobState::Ambiguous, JobState::TimedOut],
            JobState::Inspecting,
            false,
        )
        .await
    }

    async fn save_checkpoint(
        &self,
        id: JobId,
        fencing_token: i64,
        progress: &serde_json::Value,
    ) -> Result<Fenced, AppError> {
        let now = Timestamp::now();
        let mut tx = self.write_tx().await?;

        let Some(guard) = Self::guard(&mut tx, id).await? else {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        };
        if guard.fencing_token != fencing_token {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        if !guard.state.holds_lease() {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        }

        // The caller hands over *progress*, and the merge into the fixed
        // checkpoint document happens here. A read-modify-write in the
        // engine would have the handler decide its own document shape, and
        // the first handler that overwrote `params` would destroy the input
        // the next attempt needs in order to resume.
        let params = guard
            .checkpoint_json
            .as_ref()
            .and_then(|doc| doc.get(NewJob::PARAMS_KEY))
            .filter(|v| !v.is_null())
            .cloned();
        let merged = NewJob::checkpoint_with_progress(params.as_ref(), progress);
        let text = serde_json::to_string(&merged)
            .map_err(|e| AppError::internal(format!("encode checkpoint: {e}")))?;

        let result = sqlx::query(
            "UPDATE job SET checkpoint_json = ?, updated_at = ? \
             WHERE id = ? AND fencing_token = ? AND state = ?",
        )
        .bind(&text)
        .bind(now.as_secs())
        .bind(id.as_uuid())
        .bind(fencing_token)
        .bind(guard.state.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("save_checkpoint: {e}")))?;

        if result.rows_affected() != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Fenced::Applied)
    }

    async fn advance(
        &self,
        id: JobId,
        fencing_token: i64,
        to: JobState,
        actor: &str,
    ) -> Result<Fenced, AppError> {
        self.fenced_transition(id, fencing_token, to, None, None, None, None, actor, true)
            .await
    }

    async fn renew_lease(
        &self,
        id: JobId,
        fencing_token: i64,
        lease_secs: i64,
        now: Timestamp,
    ) -> Result<Fenced, AppError> {
        let expires = now + Timestamp(lease_secs.max(1));
        let mut tx = self.write_tx().await?;

        let Some(guard) = Self::guard(&mut tx, id).await? else {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        };
        if guard.fencing_token != fencing_token || !guard.state.holds_lease() {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(if guard.fencing_token != fencing_token {
                Fenced::Stale
            } else {
                Fenced::Absent
            });
        }

        let result = sqlx::query(
            "UPDATE job SET lease_expires_at = ?, updated_at = ? \
             WHERE id = ? AND fencing_token = ? AND state = ?",
        )
        .bind(expires.as_secs())
        .bind(now.as_secs())
        .bind(id.as_uuid())
        .bind(fencing_token)
        .bind(guard.state.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("renew_lease: {e}")))?;

        if result.rows_affected() != 1 {
            // Somebody else moved the row between the guard read and this
            // write. Roll back: the extension we just computed is not
            // theirs to inherit.
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        // A renewal that is not committed is a lease that expires on time
        // while its holder believes it was extended — which is the precise
        // condition fencing exists to survive, manufactured here.
        tx.commit().await.map_err(AppError::from)?;
        Ok(Fenced::Applied)
    }

    async fn settle_job(
        &self,
        id: JobId,
        fencing_token: i64,
        set: Settlement,
    ) -> Result<Fenced, AppError> {
        if set.to == JobState::FailedRetryable && set.not_before.is_none() {
            return Err(AppError::validation(
                "a retryable failure must say when to retry; settling without a \
                 backoff instant would requeue the job instantly, forever",
            ));
        }
        self.fenced_transition(
            id,
            fencing_token,
            set.to,
            set.not_before,
            set.error_class,
            set.error,
            set.result,
            &set.actor,
            false,
        )
        .await
    }

    async fn request_cancel(&self, id: JobId, actor: &str) -> Result<JobState, AppError> {
        let now = Timestamp::now();
        let mut tx = self.write_tx().await?;

        let row = sqlx::query("SELECT state, cancel_requested, kind FROM job WHERE id = ?")
            .bind(id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("request_cancel: {e}")))?;
        let Some(row) = row else {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::not_found("job"));
        };
        let state_txt: String = row.try_get("state").map_err(AppError::from)?;
        let state = JobState::parse(&state_txt).ok_or_else(|| corrupt("state", &state_txt))?;
        let already: bool = row.try_get("cancel_requested").map_err(AppError::from)?;
        let kind_name: String = row.try_get("kind").map_err(AppError::from)?;

        if state.is_terminal() {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::InvalidTransition(
                "job",
                state.to_string(),
                "cancelled (the job is already terminal)".to_string(),
            ));
        }

        // A job nobody is running can be ended here. A job a worker holds
        // cannot: the flag is the whole story, and the worker performs the
        // edge at its next step boundary.
        let ends_now = matches!(
            state,
            JobState::Queued | JobState::AwaitingApproval | JobState::FailedRetryable
        );

        let new_state = if ends_now {
            let result = sqlx::query(
                "UPDATE job SET state = 'cancelled', not_before = NULL, updated_at = ? \
                 WHERE id = ? AND state = ?",
            )
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .bind(state.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("request_cancel: {e}")))?;
            if result.rows_affected() != 1 {
                tx.rollback().await.map_err(AppError::from)?;
                return Err(AppError::Conflict("job", 0));
            }
            JobState::Cancelled
        } else {
            sqlx::query("UPDATE job SET cancel_requested = 1, updated_at = ? WHERE id = ?")
                .bind(now.as_secs())
                .bind(id.as_uuid())
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::Storage(format!("request_cancel (flag): {e}")))?;
            state
        };

        // The first request is the decision; a repeat against the same
        // running job is a user pressing the button again, and two audit
        // rows would read as two decisions.
        if !already || ends_now {
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: actor.to_string(),
                    kind: JOB_TRANSITION,
                    target: Some(job_target(id, &kind_name)),
                    payload: serde_json::json!({
                        "job_id": id.to_string(),
                        "from": state.as_str(),
                        "to": new_state.as_str(),
                        "cancel_requested": true,
                        "honored_now": ends_now,
                    }),
                    policy_decision: None,
                },
            )
            .await?;
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(new_state)
    }

    async fn operator_transition(
        &self,
        id: JobId,
        to: JobState,
        actor: &str,
    ) -> Result<Job, AppError> {
        let now = Timestamp::now();
        let mut tx = self.write_tx().await?;

        let Some(guard) = Self::guard(&mut tx, id).await? else {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::not_found("job"));
        };
        if guard.state.holds_lease() {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::InvalidTransition(
                "job",
                guard.state.to_string(),
                format!(
                    "{to} (a worker holds this job; `sovereign job cancel` is the \
                     way to stop it)"
                ),
            ));
        }
        if !guard.state.can_transition_to(to) {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::InvalidTransition(
                "job",
                guard.state.to_string(),
                to.to_string(),
            ));
        }
        if to == JobState::Queued {
            // Resuming a cancelled job would run work a human explicitly
            // stopped. The flag is the evidence that they did.
            let cancelled: bool =
                sqlx::query("SELECT cancel_requested FROM job WHERE id = ?")
                    .bind(id.as_uuid())
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(AppError::from)?
                    .try_get("cancel_requested")
                    .map_err(AppError::from)?;
            if cancelled {
                tx.rollback().await.map_err(AppError::from)?;
                return Err(AppError::validation(
                    "this job was cancelled; resuming it would run work an operator \
                     stopped. Submit a new job instead",
                ));
            }
        }

        let result = sqlx::query(
            "UPDATE job SET state = ?, not_before = CASE WHEN ? = 'queued' THEN NULL \
             ELSE not_before END, updated_at = ? WHERE id = ? AND state = ?",
        )
        .bind(to.as_str())
        .bind(to.as_str())
        .bind(now.as_secs())
        .bind(id.as_uuid())
        .bind(guard.state.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("operator_transition: {e}")))?;
        if result.rows_affected() != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::Conflict("job", 0));
        }

        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: actor.to_string(),
                kind: JOB_TRANSITION,
                target: Some(job_target(id, &guard.kind)),
                payload: serde_json::json!({
                    "job_id": id.to_string(),
                    "from": guard.state.as_str(),
                    "to": to.as_str(),
                    "operator": true,
                }),
                policy_decision: Some(serde_json::json!({"allow": true})),
            },
        )
        .await?;
        tx.commit().await.map_err(AppError::from)?;

        self.get_job(id)
            .await?
            .ok_or_else(|| AppError::not_found("job"))
    }

    async fn reclaim_expired_leases(&self, now: Timestamp) -> Result<Vec<JobId>, AppError> {
        let mut tx = self.write_tx().await?;
        let rows = sqlx::query(
            "SELECT id, attempt, max_attempts, kind, created_by FROM job \
             WHERE state IN ('running', 'inspecting') AND lease_expires_at <= ?",
        )
        .bind(now.as_secs())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("reclaim_expired_leases: {e}")))?;

        let mut reclaimed = Vec::with_capacity(rows.len());
        for row in rows {
            let id: JobId = row.try_get("id").map_err(AppError::from)?;
            let attempt: i64 = row.try_get("attempt").map_err(AppError::from)?;
            let max_attempts: i64 = row.try_get("max_attempts").map_err(AppError::from)?;
            let kind_name: String = row.try_get("kind").map_err(AppError::from)?;
            let created_by: String = row.try_get("created_by").map_err(AppError::from)?;

            // Exhausted budget cannot be requeued by a crash. The attempts
            // were counted at claim time precisely so that dying is not a
            // way to get more of them.
            let exhausted = attempt >= max_attempts;
            let to = if exhausted {
                JobState::FailedPermanent
            } else {
                JobState::FailedRetryable
            };
            let not_before = if exhausted {
                None
            } else {
                Some(now + Timestamp(backoff_secs(
                    RECLAIM_BACKOFF_BASE_SECS,
                    RECLAIM_BACKOFF_MAX_SECS,
                    attempt,
                )))
            };

            let result = sqlx::query(
                "UPDATE job SET state = ?, not_before = ?, lease_owner = NULL, \
                 lease_expires_at = NULL, fencing_token = fencing_token + 1, \
                 error_class = ?, error = ?, updated_at = ? \
                 WHERE id = ? AND state IN ('running', 'inspecting') \
                   AND lease_expires_at <= ?",
            )
            .bind(to.as_str())
            .bind(not_before.map(|t| t.as_secs()))
            .bind(if exhausted {
                ErrorClass::Permanent.as_str()
            } else {
                ErrorClass::Retryable.as_str()
            })
            .bind(if exhausted {
                "attempt budget exhausted after a worker's lease expired".to_string()
            } else {
                "worker's lease expired; the job was requeued".to_string()
            })
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .bind(now.as_secs())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("reclaim_expired_leases (update): {e}")))?;
            if result.rows_affected() != 1 {
                // The worker renewed in the meantime. Nothing to do, and
                // nothing to audit: nobody lost the job.
                continue;
            }

            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: "sweeper".to_string(),
                    kind: JOB_TRANSITION,
                    target: Some(job_target(id, &kind_name)),
                    payload: serde_json::json!({
                        "job_id": id.to_string(),
                        "from": "running",
                        "to": to.as_str(),
                        "reason": "lease_expired",
                        "attempt": attempt,
                        "created_by": created_by,
                    }),
                    policy_decision: None,
                },
            )
            .await?;
            reclaimed.push(id);
        }

        tx.commit().await.map_err(AppError::from)?;
        Ok(reclaimed)
    }

    async fn expire_deadlines(&self, now: Timestamp) -> Result<Vec<JobId>, AppError> {
        let mut tx = self.write_tx().await?;
        // `timed_out` and `inspecting` are excluded: the first is already
        // timed out, the second is a worker actively finding out.
        let rows = sqlx::query(
            "SELECT id, state, attempt, kind, created_by FROM job \
             WHERE deadline IS NOT NULL AND deadline <= ? \
               AND state IN ('queued', 'awaiting_approval', 'failed_retryable', \
                             'running', 'needs_operator')",
        )
        .bind(now.as_secs())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("expire_deadlines: {e}")))?;

        let mut expired = Vec::with_capacity(rows.len());
        for row in rows {
            let id: JobId = row.try_get("id").map_err(AppError::from)?;
            let state_txt: String = row.try_get("state").map_err(AppError::from)?;
            let from = JobState::parse(&state_txt).ok_or_else(|| corrupt("state", &state_txt))?;
            let attempt: i64 = row.try_get("attempt").map_err(AppError::from)?;
            let kind_name: String = row.try_get("kind").map_err(AppError::from)?;
            let created_by: String = row.try_get("created_by").map_err(AppError::from)?;

            // The honest split: work that never started has no unknown
            // effect, so it is cancelled. Work that started may have done
            // something, so it goes to the inspect path as `timed_out`.
            let to = if attempt == 0 {
                JobState::Cancelled
            } else {
                JobState::TimedOut
            };
            if !from.can_transition_to(to) {
                continue;
            }
            let was_leased = from.holds_lease();

            let result = sqlx::query(
                "UPDATE job SET state = ?, not_before = NULL, lease_owner = NULL, \
                 lease_expires_at = NULL, \
                 fencing_token = fencing_token + CASE WHEN ? THEN 1 ELSE 0 END, \
                 updated_at = ? \
                 WHERE id = ? AND state = ? AND deadline <= ?",
            )
            .bind(to.as_str())
            .bind(was_leased)
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .bind(from.as_str())
            .bind(now.as_secs())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("expire_deadlines (update): {e}")))?;
            if result.rows_affected() != 1 {
                continue;
            }

            if is_evidence(&created_by, to) {
                append_audit(
                    &mut tx,
                    AuditEvent {
                        id: None,
                        ts: now,
                        actor: "sweeper".to_string(),
                        kind: JOB_TRANSITION,
                        target: Some(job_target(id, &kind_name)),
                        payload: serde_json::json!({
                            "job_id": id.to_string(),
                            "from": from.as_str(),
                            "to": to.as_str(),
                            "reason": "deadline_passed",
                            "attempt": attempt,
                        }),
                        policy_decision: None,
                    },
                )
                .await?;
            }
            expired.push(id);
        }

        tx.commit().await.map_err(AppError::from)?;
        Ok(expired)
    }

    async fn rearm_retryables(&self, now: Timestamp) -> Result<Vec<JobId>, AppError> {
        let mut tx = self.write_tx().await?;
        let rows = sqlx::query(
            "SELECT id, attempt, max_attempts, cancel_requested, kind, created_by FROM job \
             WHERE state = 'failed_retryable' AND not_before <= ?",
        )
        .bind(now.as_secs())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("rearm_retryables: {e}")))?;

        let mut rearmed = Vec::with_capacity(rows.len());
        for row in rows {
            let id: JobId = row.try_get("id").map_err(AppError::from)?;
            let attempt: i64 = row.try_get("attempt").map_err(AppError::from)?;
            let max_attempts: i64 = row.try_get("max_attempts").map_err(AppError::from)?;
            let cancel_requested: bool = row.try_get("cancel_requested").map_err(AppError::from)?;
            let kind_name: String = row.try_get("kind").map_err(AppError::from)?;
            let created_by: String = row.try_get("created_by").map_err(AppError::from)?;

            // One decision, three answers: cancelled, out of budget, or run
            // again. Splitting this across two loops is how a job ends up
            // both cancelled and retried.
            let to = if cancel_requested {
                JobState::Cancelled
            } else if attempt >= max_attempts {
                JobState::FailedPermanent
            } else {
                JobState::Queued
            };

            let result = sqlx::query(
                "UPDATE job SET state = ?, not_before = NULL, updated_at = ? \
                 WHERE id = ? AND state = 'failed_retryable' AND not_before <= ?",
            )
            .bind(to.as_str())
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .bind(now.as_secs())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("rearm_retryables (update): {e}")))?;
            if result.rows_affected() != 1 {
                continue;
            }

            if is_evidence(&created_by, to) {
                append_audit(
                    &mut tx,
                    AuditEvent {
                        id: None,
                        ts: now,
                        actor: "sweeper".to_string(),
                        kind: JOB_TRANSITION,
                        target: Some(job_target(id, &kind_name)),
                        payload: serde_json::json!({
                            "job_id": id.to_string(),
                            "from": "failed_retryable",
                            "to": to.as_str(),
                            "attempt": attempt,
                            "max_attempts": max_attempts,
                        }),
                        policy_decision: None,
                    },
                )
                .await?;
            }
            rearmed.push(id);
        }

        tx.commit().await.map_err(AppError::from)?;
        Ok(rearmed)
    }

    async fn ensure_schedule(&self, new: NewSchedule) -> Result<Schedule, AppError> {
        let now = Timestamp::now();
        let mut tx = self.write_tx().await?;

        // Identity is (kind, cron_text), with `cron_text IS NULL` naming the
        // interval schedule of a kind. Done as a read then a write rather
        // than an upsert: `next_run_at` must survive a restart, and a
        // `DO UPDATE` that forgets which columns to leave alone is exactly
        // how a daemon would reschedule work it had already done.
        let existing: Option<ScheduleId> = if new.cron_text.is_some() {
            sqlx::query("SELECT id FROM schedule WHERE kind = ? AND cron_text = ?")
                .bind(&new.kind)
                .bind(new.cron_text.as_deref())
                .fetch_optional(&mut *tx)
                .await
                .map_err(AppError::from)?
                .and_then(|r| r.try_get("id").ok())
        } else {
            sqlx::query("SELECT id FROM schedule WHERE kind = ? AND cron_text IS NULL")
                .bind(&new.kind)
                .fetch_optional(&mut *tx)
                .await
                .map_err(AppError::from)?
                .and_then(|r| r.try_get("id").ok())
        };

        if let Some(id) = existing {
            // Definition only. `enabled` stays as the operator left it, and
            // the schedule clock keeps running.
            let result = sqlx::query(
                "UPDATE schedule SET params = ?, interval_secs = ?, catchup = ?, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(encode_json(&new.params)?)
            .bind(new.interval_secs)
            .bind(new.catchup.as_str())
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("ensure_schedule (update): {e}")))?;
            if result.rows_affected() != 1 {
                tx.rollback().await.map_err(AppError::from)?;
                return Err(AppError::internal(format!(
                    "schedule {id} vanished between read and update"
                )));
            }
            tx.commit().await.map_err(AppError::from)?;
            return self
                .get_schedule(id)
                .await?
                .ok_or_else(|| AppError::not_found("schedule"));
        }

        let id = ScheduleId::generate();
        let next_run_at = match new.next_run_at {
            Some(t) => t,
            None => now + Timestamp(new.interval_secs.unwrap_or(1).max(1)),
        };
        sqlx::query(
            "INSERT INTO schedule (id, kind, params, cron_text, interval_secs, enabled, \
             next_run_at, catchup, created_by, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.as_uuid())
        .bind(&new.kind)
        .bind(encode_json(&new.params)?)
        .bind(&new.cron_text)
        .bind(new.interval_secs)
        .bind(new.enabled)
        .bind(if new.interval_secs.is_none() && new.cron_text.is_none() {
            None
        } else {
            Some(next_run_at.as_secs())
        })
        .bind(new.catchup.as_str())
        .bind(&new.created_by)
        .bind(now.as_secs())
        .bind(now.as_secs())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("ensure_schedule (insert): {e}")))?;

        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: new.created_by.clone(),
                kind: SCHEDULE_CHANGE,
                target: Some(format!("schedule:{id}:{}", new.kind)),
                payload: serde_json::json!({
                    "schedule_id": id.to_string(),
                    "kind": new.kind,
                    "interval_secs": new.interval_secs,
                    "cron_text": new.cron_text,
                    "catchup": new.catchup.as_str(),
                    "next_run_at": next_run_at.as_secs(),
                    "created": true,
                }),
                policy_decision: None,
            },
        )
        .await?;
        tx.commit().await.map_err(AppError::from)?;

        self.get_schedule(id)
            .await?
            .ok_or_else(|| AppError::not_found("schedule"))
    }

    async fn list_schedules(&self) -> Result<Vec<Schedule>, AppError> {
        let rows = sqlx::query(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedule ORDER BY kind, created_at"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("list_schedules: {e}")))?;
        rows.iter().map(schedule_from_row).collect()
    }

    async fn due_schedules(&self, now: Timestamp, limit: i64) -> Result<Vec<Schedule>, AppError> {
        // `interval_secs IS NOT NULL` is not redundancy: a cron-only
        // schedule has a `next_run_at` (the CHECK says it must) but nothing
        // here can compute the slot after it, so listing it would make it
        // due on every tick forever and push a real schedule out of the
        // bounded batch.
        let rows = sqlx::query(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedule \
             WHERE enabled = 1 AND interval_secs IS NOT NULL \
               AND next_run_at IS NOT NULL AND next_run_at <= ? \
             ORDER BY next_run_at ASC, id LIMIT ?"
        ))
        .bind(now.as_secs())
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("due_schedules: {e}")))?;
        rows.iter().map(schedule_from_row).collect()
    }

    async fn advance_schedule(
        &self,
        id: ScheduleId,
        slot: Timestamp,
        next: Timestamp,
        now: Timestamp,
    ) -> Result<bool, AppError> {
        if next <= slot {
            return Err(AppError::validation(format!(
                "schedule {id} cannot advance to {next}: the next slot must be after \
                 the one being replaced ({slot}), or the tick would re-fire forever"
            )));
        }
        let result = sqlx::query(
            "UPDATE schedule SET next_run_at = ?, last_run_at = ?, updated_at = ? \
             WHERE id = ? AND next_run_at = ?",
        )
        .bind(next.as_secs())
        .bind(slot.as_secs())
        .bind(now.as_secs())
        .bind(id.as_uuid())
        .bind(slot.as_secs())
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("advance_schedule: {e}")))?;
        Ok(result.rows_affected() == 1)
    }

    async fn set_schedule_enabled(
        &self,
        id: ScheduleId,
        enabled: bool,
        actor: &str,
    ) -> Result<Schedule, AppError> {
        let now = Timestamp::now();
        let mut tx = self.write_tx().await?;
        let result = sqlx::query("UPDATE schedule SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("set_schedule_enabled: {e}")))?;
        if result.rows_affected() != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::not_found("schedule"));
        }
        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: actor.to_string(),
                kind: SCHEDULE_CHANGE,
                target: Some(format!("schedule:{id}")),
                payload: serde_json::json!({
                    "schedule_id": id.to_string(),
                    "enabled": enabled,
                }),
                policy_decision: Some(serde_json::json!({"allow": true})),
            },
        )
        .await?;
        tx.commit().await.map_err(AppError::from)?;

        self.get_schedule(id)
            .await?
            .ok_or_else(|| AppError::not_found("schedule"))
    }

    async fn enqueue_command(&self, cmd: AgentCommand) -> Result<AgentCommand, AppError> {
        validate_command_step_key(&cmd.step_key)
            .map_err(|reason| AppError::validation(reason))?;
        let expected_id = if cmd.step_key == sovereign_core::domain::LEGACY_COMMAND_STEP_KEY {
            derive_command_id(cmd.job_id, cmd.fencing_token)
        } else {
            derive_step_command_id(cmd.job_id, cmd.fencing_token, &cmd.step_key)
        };
        if cmd.id != expected_id {
            return Err(AppError::validation(
                "agent command id does not match its job fence and step_key",
            ));
        }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        sqlx::query(
            "INSERT INTO agent_command (id, server_id, job_id, fencing_token, step_key, kind, params_json, state, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?) \
             ON CONFLICT (job_id, fencing_token, step_key) DO NOTHING",
        )
        .bind(cmd.id)
        .bind(cmd.server_id.as_uuid())
        .bind(cmd.job_id.as_uuid())
        .bind(cmd.fencing_token)
        .bind(&cmd.step_key)
        .bind(&cmd.kind)
        .bind(&cmd.params_json)
        .bind(cmd.created_at.as_secs())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("enqueue_command insert: {e}")))?;

        let row = sqlx::query(
            "SELECT id, server_id, job_id, fencing_token, step_key, kind, params_json, state, created_at, dispatched_at, acked_at, error_class, error, result_json \
             FROM agent_command WHERE job_id = ? AND fencing_token = ? AND step_key = ?",
        )
        .bind(cmd.job_id.as_uuid())
        .bind(cmd.fencing_token)
        .bind(&cmd.step_key)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("enqueue_command fetch: {e}")))?;

        tx.commit().await.map_err(AppError::from)?;
        let persisted = agent_command_from_row(&row)?;
        if persisted.id != cmd.id
            || persisted.server_id != cmd.server_id
            || persisted.job_id != cmd.job_id
            || persisted.fencing_token != cmd.fencing_token
            || persisted.step_key != cmd.step_key
            || persisted.kind != cmd.kind
            || persisted.params_json != cmd.params_json
        {
            return Err(AppError::Conflict("agent command immutable content", 0));
        }
        Ok(persisted)
    }

    async fn pending_commands(
        &self,
        server_id: ServerId,
        limit: i64,
        now: Timestamp,
    ) -> Result<Vec<AgentCommand>, AppError> {
        let rows = sqlx::query(
            "SELECT id, server_id, job_id, fencing_token, step_key, kind, params_json, state, created_at, dispatched_at, acked_at, error_class, error, result_json \
             FROM agent_command \
             WHERE server_id = ? AND (state = 'pending' OR (state = 'dispatched' AND delivery_lease_until <= ?)) \
             ORDER BY created_at ASC \
             LIMIT ?",
        )
        .bind(server_id.as_uuid())
        .bind(now.as_secs())
        .bind(now.as_secs())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("pending_commands: {e}")))?;

        rows.iter().map(agent_command_from_row).collect()
    }

    async fn claim_agent_commands(
        &self,
        server_id: ServerId,
        instance_id: uuid::Uuid,
        instance_epoch: i64,
        limit: i64,
        now: Timestamp,
        delivery_lease_secs: i64,
    ) -> Result<Option<Vec<AgentCommand>>, AppError> {
        if instance_id.is_nil() || instance_epoch <= 0 || !(1..=64).contains(&limit) || !(5..=300).contains(&delivery_lease_secs) {
            return Err(AppError::validation("invalid agent session identity, command limit, or delivery lease"));
        }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        // Take SQLite's write reservation before selecting due work. The
        // lease check and all command claims therefore serialize with a
        // successor session claim in the same database.
        let session = sqlx::query(
            "UPDATE server SET agent_instance_lease_until = agent_instance_lease_until \
             WHERE id = ? AND agent_instance_id = ? AND agent_instance_epoch = ? \
               AND agent_instance_lease_until > ? AND status = 'healthy'",
        )
        .bind(server_id.as_uuid())
        .bind(instance_id.to_string())
        .bind(instance_epoch)
        .bind(now.as_secs())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("claim_agent_commands session fence: {e}")))?
        .rows_affected();
        if session != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }

        // A valid agent session is not sufficient to authorize delivery: the
        // command must also belong to the job's *current* execution fence.
        // Otherwise a command left pending by a crashed/reclaimed job attempt
        // could still perform an external effect even though its eventual ack
        // would be rejected as stale. The selection and per-row claim both
        // re-check this predicate inside the same write transaction.
        let rows = sqlx::query(
            "SELECT c.id FROM agent_command c \
             WHERE c.server_id = ? \
               AND (c.state = 'pending' OR (c.state = 'dispatched' AND c.delivery_lease_until <= ?)) \
               AND EXISTS (SELECT 1 FROM job j WHERE j.id = c.job_id \
                 AND j.fencing_token = c.fencing_token AND j.state IN ('running','inspecting') \
                 AND j.lease_expires_at > ?) \
             ORDER BY c.created_at ASC LIMIT ?",
        )
        .bind(server_id.as_uuid())
        .bind(now.as_secs())
        .bind(now.as_secs())
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("claim_agent_commands select: {e}")))?;

        let lease_until = now.as_secs().saturating_add(delivery_lease_secs);
        let mut claimed = Vec::with_capacity(rows.len());
        for row in rows {
            let id: uuid::Uuid = row.try_get("id").map_err(|e| AppError::Storage(format!("claim_agent_commands id: {e}")))?;
            let changed = sqlx::query(
                "UPDATE agent_command SET state = 'dispatched', dispatched_at = COALESCE(dispatched_at, ?), \
                    delivery_lease_until = ?, delivery_count = delivery_count + 1 \
                 WHERE id = ? AND server_id = ? AND (state = 'pending' OR (state = 'dispatched' AND delivery_lease_until <= ?)) \
                   AND EXISTS (SELECT 1 FROM job j WHERE j.id = agent_command.job_id \
                     AND j.fencing_token = agent_command.fencing_token AND j.state IN ('running','inspecting') \
                     AND j.lease_expires_at > ?) \
                   AND EXISTS (SELECT 1 FROM server WHERE id = ? AND agent_instance_id = ? \
                     AND agent_instance_epoch = ? AND agent_instance_lease_until > ? AND status = 'healthy')",
            )
            .bind(now.as_secs())
            .bind(lease_until)
            .bind(id)
            .bind(server_id.as_uuid())
            .bind(now.as_secs())
            .bind(now.as_secs())
            .bind(server_id.as_uuid())
            .bind(instance_id.to_string())
            .bind(instance_epoch)
            .bind(now.as_secs())
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("claim_agent_commands update: {e}")))?
            .rows_affected();
            if changed == 1 {
                let claimed_row = sqlx::query(
                    "SELECT id, server_id, job_id, fencing_token, step_key, kind, params_json, state, created_at, dispatched_at, acked_at, error_class, error, result_json \
                     FROM agent_command WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| AppError::Storage(format!("claim_agent_commands readback: {e}")))?;
                claimed.push(agent_command_from_row(&claimed_row)?);
            }
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Some(claimed))
    }

    async fn mark_dispatched(&self, id: uuid::Uuid, at: Timestamp, lease_secs: i64) -> Result<bool, AppError> {
        if !(5..=300).contains(&lease_secs) {
            return Err(AppError::validation("command delivery lease must be between 5 and 300 seconds"));
        }
        let lease_until = at.as_secs().saturating_add(lease_secs);
        let res = sqlx::query(
            "UPDATE agent_command \
             SET state = 'dispatched', dispatched_at = COALESCE(dispatched_at, ?), \
                 delivery_lease_until = ?, delivery_count = delivery_count + 1 \
             WHERE id = ? AND (state = 'pending' OR (state = 'dispatched' AND delivery_lease_until <= ?))",
        )
        .bind(at.as_secs())
        .bind(lease_until)
        .bind(id)
        .bind(at.as_secs())
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("mark_dispatched: {e}")))?;

        Ok(res.rows_affected() > 0)
    }

    async fn record_ack(
        &self,
        id: uuid::Uuid,
        server_id: ServerId,
        ack: CommandAck,
        at: Timestamp,
    ) -> Result<Fenced, AppError> {
        if !matches!(ack.state, AgentCommandState::Acked | AgentCommandState::Failed) {
            return Err(AppError::validation("agent acknowledgement state must be terminal (acked or failed)"));
        }
        match ack.state {
            AgentCommandState::Acked if ack.error_class.is_some() || ack.error.is_some() => {
                return Err(AppError::validation("successful acknowledgement cannot contain an error"));
            }
            AgentCommandState::Failed if ack.error_class.is_none() => {
                return Err(AppError::validation("failed acknowledgement requires an error_class"));
            }
            _ => {}
        }
        if ack.error.as_ref().is_some_and(|e| e.len() > 2000) {
            return Err(AppError::validation("agent acknowledgement error exceeds 2000 bytes"));
        }
        if ack.error_class == Some(ErrorClass::Compensatable) {
            return Err(AppError::validation("agent acknowledgement error_class is not supported by the command schema"));
        }
        let result_json = ack.result.as_ref().map(|value| value.to_string());
        if result_json.as_ref().is_some_and(|value| value.len() > 1024 * 1024) {
            return Err(AppError::validation("agent acknowledgement result exceeds 1 MiB"));
        }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;

        let cmd_row = sqlx::query("SELECT job_id, fencing_token, server_id FROM agent_command WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("record_ack fetch cmd: {e}")))?;

        let Some(cmd_row) = cmd_row else {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        };

        let cmd_server_id: uuid::Uuid = cmd_row.try_get("server_id").map_err(|e| AppError::Storage(e.to_string()))?;
        if cmd_server_id != server_id.as_uuid() {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        }

        let cmd_fence: i64 = cmd_row.try_get("fencing_token").map_err(|e| AppError::Storage(e.to_string()))?;
        let job_id: JobId = cmd_row.try_get("job_id").map_err(|e| AppError::Storage(e.to_string()))?;

        if cmd_fence != ack.fencing_token {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }

        let job_row = sqlx::query("SELECT fencing_token FROM job WHERE id = ?")
            .bind(job_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("record_ack fetch job: {e}")))?;

        let Some(job_row) = job_row else {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        };

        let current_job_fence: i64 = job_row.try_get("fencing_token").map_err(|e| AppError::Storage(e.to_string()))?;
        if current_job_fence != ack.fencing_token {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }

        let result_str = result_json;
        let res = sqlx::query(
            "UPDATE agent_command \
             SET state = ?, acked_at = ?, error_class = ?, error = ?, result_json = ?, delivery_lease_until = 0 \
             WHERE id = ? AND server_id = ? AND fencing_token = ? AND state = 'dispatched'",
        )
        .bind(ack.state.to_string())
        .bind(at.as_secs())
        .bind(ack.error_class.map(|c| c.as_str()))
        .bind(ack.error.as_deref())
        .bind(result_str.as_deref())
        .bind(id)
        .bind(server_id.as_uuid())
        .bind(ack.fencing_token)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("record_ack update: {e}")))?;

        if res.rows_affected() == 0 {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }

        tx.commit().await.map_err(AppError::from)?;
        Ok(Fenced::Applied)
    }

    async fn record_ack_for_instance(
        &self,
        id: uuid::Uuid,
        server_id: ServerId,
        instance_id: uuid::Uuid,
        instance_epoch: i64,
        ack: CommandAck,
        at: Timestamp,
    ) -> Result<Fenced, AppError> {
        if instance_id.is_nil() || instance_epoch <= 0 {
            return Ok(Fenced::Stale);
        }
        if !matches!(ack.state, AgentCommandState::Acked | AgentCommandState::Failed) {
            return Err(AppError::validation("agent acknowledgement state must be terminal (acked or failed)"));
        }
        match ack.state {
            AgentCommandState::Acked if ack.error_class.is_some() || ack.error.is_some() => return Err(AppError::validation("successful acknowledgement cannot contain an error")),
            AgentCommandState::Failed if ack.error_class.is_none() => return Err(AppError::validation("failed acknowledgement requires an error_class")),
            _ => {}
        }
        if ack.error.as_ref().is_some_and(|e| e.len() > 2000) {
            return Err(AppError::validation("agent acknowledgement error exceeds 2000 bytes"));
        }
        if ack.error_class == Some(ErrorClass::Compensatable) {
            return Err(AppError::validation("agent acknowledgement error_class is not supported by the command schema"));
        }
        let result_json = ack.result.as_ref().map(|value| value.to_string());
        if result_json.as_ref().is_some_and(|value| value.len() > 1024 * 1024) {
            return Err(AppError::validation("agent acknowledgement result exceeds 1 MiB"));
        }

        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        // Take SQLite's write reservation before checking the session. This
        // serializes acknowledgement settlement with a successor's lease
        // takeover; a stale reader cannot upgrade after a newer epoch commits.
        let session = sqlx::query(
            "UPDATE server SET agent_instance_lease_until = agent_instance_lease_until \
             WHERE id = ? AND agent_instance_id = ? AND agent_instance_epoch = ? \
               AND agent_instance_lease_until > ? \
               AND status IN ('healthy','unreachable','draining')",
        )
        .bind(server_id.as_uuid())
        .bind(instance_id.to_string())
        .bind(instance_epoch)
        .bind(at.as_secs())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("record_ack_for_instance session fence: {e}")))?
        .rows_affected();
        if session != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }

        let cmd_row = sqlx::query("SELECT job_id, fencing_token, server_id FROM agent_command WHERE id = ?")
            .bind(id).fetch_optional(&mut *tx).await
            .map_err(|e| AppError::Storage(format!("record_ack_for_instance fetch command: {e}")))?;
        let Some(cmd_row) = cmd_row else {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        };
        let command_server: uuid::Uuid = cmd_row.try_get("server_id").map_err(|e| AppError::Storage(e.to_string()))?;
        if command_server != server_id.as_uuid() {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        }
        let command_fence: i64 = cmd_row.try_get("fencing_token").map_err(|e| AppError::Storage(e.to_string()))?;
        let job_id: JobId = cmd_row.try_get("job_id").map_err(|e| AppError::Storage(e.to_string()))?;
        if command_fence != ack.fencing_token {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        let job_fence: Option<i64> = sqlx::query_scalar("SELECT fencing_token FROM job WHERE id = ?")
            .bind(job_id.as_uuid()).fetch_optional(&mut *tx).await
            .map_err(|e| AppError::Storage(format!("record_ack_for_instance fetch job fence: {e}")))?;
        if job_fence != Some(ack.fencing_token) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        let changed = sqlx::query(
            "UPDATE agent_command SET state = ?, acked_at = ?, error_class = ?, error = ?, result_json = ?, delivery_lease_until = 0 \
             WHERE id = ? AND server_id = ? AND fencing_token = ? AND state = 'dispatched' \
               AND EXISTS (SELECT 1 FROM server WHERE id = ? AND agent_instance_id = ? \
                 AND agent_instance_epoch = ? AND agent_instance_lease_until > ? \
                 AND status IN ('healthy','unreachable','draining'))",
        )
        .bind(ack.state.to_string())
        .bind(at.as_secs())
        .bind(ack.error_class.map(|c| c.as_str()))
        .bind(ack.error.as_deref())
        .bind(result_json.as_deref())
        .bind(id)
        .bind(server_id.as_uuid())
        .bind(ack.fencing_token)
        .bind(server_id.as_uuid())
        .bind(instance_id.to_string())
        .bind(instance_epoch)
        .bind(at.as_secs())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("record_ack_for_instance update: {e}")))?
        .rows_affected();
        if changed != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Fenced::Applied)
    }

    async fn get_command(&self, id: uuid::Uuid) -> Result<Option<AgentCommand>, AppError> {
        let row = sqlx::query(
            "SELECT id, server_id, job_id, fencing_token, step_key, kind, params_json, state, created_at, dispatched_at, acked_at, error_class, error, result_json \
             FROM agent_command WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("get_command: {e}")))?;

        row.as_ref().map(agent_command_from_row).transpose()
    }

    async fn get_executable_command_for_instance(
        &self,
        id: uuid::Uuid,
        server_id: ServerId,
        instance_id: uuid::Uuid,
        instance_epoch: i64,
        at: Timestamp,
    ) -> Result<Option<AgentCommand>, AppError> {
        if instance_id.is_nil() || instance_epoch <= 0 {
            return Ok(None);
        }
        // One SQLite statement is the execution-authorization linearization
        // point. It binds the exact server session epoch, command delivery
        // state, current job fence, active job state, and unexpired job lease.
        // A stale agent cannot turn an administrative command read into an
        // authorization to run an external effect.
        let row = sqlx::query(
            "SELECT c.id, c.server_id, c.job_id, c.fencing_token, c.step_key, c.kind, c.params_json, c.state, c.created_at, c.dispatched_at, c.acked_at, c.error_class, c.error, c.result_json \
             FROM agent_command c \
             JOIN job j ON j.id = c.job_id \
             JOIN server s ON s.id = c.server_id \
             WHERE c.id = ? AND c.server_id = ? AND c.state = 'dispatched' \
               AND c.fencing_token = j.fencing_token \
               AND j.state IN ('running','inspecting') AND j.lease_expires_at > ? \
               AND s.agent_instance_id = ? AND s.agent_instance_epoch = ? \
               AND s.agent_instance_lease_until > ? AND s.status = 'healthy'",
        )
        .bind(id)
        .bind(server_id.as_uuid())
        .bind(at.as_secs())
        .bind(instance_id.to_string())
        .bind(instance_epoch)
        .bind(at.as_secs())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("get_executable_command_for_instance: {e}")))?;
        row.as_ref().map(agent_command_from_row).transpose()
    }

    async fn has_dispatched_commands(&self, server_id: ServerId) -> Result<bool, AppError> {
        let row = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM agent_command WHERE server_id = ? AND state = 'dispatched')",
        )
        .bind(server_id.as_uuid())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("has_dispatched_commands: {e}")))?;
        Ok(row != 0)
    }

    async fn expire_commands(&self, server_id: ServerId) -> Result<u64, AppError> {
        // Only undispatched work is expired. A command already dispatched to
        // an agent may have crossed the side-effect boundary and must remain
        // ackable/inspectable; treating it as safely cancelled would be false.
        let res = sqlx::query(
            "UPDATE agent_command SET state = 'expired' WHERE server_id = ? AND state = 'pending'",
        )
        .bind(server_id.as_uuid())
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("expire_commands: {e}")))?;

        Ok(res.rows_affected())
    }
}

impl SqliteState {
    /// The one-statement acquire both `claim_job` and `claim_inspection`
    /// share.
    ///
    /// Kept as a single statement on purpose:
    ///   * `state IN (from)` means nothing else may be taken;
    ///   * `not_before` elapsed (NULL sorts first in SQLite, so an
    ///     immediate job outranks a scheduled one, which is the priority we
    ///     want);
    ///   * no live job on the same `target_scope` — invariant I3, decided by
    ///     the predicate rather than negotiated between workers;
    ///   * `fencing_token + 1` (and `attempt + delta`) computed in the CTE,
    ///     so the row that comes back is provably the one this caller now
    ///     owns.
    ///
    /// The scope test ignores the lease *expiry*: a stale lease still
    /// occupies its scope until `reclaim_expired_leases` frees it, and that
    /// is the only way both halves stay true at once — `uq_job_live_scope`
    /// cannot be violated by an acquire, and a dead worker's job cannot run
    /// in parallel with its own replacement. The engine sweeps before it
    /// claims, so "wait for the sweeper" is a one-tick wait, not a stall.
    ///
    /// `from`/`to` are assembled into the SQL from `JobState::as_str`, never
    /// from caller text: that is legal only because the set is closed, and
    /// it is the one place in this crate where a state name reaches a query
    /// unbound.
    async fn acquire(
        &self,
        owner: &str,
        lease_secs: i64,
        now: Timestamp,
        from: &[JobState],
        to: JobState,
        bump_attempt: bool,
    ) -> Result<Option<Claim>, AppError> {
        if lease_secs < 1 {
            return Err(AppError::validation(
                "a lease must last at least one second; a zero-length lease \
                 hands the job to nobody",
            ));
        }
        if !to.holds_lease() {
            return Err(AppError::internal(format!(
                "acquire target {to} has no lease, so it cannot be an acquire \
                 target at all; this is a bug in the engine's state table"
            )));
        }
        let expires = now + Timestamp(lease_secs);
        let from_list = from
            .iter()
            .map(|s| format!("'{}'", s.as_str()))
            .collect::<Vec<_>>()
            .join(", ");

        let mut tx = self.write_tx().await?;
        let sql = format!(
            "WITH pick AS ( \
               SELECT id, fencing_token + 1 AS fence \
               FROM job \
               WHERE state IN ({from_list}) \
                 AND (not_before IS NULL OR not_before <= ?) \
                 AND (target_scope IS NULL OR NOT EXISTS ( \
                       SELECT 1 FROM job AS live \
                       WHERE live.target_scope = job.target_scope \
                         AND live.state IN ('running', 'inspecting'))) \
               ORDER BY not_before ASC, created_at ASC, id ASC \
               LIMIT 1 \
             ) \
             UPDATE job SET \
               state = '{to}', \
               lease_owner = ?, \
               lease_expires_at = ?, \
               fencing_token = (SELECT fence FROM pick), \
               attempt = attempt + ?, \
               updated_at = ? \
             FROM pick WHERE job.id = (SELECT id FROM pick) \
             RETURNING job.id, job.kind, job.target_scope, job.idempotency_key, job.state, \
               job.attempt, job.max_attempts, job.not_before, job.deadline, job.lease_owner, \
               job.lease_expires_at, job.fencing_token, job.cancel_requested, \
               job.checkpoint_json, job.result_json, job.error_class, job.error, \
               job.audit_correlation_id, job.created_by, job.created_at, job.updated_at",
            to = to.as_str()
        );

        let row = sqlx::query(&sql)
            .bind(now.as_secs())
            .bind(owner)
            .bind(expires.as_secs())
            .bind(bump_attempt as i64)
            .bind(now.as_secs())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Storage(format!("acquire job as {to}: {e}")))?;

        let Some(row) = row else {
            // Nothing was due. Roll the (empty) transaction back rather than
            // committing a no-op: holding a write lock while a caller decides
            // what to do next is how a stall spreads.
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        };

        let job = job_from_row(&row)?;
        let fencing_token = job.fencing_token;
        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: owner.to_string(),
                kind: JOB_CLAIM,
                target: Some(job_target(job.id, &job.kind)),
                payload: serde_json::json!({
                    "job_id": job.id.to_string(),
                    "acquired_as": to.as_str(),
                    "attempt": job.attempt,
                    "fencing_token": fencing_token,
                    "lease_expires_at": expires.as_secs(),
                }),
                policy_decision: None,
            },
        )
        .await?;
        tx.commit().await.map_err(AppError::from)?;

        Ok(Some(Claim {
            job,
            fencing_token,
            lease_expires_at: expires,
        }))
    }

    async fn get_schedule(&self, id: ScheduleId) -> Result<Option<Schedule>, AppError> {
        let row = sqlx::query(&format!("SELECT {SCHEDULE_COLUMNS} FROM schedule WHERE id = ?"))
            .bind(id.as_uuid())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("get_schedule: {e}")))?;
        row.map(|r| schedule_from_row(&r)).transpose()
    }

    /// The shared body of `advance` and `settle_job`: one fenced, FSM-checked
    /// state change.
    ///
    /// `keep_lease` is what separates them. `advance` is a worker moving
    /// within its own lease (`running -> inspecting`), so the lease stays.
    /// `settle_job` ends the attempt, so the lease goes — and with it the
    /// row's claim on its `target_scope`, which is what lets the next job
    /// for that app be claimed at all.
    #[allow(clippy::too_many_arguments)]
    async fn fenced_transition(
        &self,
        id: JobId,
        fencing_token: i64,
        to: JobState,
        not_before: Option<Timestamp>,
        error_class: Option<ErrorClass>,
        error: Option<String>,
        result_json: Option<serde_json::Value>,
        actor: &str,
        keep_lease: bool,
    ) -> Result<Fenced, AppError> {
        let now = Timestamp::now();
        let mut tx = self.write_tx().await?;

        let Some(guard) = Self::guard(&mut tx, id).await? else {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        };
        if guard.fencing_token != fencing_token {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }
        if !guard.state.holds_lease() {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        }
        if !guard.state.can_transition_to(to) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Absent);
        }
        if keep_lease && !to.holds_lease() {
            tx.rollback().await.map_err(AppError::from)?;
            return Err(AppError::validation(format!(
                "`advance` may not move a job to {to}: that state has no lease, and \
                 a worker that gives one up cannot take it back"
            )));
        }

        let clamped_error = clamp_error(error.clone());
        let result = sqlx::query(
            "UPDATE job SET state = ?, not_before = ?, error_class = ?, error = ?, \
             result_json = ?, lease_owner = CASE WHEN ? THEN lease_owner ELSE NULL END, \
             lease_expires_at = CASE WHEN ? THEN lease_expires_at ELSE NULL END, \
             updated_at = ? \
             WHERE id = ? AND fencing_token = ? AND state = ?",
        )
        .bind(to.as_str())
        .bind(not_before.map(|t| t.as_secs()))
        .bind(error_class.map(|c| c.as_str()))
        .bind(clamped_error.clone())
        .bind(encode_json(&result_json)?)
        .bind(keep_lease)
        .bind(keep_lease)
        .bind(now.as_secs())
        .bind(id.as_uuid())
        .bind(fencing_token)
        .bind(guard.state.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("settle job {id}: {e}")))?;

        if result.rows_affected() != 1 {
            // The row moved between the guard read and the write. Inside one
            // transaction with a single writer that means the fence or state
            // changed — which is exactly `Stale`.
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(Fenced::Stale);
        }

        if is_evidence(&guard.created_by, to) {
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: actor.to_string(),
                    kind: JOB_TRANSITION,
                    target: Some(job_target(id, &guard.kind)),
                    payload: serde_json::json!({
                        "job_id": id.to_string(),
                        "from": guard.state.as_str(),
                        "to": to.as_str(),
                        "fencing_token": fencing_token,
                        "error_class": error_class.map(|c| c.as_str()),
                        "error": clamped_error,
                        "not_before": not_before.map(|t| t.as_secs()),
                    }),
                    policy_decision: None,
                },
            )
            .await?;
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Fenced::Applied)
    }
}

fn agent_command_from_row(row: &SqliteRow) -> Result<AgentCommand, AppError> {
    let state_txt: String = row
        .try_get("state")
        .map_err(|e| AppError::Storage(format!("read agent_command.state: {e}")))?;
    let state = match state_txt.as_str() {
        "pending" => AgentCommandState::Pending,
        "dispatched" => AgentCommandState::Dispatched,
        "acked" => AgentCommandState::Acked,
        "failed" => AgentCommandState::Failed,
        "expired" => AgentCommandState::Expired,
        _ => return Err(corrupt("agent_command.state", &state_txt)),
    };

    let error_class_txt: Option<String> = row
        .try_get("error_class")
        .map_err(|e| AppError::Storage(format!("read agent_command.error_class: {e}")))?;
    let error_class = error_class_txt
        .as_deref()
        .map(|s| ErrorClass::parse(s).ok_or_else(|| corrupt("agent_command.error_class", s)))
        .transpose()?;

    Ok(AgentCommand {
        id: row
            .try_get("id")
            .map_err(|e| AppError::Storage(format!("read agent_command.id: {e}")))?,
        server_id: ServerId(
            row.try_get("server_id")
                .map_err(|e| AppError::Storage(format!("read agent_command.server_id: {e}")))?,
        ),
        job_id: row
            .try_get("job_id")
            .map_err(|e| AppError::Storage(format!("read agent_command.job_id: {e}")))?,
        fencing_token: row
            .try_get("fencing_token")
            .map_err(|e| AppError::Storage(format!("read agent_command.fencing_token: {e}")))?,
        step_key: row
            .try_get("step_key")
            .map_err(|e| AppError::Storage(format!("read agent_command.step_key: {e}")))?,
        kind: row
            .try_get("kind")
            .map_err(|e| AppError::Storage(format!("read agent_command.kind: {e}")))?,
        params_json: row
            .try_get("params_json")
            .map_err(|e| AppError::Storage(format!("read agent_command.params_json: {e}")))?,
        state,
        created_at: Timestamp(
            row.try_get("created_at")
                .map_err(|e| AppError::Storage(format!("read agent_command.created_at: {e}")))?,
        ),
        dispatched_at: ts_col(row, "dispatched_at")?,
        acked_at: ts_col(row, "acked_at")?,
        error_class,
        error: row
            .try_get("error")
            .map_err(|e| AppError::Storage(format!("read agent_command.error: {e}")))?,
        result_json: row
            .try_get("result_json")
            .map_err(|e| AppError::Storage(format!("read agent_command.result_json: {e}")))?,
    })
}
