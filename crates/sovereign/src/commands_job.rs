// `sovereign job` — the operator surface over the orchestrator's durable
// work (plan §8.3).
//
// The daemon *executes*; this command reads and steers what it is
// executing. It goes to the same `job` table through the same `JobPort`
// the engine uses, so there is no second source of truth: a job that shows
// as `needs_operator` here is `needs_operator` in the daemon's own view,
// and an `approve` written here is the same guarded transition the engine
// would have applied itself.
//
// Three shapes:
//
//   * read — `list`, `status`. Never write, so `--dry-run` runs them for
//     real.
//   * wait — `wait`. Polls the row until it settles; the durable record is
//     what makes this work across a daemon restart, which is the entire
//     point of §8.3's "durable async" trigger class.
//   * steer — `cancel`, `approve`, `resume`, `close`. Each is exactly one
//     FSM edge, validated by the port. The CLI never writes a `state`
//     column: an operator path that bypassed the state machine is how a
//     running job gets corrupted.

use std::sync::Arc;
use std::time::Duration;

use sovereign_core::domain::{Job, JobId, JobState, Timestamp};
use sovereign_core::error::AppError;
use sovereign_core::ports::JobPort;
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::{Cmd, JobCmd};
use crate::commands::Dispatch;
use crate::commands_deploy::default_db_path;
use crate::commands_deployment::{format_timestamp, human_age};
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// How long `wait` sleeps between reads of the row.
///
/// The row lives in the same file the daemon writes, so one read a second
/// is cheap; anything shorter turns a dozen waiting shells into a read
/// storm against a database that is already the serialization point.
const POLL_SECS: u64 = 1;

/// States in which the engine is not going to make further progress without
/// a human. `wait` stops here rather than burning its timeout: a parked job
/// is an answer, not a stall.
fn is_parked(state: JobState) -> bool {
    matches!(state, JobState::NeedsOperator | JobState::AwaitingApproval)
}

#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let sub = match cmd {
        Cmd::Job { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };

    let db_path = default_db_path();
    let store = match SqliteState::open(&db_path).await {
        Ok(s) => s,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!(
                    "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                    db_path.display()
                ),
            );
        }
    };
    let jobs = Arc::new(store) as Arc<dyn JobPort>;

    match sub {
        JobCmd::List { state, kind, limit } => {
            let state = match state.as_deref() {
                Some(raw) => match JobState::parse(raw) {
                    Some(s) => Some(s),
                    None => {
                        return err(
                            out,
                            AppExit::Usage,
                            &format!("unknown job state `{raw}`. Try: {}.", state_names()),
                        )
                    }
                },
                None => None,
            };
            list(&*jobs, state, kind.as_deref(), *limit, out).await
        }
        JobCmd::Status { id, verbose } => match parse_id(id) {
            Ok(id) => status(&*jobs, id, *verbose, out).await,
            Err(e) => err(out, AppExit::Usage, &e.to_string()),
        },
        JobCmd::Wait { id, timeout } => match parse_id(id) {
            Ok(id) => wait(&*jobs, id, *timeout, out).await,
            Err(e) => err(out, AppExit::Usage, &e.to_string()),
        },
        JobCmd::Cancel { id } => match parse_id(id) {
            Ok(id) => cancel(&*jobs, id, out).await,
            Err(e) => err(out, AppExit::Usage, &e.to_string()),
        },
        JobCmd::Approve { id } => match parse_id(id) {
            Ok(id) => operator_transition(&*jobs, id, JobState::Queued, "approve", out).await,
            Err(e) => err(out, AppExit::Usage, &e.to_string()),
        },
        JobCmd::Resume { id } => match parse_id(id) {
            Ok(id) => operator_transition(&*jobs, id, JobState::Queued, "resume", out).await,
            Err(e) => err(out, AppExit::Usage, &e.to_string()),
        },
        JobCmd::Close { id } => match parse_id(id) {
            Ok(id) => operator_transition(&*jobs, id, JobState::Closed, "close", out).await,
            Err(e) => err(out, AppExit::Usage, &e.to_string()),
        },
    }
}

