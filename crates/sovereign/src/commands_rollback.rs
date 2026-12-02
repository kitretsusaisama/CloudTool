// F5 wiring: the `sovereign rollback` subcommand.
//
// As of doc 07 phase 07.2 this command **submits a durable `rollback`
// job**; it does not move containers itself. The daemon owns the runtime,
// the app's deploy lease and the per-step checkpoints, so a rollback that
// dies halfway is resumed by the engine instead of leaving an app with one
// container stopped and no record of who meant to do what.
//
// Sub-modes:
//   - `sovereign rollback <app>`                — queue a rollback to the
//     previous healthy deploy
//   - `sovereign rollback <app> --to=<id>`      — queue a rollback to a
//     specific deployment
//   - `sovereign rollback <app> --wait`         — queue it and block until
//     the job settles
//   - `sovereign rollback <app> --list`         — print the table of
//     healthy deploys
//   - `sovereign rollback <app> --list --json`  — print as JSON
//
// `--list` is a pure storage read: it touches neither the runtime nor the
// job queue.

use std::sync::Arc;

use anyhow::Context;
use sovereign_core::domain::{job_kind, NewJob, RollbackJobParams, Timestamp};
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::Cmd;
use crate::commands::Dispatch;
use crate::commands_deploy::default_db_path;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Run the `rollback` subcommand. Pulls the parsed args from the
/// clap enum; the variant is collapsed in `commands.rs` first.
#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let (app_name, to, list, limit, reason, wait) = match cmd {
        Cmd::Rollback {
            app,
            to,
            list,
            limit,
            reason,
            wait,
        } => (
            app.clone(),
            to.clone(),
            *list,
            *limit,
            reason.clone(),
            *wait,
        ),
        _ => return Dispatch::Err(AppExit::Generic),
    };

    if app_name.is_empty() {
        return err(
            out,
            AppExit::Usage,
            "rollback requires an app name (e.g. `sovereign rollback api`)",
        );
    }

    let db_path = default_db_path();
    let storage = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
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

    let app = match storage
        .get_app_by_name(&app_name)
        .await
        .context("lookup app")
    {
        Ok(Some(a)) => a,
        Ok(None) => {
            return err(out, AppExit::Usage, &format!("no app named `{app_name}`."));
        }
        Err(e) => return err(out, AppExit::Generic, &format!("storage error: {e}")),
    };

    if list {
        return run_list(&storage, app.id, limit, out).await;
    }

    // Parse `--to` before opening anything else: a malformed id is a
    // usage error now, not a job that fails twenty seconds from now.
    let to_id = match to.as_deref() {
        Some(s) => match parse_deployment_id(s) {
            Ok(id) => Some(id),
            Err(e) => return err(out, AppExit::Usage, &format!("--to: {e}")),
        },
        None => None,
    };

    // Phase 07.2: `sovereign rollback` records the intent as a durable
    // `rollback` job. It no longer connects to Docker — the swap belongs to
    // the daemon, which owns the runtime, the app's deploy lease and the
    // per-step checkpoints. A CLI that moved containers in-process left no
    // job row behind, could not resume if it died halfway, and was the one
    // operation in the product that could not be interrupted safely.
    let jobs = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn JobPort>,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("cannot open the job store at {}: {e}", db_path.display()),
            );
        }
    };

    // The idempotency key is the revision being *replaced*, not the app: a
    // rollback retyped while its job is still live is the same intent and
    // must not queue twice, while a rollback after a later deploy is a
    // different intent and must be accepted.
    let current = storage.get_current_deployment(app.id).await.ok().flatten();

    // Phase 07.3 Idempotency: If the current deployment is already the requested target,
    // this is a no-op with a clear message rather than a second swap.
    if let (Some(cur), Some(target_id)) = (&current, to_id) {
        if cur.id == target_id {
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!(
                    "app `{app_name}` is already running deployment {target_id}; nothing to roll back"
                ));
            } else {
                let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "app": app_name,
                    "current": target_id,
                    "noop": true,
                    "message": "already running target deployment",
                }));
                let _ = out.success(&env);
            }
            return Dispatch::Ok;
        }
    }
    let params = RollbackJobParams::new(
        app.id,
        to_id,
        reason.unwrap_or_else(|| "operator requested a rollback from the CLI".to_string()),
        "cli",
    );
    let key = match &current {
        Some(dep) => format!("rollback:{}", dep.id),
        None => format!(
            "rollback:{}:{}",
            app.id,
            params
                .target_deployment_id
                .as_ref()
                .map(|id| id.to_string())
                .unwrap_or_else(|| "previous-healthy".to_string())
        ),
    };
    let params_json = match serde_json::to_value(&params) {
        Ok(v) => v,
        Err(e) => {
            return err(
                out,
                AppExit::Generic,
                &format!("cannot encode the rollback params: {e}"),
            );
        }
    };
    let new_job = NewJob::new(job_kind::ROLLBACK, "user:cli")
        .scoped(format!("app:{}", app.id))
        .idempotent(key)
        .attempts(1)
        .params(params_json);

    let job = match jobs.submit_job(new_job).await {
        Ok(j) => j,
        Err(e) => {
            return err(
                out,
                AppExit::Generic,
                &format!("failed to submit the rollback job: {e}"),
            );
        }
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "rollback job {} submitted for {} (to={})",
            job.id,
            app.name,
            to.as_deref().unwrap_or("previous-healthy")
        ));
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "job_id": job.id,
            "kind": "rollback",
            "app": app.name,
            "status": "queued",
        }));
        let _ = out.success(&env);
    }

    if !wait {
        return Dispatch::Ok;
    }

    // `--wait` delegates to the same wait `sovereign job wait` runs, so the
    // exit code means the same thing from either command.
    crate::commands_job::wait(&*jobs, job.id, 600, out).await
}

