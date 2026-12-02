// `sovereign deployment` — the read-only surface over the durable
// deployment record (Apps & Deploy).
//
// Mirrors `commands_rollback.rs` / `commands_status.rs`: pure storage
// reads, no container runtime needed. Two modes:
//
//   - `sovereign deployment history <app>` — every deployment row for
//     the app, newest first (not just the `Healthy` ones that
//     `rollback --list` shows: failures, rollbacks, and
//     startup-recovery closures are part of the record).
//   - `sovereign deployment show <id>` — one row in full.
//
// The state machine writes all of this at the moment it happens
// (`image_ref` is the digest-pinned ref the container was actually
// built from), so "what did this app run, and why" always has one
// answer that does not depend on who was around.

use std::sync::Arc;

use sovereign_core::domain::Timestamp;
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::{Cmd, DeploymentCmd};
use crate::commands::Dispatch;
use crate::commands_deploy::default_db_path;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let sub = match cmd {
        Cmd::Deployment { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };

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

    match sub {
        DeploymentCmd::History { app, limit } => history(&*storage, app, *limit, out).await,
        DeploymentCmd::Show { id } => show(&*storage, id, out).await,
    }
}

/// List an app's deployments, newest first — every status, not just
/// the healthy ones, because the failures and recovery closures are
/// exactly what an operator comes here for.
async fn history(storage: &dyn StoragePort, app_name: &str, limit: u32, out: &Output) -> Dispatch {
    let app = match storage.get_app_by_name(app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(out, AppExit::Usage, &format!("no app named `{app_name}`.")),
        Err(e) => return err(out, AppExit::Generic, &format!("storage error: {e}")),
    };

    let deps = match storage.list_deployments(app.id, limit.max(1)).await {
        Ok(d) => d,
        Err(e) => return err(out, AppExit::Generic, &format!("list deployments: {e}")),
    };

    if deps.is_empty() {
        if out.format() == crate::output::Format::Text {
            let _ = out.ok(&format!(
                "no deployments recorded for `{app_name}` yet. Run `sovereign deploy` first."
            ));
        } else {
            let env = Envelope::ok(serde_json::json!({
                "app": app_name,
                "deployments": [],
            }));
            let _ = out.success(&env);
        }
        return Dispatch::Ok;
    }

    let now = Timestamp::now();

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "{:<10} {:<9} {:<34} {:<19} {:<7} {:<18}",
            "STATUS", "ID", "IMAGE", "STARTED", "AGE", "TRIGGERED BY"
        ));
        for d in &deps {
            let id_short = format!("{}", d.id).chars().take(8).collect::<String>();
            let started = format_timestamp(d.started_at);
            let age = human_age(now.as_secs().saturating_sub(d.started_at.as_secs()).max(0) as u64);
            let _ = out.text(&format!(
                "{:<10} {:<9} {:<34} {:<19} {:<7} {:<18}",
                d.status, id_short, d.image_ref, started, age, d.triggered_by
            ));
        }
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "app": app_name,
            "deployments": deps.iter().map(|d| serde_json::json!({
                "id": d.id,
                "status": d.status,
                "image": d.image_ref,
                "strategy": d.strategy,
                "started_at": d.started_at,
                "finished_at": d.finished_at,
                "triggered_by": d.triggered_by,
                "host_port": d.host_port,
            })).collect::<Vec<_>>(),
        }));
        let _ = out.success(&env);
    }

    Dispatch::Ok
}

/// One deployment in full — the state-machine row plus the recovery
/// marker when it is a rollback.
async fn show(storage: &dyn StoragePort, id: &str, out: &Output) -> Dispatch {
    let id = match parse_deployment_id(id) {
        Ok(id) => id,
        Err(e) => return err(out, AppExit::Usage, &format!("{e}")),
    };

    let dep = match storage.get_deployment(id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return err(
                out,
                AppExit::Usage,
                &format!("no deployment with id `{id}`."),
            );
        }
        Err(e) => return err(out, AppExit::Generic, &format!("storage error: {e}")),
    };

    let app_name = match storage.get_app(dep.app_id).await {
        Ok(Some(a)) => a.name,
        _ => dep.app_id.to_string(),
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("deployment {}", dep.id));
        let _ = out.text(&format!("  app:        {app_name}"));
        let _ = out.text(&format!("  status:     {}", dep.status));
        let _ = out.text(&format!("  image:      {}", dep.image_ref));
        let _ = out.text(&format!("  strategy:   {}", dep.strategy));
        let _ = out.text(&format!(
            "  started:    {}",
            format_timestamp(dep.started_at)
        ));
        let _ = out.text(&format!(
            "  finished:   {}",
            dep.finished_at
                .map(format_timestamp)
                .unwrap_or_else(|| "(running)".to_string())
        ));
        let _ = out.text(&format!("  triggered:  {}", dep.triggered_by));
        let _ = out.text(&format!(
            "  host_port:  {}",
            dep.host_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));
        if let Some(target) = dep.target_deployment_id {
            let _ = out.text(&format!(
                "  rollback:   marker for {target} (the version it replaced)"
            ));
        }
        if let Some(f) = &dep.failure {
            let _ = out.text(&format!("  step:       {}", f.step.as_str()));
            let _ = out.text(&format!("  code:       {}", f.code.as_str()));
            let _ = out.text(&format!("  message:    {}", f.message));
            if let Some(hint) = &f.hint {
                let _ = out.text(&format!("  hint:       {hint}"));
            }
        } else if let Some(e) = &dep.error {
            let _ = out.text(&format!("  error:      {e}"));
        }
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "id": dep.id,
            "app": app_name,
            "app_id": dep.app_id,
            "status": dep.status,
            "image": dep.image_ref,
            "strategy": dep.strategy,
            "started_at": dep.started_at,
            "finished_at": dep.finished_at,
            "triggered_by": dep.triggered_by,
            "host_port": dep.host_port,
            "target_deployment_id": dep.target_deployment_id,
            "job_id": dep.job_id,
            "error": dep.error,
            "failure": dep.failure,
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

/// Render a unix-second timestamp as `YYYY-MM-DD HH:MM:SS` UTC.
pub(crate) fn format_timestamp(ts: Timestamp) -> String {
    let (year, month, day, hour, min, sec) = epoch_to_ymdhms(ts.as_secs());
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

/// Howard Hinnant's date.h algorithm (public domain). Same as the
/// copies in `commands_rollback.rs` and `sovereign/src/output.rs`.
fn epoch_to_ymdhms(epoch_secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = epoch_secs / 86_400;
    let secs_of_day = (epoch_secs % 86_400).rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y } as i32;
    (year, m, d, hour, min, sec)
}

/// Render a duration in seconds as a human age (`2d`, `3h`, `45m`).
pub(crate) fn human_age(secs: u64) -> String {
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