fn parse_id(s: &str) -> Result<JobId, AppError> {
    s.parse::<JobId>()
        .map_err(|e| AppError::validation(format!("bad job id `{s}`: {e}")))
}

/// Every state name, for the "unknown state" hint. Built from the list so
/// it cannot go stale when a state is added.
fn state_names() -> String {
    sovereign_core::domain::JOB_STATES
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

async fn list(
    jobs: &dyn JobPort,
    state: Option<JobState>,
    kind: Option<&str>,
    limit: u32,
    out: &Output,
) -> Dispatch {
    let rows = match jobs.list_jobs(state, kind, limit.max(1) as i64).await {
        Ok(rows) => rows,
        Err(e) => return storage_err(out, e),
    };

    if rows.is_empty() {
        if out.format() == crate::output::Format::Text {
            let msg = if state.is_none() && kind.is_none() {
                "no jobs recorded.".to_string()
            } else {
                format!("no jobs matching {}.", filter_hint(state, kind).join(" "))
            };
            let _ = out.ok(&msg);
        } else {
            let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                "filter": filter_hint(state, kind),
                "jobs": [],
            }));
            let _ = out.success(&env);
        }
        return Dispatch::Ok;
    }

    let now = Timestamp::now();
    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "{:<17} {:<17} {:<9} {:<8} {:<20} {:<6} {}",
            "STATE", "KIND", "ID", "ATTEMPT", "SCOPE", "AGE", "ERROR"
        ));
        for job in &rows {
            let _ = out.text(&format!(
                "{:<17} {:<17} {:<9} {:<8} {:<20} {:<6} {}",
                job.state.as_str(),
                truncate(&job.kind, 17),
                short_id(job),
                format!("{}/{}", job.attempt, job.max_attempts),
                job.target_scope.as_deref().map(|s| truncate(s, 20)).unwrap_or_else(|| "-".into()),
                age(job.updated_at, now),
                job.error.as_deref().map(|e| truncate(e, 60)).unwrap_or_default(),
            ));
        }
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "filter": filter_hint(state, kind),
            "jobs": rows.iter().map(|j| job_json(j, false)).collect::<Vec<_>>(),
        }));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