/// `--list` mode: print the most recent healthy deployments for the
/// app. `--json` is honoured via the output formatter.
async fn run_list(
    storage: &Arc<dyn StoragePort>,
    app_id: sovereign_core::domain::AppId,
    limit: u32,
    out: &Output,
) -> Dispatch {
    // `list_healthy_deployments_before` requires a `before` timestamp;
    // pass `now + 1s` to get *all* healthy deploys in DESC order.
    let now = Timestamp::now();
    let dep = match storage
        .list_healthy_deployments_before(app_id, Timestamp(now.as_secs() + 1), limit)
        .await
    {
        Ok(d) => d,
        Err(e) => return err(out, AppExit::Generic, &format!("list deployments: {e}")),
    };

    if dep.is_empty() {
        return err(
            out,
            AppExit::Usage,
            "no healthy deployments to roll back to",
        );
    }

    if out.format() == crate::output::Format::Text {
        // Text table. The columns mirror the F5 spec example.
        let _ =
            out.text("ID        IMAGE                       STARTED              AGE     CURRENT");
        for d in &dep {
            let id_short = format!("{}", d.id).chars().take(8).collect::<String>();
            let started = format_timestamp(d.started_at);
            let age = human_age(now.as_secs().saturating_sub(d.started_at.as_secs()).max(0) as u64);
            let _ = out.text(&format!(
                "{:<9} {:<27} {:<19} {:<7}",
                id_short, d.image_ref, started, age
            ));
        }
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "deployments": dep.iter().map(|d| serde_json::json!({
                "id": d.id,
                "image": d.image_ref,
                "started_at": d.started_at,
                "finished_at": d.finished_at,
            })).collect::<Vec<_>>(),
        }));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// Parse a hyphenated UUID string into a `DeploymentId`. Returns
/// `AppError::Validation` on bad input (caller maps to AppExit::Usage).
fn parse_deployment_id(s: &str) -> Result<sovereign_core::domain::DeploymentId, AppError> {
    use std::str::FromStr;
    sovereign_core::domain::DeploymentId::from_str(s)
        .map_err(|e| AppError::validation(format!("bad deployment id: {e}")))
}

/// Render a unix-second timestamp as `YYYY-MM-DD HH:MM:SS` UTC. V0
/// uses UTC only; the F2/F8 timeline replaces this with chrono.
fn format_timestamp(ts: Timestamp) -> String {
    let secs = ts.as_secs();
    let (year, month, day, hour, min, sec) = epoch_to_ymdhms(secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

/// Howard Hinnant's date.h algorithm (public domain). Same as the
/// copy in `sovereign/src/output.rs`.
fn epoch_to_ymdhms(epoch_secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = epoch_secs / 86400;
    let secs_of_day = (epoch_secs % 86400).rem_euclid(86400) as u32;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y } as i32;
    (year, m, d, hour, min, sec)
}

/// Render a duration in seconds as a human age (`2d`, `3h`, `45m`).
fn human_age(secs: u64) -> String {
    if secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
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

use sovereign_core::error::AppError; // re-import for the err() match above