async fn status(jobs: &dyn JobPort, id: JobId, verbose: bool, out: &Output) -> Dispatch {
    let job = match jobs.get_job(id).await {
        Ok(Some(j)) => j,
        Ok(None) => {
            return err(
                out,
                AppExit::Usage,
                &format!("no job {id}. `sovereign job list` shows what is there."),
            )
        }
        Err(e) => return storage_err(out, e),
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "{} {}  {}",
            job.state.as_str().to_uppercase(),
            job.kind,
            job.id
        ));
        for (label, value) in detail_lines(&job, verbose) {
            let _ = out.text(&format!("  {label:<13} {value}"));
        }
    } else {
        let env = Envelope::<serde_json::Value>::ok(job_json(&job, verbose));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// Block until the job settles. The job is not created, started or killed
/// here — only observed — which is what makes this safe to interrupt.
pub async fn wait(jobs: &dyn JobPort, id: JobId, timeout: u32, out: &Output) -> Dispatch {
    let until = Timestamp::now() + Timestamp(timeout as i64);
    let mut job = loop {
        let job = match jobs.get_job(id).await {
            Ok(Some(j)) => j,
            Ok(None) => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("no job {id}. `sovereign job list` shows what is there."),
                )
            }
            Err(e) => return storage_err(out, e),
        };
        if job.state.is_terminal() || is_parked(job.state) {
            break job;
        }
        if Timestamp::now() >= until {
            break job;
        }
        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
    };

    let settled = job.state.is_terminal() || is_parked(job.state);
    let succeeded = job.state == JobState::Succeeded;

    // Cloud provisioning job results persist only a vault-encrypted token.
    // Decrypt it at the explicit wait boundary so the operator can enroll the
    // agent without leaving a plaintext bearer token in the durable job row.
    if succeeded && job.kind == sovereign_core::domain::job_kind::SERVER_PROVISION {
        let encrypted = job.result_json.as_ref()
            .and_then(|result| result.get("enroll_token_ciphertext"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if let Some(encrypted) = encrypted {
            let secrets = match crate::connect::connect_secrets().await {
                Some(value) => value,
                None => return err(out, AppExit::Unavailable,
                    "the secrets vault is unavailable; the enrollment token remains encrypted in the job result"),
            };
            use base64::Engine as _;
            let ciphertext = match base64::engine::general_purpose::STANDARD.decode(encrypted) {
                Ok(value) => value,
                Err(error) => return err(out, AppExit::Generic, &format!("stored enrollment token ciphertext is malformed: {error}")),
            };
            let plaintext = match secrets.decrypt(&ciphertext) {
                Ok(value) => zeroize::Zeroizing::new(value),
                Err(error) => return err(out, AppExit::Unavailable,
                    &format!("cannot decrypt enrollment token; token remains protected in the job result: {error}")),
            };
            let token = zeroize::Zeroizing::new(match std::str::from_utf8(&plaintext) {
                Ok(value) if !value.is_empty() => value.to_string(),
                _ => return err(out, AppExit::Generic, "decrypted enrollment token is invalid UTF-8 or empty"),
            });
            if let Some(result) = job.result_json.as_mut().and_then(serde_json::Value::as_object_mut) {
                result.remove("enroll_token_ciphertext");
                result.insert("enroll_token".to_string(), serde_json::Value::String(token.as_str().to_string()));
            }
        }
    }
    let message = if succeeded {
        String::new()
    } else if settled {
        format!("job did not succeed: {}", job.state)
    } else {
        format!("job {} was still {} after {timeout}s", job.id, job.state)
    };

    if out.format() == crate::output::Format::Text {
        if succeeded {
            let _ = out.ok(&format!("job {} succeeded.", short_id(&job)));
        } else if settled && is_parked(job.state) {
            let _ = out.warn(&format!(
                "job {} is {}. An operator decides: `sovereign job resume|approve|close {}`.",
                short_id(&job),
                job.state,
                job.id
            ));
        } else if settled {
            let _ = out.err(&format!("job {} is {}.", short_id(&job), job.state));
        } else {
            let _ = out.warn(&format!(
                "job {} is still {} after {timeout}s. The job keeps running: this timeout \
                 stopped the wait, not the work.",
                short_id(&job),
                job.state,
            ));
        }
        for (label, value) in detail_lines(&job, false) {
            let _ = out.text(&format!("  {label:<13} {value}"));
        }
    }

    if succeeded {
        if out.format() != crate::output::Format::Text {
            let _ = out.success(&Envelope::<serde_json::Value>::ok(job_json(&job, false)));
        }
        return Dispatch::Ok;
    }
    // Non-zero, because "it did not succeed" is the answer a script asked
    // for. The state is in the payload, so the caller can tell a real
    // failure from a wait that merely ran out.
    let code = AppExit::Generic;
    if out.format() != crate::output::Format::Text {
        let _ = out.error(&Envelope::<serde_json::Value>::err(
            code,
            job_json(&job, false),
            &message,
        ));
    }
    Dispatch::Err(code)
}

async fn cancel(jobs: &dyn JobPort, id: JobId, out: &Output) -> Dispatch {
    let state = match jobs.request_cancel(id, "cli").await {
        Ok(state) => state,
        Err(e) => return operator_err(out, e),
    };
    let data = serde_json::json!({ "id": id, "state": state });
    if out.format() == crate::output::Format::Text {
        let msg = match state {
            JobState::Cancelled => format!("job {id} cancelled — it will not run."),
            other => format!(
                "cancellation requested for job {id}. It is {other}: a worker honors the \
                 request at its next step boundary, so the job may still report `ambiguous` \
                 if an external call was already in flight."
            ),
        };
        let _ = out.ok(&msg);
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(data));
    }
    Dispatch::Ok
}

async fn operator_transition(
    jobs: &dyn JobPort,
    id: JobId,
    to: JobState,
    verb: &str,
    out: &Output,
) -> Dispatch {
    let job = match jobs.operator_transition(id, to, "cli").await {
        Ok(job) => job,
        Err(e) => return operator_err(out, e),
    };
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!("{verb}d job {}: {}.", short_id(&job), job.state));
    } else {
        let _ = out.success(&Envelope::<serde_json::Value>::ok(job_json(&job, false)));
    }
    Dispatch::Ok
}

/// The human-facing lines shared by `status` and `wait`.
fn detail_lines(job: &Job, verbose: bool) -> Vec<(String, String)> {
    let now = Timestamp::now();
    let mut lines = vec![
        ("id".to_string(), job.id.to_string()),
        ("kind".to_string(), job.kind.clone()),
        ("state".to_string(), job.state.to_string()),
        (
            "attempt".to_string(),
            format!("{} / {}", job.attempt, job.max_attempts),
        ),
        (
            "scope".to_string(),
            job.target_scope.clone().unwrap_or_else(|| "-".to_string()),
        ),
        (
            "submitted".to_string(),
            format!(
                "{} ({} ago) by {}",
                format_timestamp(job.created_at),
                age(job.created_at, now),
                job.created_by
            ),
        ),
        (
            "updated".to_string(),
            format!("{} ({} ago)", format_timestamp(job.updated_at), age(job.updated_at, now)),
        ),
    ];
    if let Some(owner) = &job.lease_owner {
        lines.push((
            "lease".to_string(),
            format!(
                "{owner}{}",
                job.lease_expires_at
                    .map(|exp| format!(", expires {}{}", format_timestamp(exp), relative(exp, now)))
                    .unwrap_or_default()
            ),
        ));
    }
    if let Some(not_before) = job.not_before {
        lines.push((
            "not before".to_string(),
            format!("{}{}", format_timestamp(not_before), relative(not_before, now)),
        ));
    }
    if let Some(deadline) = job.deadline {
        lines.push((
            "deadline".to_string(),
            format!("{}{}", format_timestamp(deadline), relative(deadline, now)),
        ));
    }
    if job.cancel_requested {
        lines.push((
            "cancel".to_string(),
            "requested — waiting for the worker to reach a step boundary".to_string(),
        ));
    }
    if let (Some(class), Some(error)) = (job.error_class, job.error.as_deref()) {
        lines.push(("error".to_string(), format!("[{class}] {error}")));
    } else if let Some(error) = job.error.as_deref() {
        lines.push(("error".to_string(), error.to_string()));
    }
    if let Some(result) = &job.result_json {
        lines.push(("result".to_string(), compact(&redact_durable_secret(result))));
    }
    if verbose {
        lines.push(("fence".to_string(), job.fencing_token.to_string()));
        lines.push((
            "idempotency".to_string(),
            job.idempotency_key.clone().unwrap_or_else(|| "-".to_string()),
        ));
        lines.push(("checkpoint".to_string(), json_or_absent(job.checkpoint_json.as_ref())));
        if let Some(correlation) = &job.audit_correlation_id {
            lines.push(("correlation".to_string(), correlation.clone()));
        }
    }
    lines
}

fn redact_durable_secret(result: &serde_json::Value) -> serde_json::Value {
    let mut redacted = result.clone();
    if let Some(object) = redacted.as_object_mut() {
        if object.remove("enroll_token_ciphertext").is_some() {
            object.insert("enroll_token_available".to_string(), serde_json::Value::Bool(true));
        }
    }
    redacted
}

fn job_json(job: &Job, verbose: bool) -> serde_json::Value {
    let mut out = serde_json::json!({
        "id": job.id,
        "kind": job.kind,
        "target_scope": job.target_scope,
        "state": job.state,
        "attempt": job.attempt,
        "max_attempts": job.max_attempts,
        "not_before": job.not_before,
        "deadline": job.deadline,
        "lease_owner": job.lease_owner,
        "lease_expires_at": job.lease_expires_at,
        "cancel_requested": job.cancel_requested,
        "result": job.result_json.as_ref().map(redact_durable_secret),
        "error_class": job.error_class,
        "error": job.error,
        "created_by": job.created_by,
        "created_at": job.created_at,
        "updated_at": job.updated_at,
    });
    if verbose {
        out["fencing_token"] = serde_json::json!(job.fencing_token);
        out["idempotency_key"] = serde_json::json!(job.idempotency_key);
        out["checkpoint"] = serde_json::json!(job.checkpoint_json);
        out["audit_correlation_id"] = serde_json::json!(job.audit_correlation_id);
    }
    out
}

/// `in 3m` / ` (5s past)` — where a scheduled instant sits relative to now.
/// Printing the raw instant next to this is what lets an operator tell a
/// job that is about to run from one whose slot went by unnoticed.
fn relative(at: Timestamp, now: Timestamp) -> String {
    if now >= at {
        format!(" ({} ago)", human_age((now - at).as_secs().max(0) as u64))
    } else {
        format!(" (in {})", human_age((at - now).as_secs().max(0) as u64))
    }
}

fn age(at: Timestamp, now: Timestamp) -> String {
    human_age(now.as_secs().saturating_sub(at.as_secs()).max(0) as u64)
}

fn short_id(job: &Job) -> String {
    format!("{}", job.id).chars().take(8).collect::<String>()
}

fn json_or_absent(value: Option<&serde_json::Value>) -> String {
    value.map(compact).unwrap_or_else(|| "-".to_string())
}

fn compact(value: &serde_json::Value) -> String {
    let text = value.to_string();
    truncate(&text, 200)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let kept: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

fn filter_hint(state: Option<JobState>, kind: Option<&str>) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(s) = state {
        hints.push(format!("state={s}"));
    }
    if let Some(k) = kind {
        hints.push(format!("kind={k}"));
    }
    hints
}

/// The storage layer failing is not the operator's mistake.
fn storage_err(out: &Output, e: AppError) -> Dispatch {
    match &e {
        AppError::NotFound(_) => err(out, AppExit::Usage, &e.to_string()),
        _ => {
            let code = AppExit::for_error(&e);
            app_err(out, code, &e, &format!("storage error: {e}"))
        }
    }
}

/// An operator action the state machine refused. The refusal *is* the
/// information — "a worker holds this job, use `cancel`" beats a stack
/// trace — so it is printed verbatim rather than folded into a generic
/// failure.
fn operator_err(out: &Output, e: AppError) -> Dispatch {
    match &e {
        AppError::InvalidTransition(_, from, to) => app_err(
            out,
            AppExit::Refused,
            &e,
            &format!("the job state machine refused that: {from} -> {to}."),
        ),
        AppError::NotFound(_) => err(
            out,
            AppExit::Usage,
            "no such job. `sovereign job list` shows what is there.",
        ),
        _ => storage_err(out, e),
    }
}

fn app_err(out: &Output, code: AppExit, error: &AppError, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env = Envelope::<serde_json::Value>::err_app(
            code,
            serde_json::json!({"error": msg}),
            error,
            msg,
            None,
        );
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env = Envelope::<serde_json::Value>::err(code, serde_json::json!({"error": msg}), msg);
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(state: JobState) -> Job {
        let now = Timestamp(1_700_000_000);
        Job {
            id: JobId::generate(),
            kind: sovereign_core::domain::job_kind::DEPLOY.to_string(),
            target_scope: Some("app:api".into()),
            target_server: None,
            idempotency_key: Some("deploy:api:abc".into()),
            state,
            attempt: 1,
            max_attempts: 3,
            not_before: None,
            deadline: None,
            lease_owner: None,
            lease_expires_at: None,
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
        }
    }

    #[test]
    fn every_state_name_is_accepted_by_the_filter() {
        // The hint printed for a bad `--state` is built from the same list
        // the parser reads, so it cannot advertise a value that fails.
        let names = state_names();
        for name in names.split(", ") {
            assert!(JobState::parse(name).is_some(), "hint offers unusable `{name}`");
        }
    }

    #[test]
    fn parked_states_end_the_wait_early() {
        // The whole point of stopping early is that the engine will not
        // move these without a human, so more polling is pure waiting.
        assert!(is_parked(JobState::NeedsOperator));
        assert!(is_parked(JobState::AwaitingApproval));
        // These are the engine's own work: keep waiting.
        for state in [
            JobState::Queued,
            JobState::Running,
            JobState::Inspecting,
            JobState::FailedRetryable,
            JobState::Ambiguous,
            JobState::TimedOut,
        ] {
            assert!(!is_parked(state), "{state} is the engine's to resolve");
        }
    }

    #[test]
    fn only_success_exits_zero() {
        // A cancel that landed, a job that ran out of attempts and a wait
        // that ran out are all "not done": a script must not read them as
        // success.
        for state in [
            JobState::FailedPermanent,
            JobState::Cancelled,
            JobState::Closed,
        ] {
            assert!(state.is_terminal());
            assert_ne!(state, JobState::Succeeded);
        }
        assert!(!JobState::NeedsOperator.is_terminal());
    }

    #[test]
    fn the_default_detail_never_prints_the_checkpoint() {
        // The checkpoint holds the submission's parameters, which can name
        // a secret. `--verbose` is the opt-in.
        //
        // The sentinel is deliberately not spellable in hex. It used to be
        // `"secret:db"`, scanned against *every* printed value — so a job id
        // whose UUID happened to contain `db` failed the test about one run
        // in nine, for reasons that had nothing to do with the checkpoint.
        let params = serde_json::json!({"password_ref": "secret:zz-nova-sentinel"});
        let mut j = job(JobState::Running);
        j.checkpoint_json = sovereign_core::domain::NewJob::checkpoint_for(Some(&params));

        let plain = detail_lines(&j, false);
        assert!(
            !plain.iter().any(|(_, v)| v.contains("zz-nova-sentinel")),
            "default output leaked the checkpoint: {plain:?}"
        );
        let verbose = detail_lines(&j, true);
        assert!(
            verbose.iter().any(|(l, _)| l == "checkpoint"),
            "--verbose must print it: {verbose:?}"
        );
    }

    #[test]
    fn relative_time_distinguishes_a_missed_slot_from_a_pending_one() {
        let now = Timestamp(1_000);
        assert_eq!(relative(now + Timestamp(60), now), " (in 1m)");
        assert_eq!(relative(now - Timestamp(60), now), " (1m ago)");
        // Exactly now reads as past, not as "in 0s" — a slot due this second
        // has, from the queue's point of view, already been missed.
        assert_eq!(relative(now, now), " (0s ago)");
    }

    #[test]
    fn truncation_keeps_utf8_intact() {
        // Job ids and error text reach a `format!`ed table; a byte-slice
        // truncation would panic mid-print, in front of the operator.
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("héllo wörld", 6).chars().count(), 6);
        assert_eq!(truncate("short", 100), "short");
    }

    #[test]
    fn a_bad_id_is_a_usage_error_not_a_storage_call() {
        assert!(parse_id("not-a-uuid").is_err());
        let good = JobId::generate();
        assert_eq!(parse_id(&good.to_string()).unwrap(), good);
    }
}
