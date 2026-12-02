//! P13 disposable-host scenario driver.
//!
//! Exercises real durable job paths in the same SQLite database as the
//! daemon. It deliberately refuses production apps and never prints job IDs,
//! credentials, or database contents.

use anyhow::{anyhow, bail, Context, Result};
use sovereign_core::{
    domain::{job_kind, AppEnv, AppStatus, DeployJobParams, DeployMode, JobState, NewJob},
    ports::{JobPort, StoragePort},
};
use sovereign_storage_sqlite::SqliteState;
use std::{env, time::Duration};
use tokio::time::{sleep, Instant};

const ACTOR: &str = "system:p13-soak";
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(300);
const RETENTION_TIMEOUT: Duration = Duration::from_secs(180);

fn usage() -> &'static str {
    "usage: sovereign-soak-driver run-cycle --app <disposable-dev-app> --idempotency-key <unique-key> --json"
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 138 {
        bail!("idempotency key must contain 1..=138 bytes");
    }
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
    {
        bail!("idempotency key contains unsupported characters");
    }
    Ok(())
}

fn parse_args() -> Result<(String, String)> {
    let mut args = env::args().skip(1);
    if args.next().as_deref() != Some("run-cycle") {
        bail!("{}", usage());
    }

    let mut app = None;
    let mut key = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--app" => app = args.next(),
            "--idempotency-key" => key = args.next(),
            "--json" => json = true,
            "--help" | "-h" => bail!("{}", usage()),
            _ => bail!("unknown argument: {arg}; {}", usage()),
        }
    }

    let app = app.filter(|value| !value.trim().is_empty()).context("--app is required")?;
    let key = key.filter(|value| !value.trim().is_empty()).context("--idempotency-key is required")?;
    if !json {
        bail!("--json is required so the soak runner can validate the scenario result");
    }
    validate_key(&key)?;
    Ok((app, key))
}

async fn wait_for_success(
    jobs: &SqliteState,
    id: sovereign_core::domain::JobId,
    timeout: Duration,
    operation: &str,
) -> Result<sovereign_core::domain::Job> {
    let deadline = Instant::now() + timeout;
    loop {
        let job = jobs
            .get_job(id)
            .await
            .with_context(|| format!("read {operation} job state"))?
            .ok_or_else(|| anyhow!("{operation} job disappeared"))?;

        match job.state {
            JobState::Succeeded => return Ok(job),
            JobState::FailedPermanent
            | JobState::NeedsOperator
            | JobState::TimedOut
            | JobState::Cancelled
            | JobState::Closed => {
                bail!("{operation} job ended in state {}", job.state);
            }
            _ => {}
        }

        if Instant::now() >= deadline {
            bail!("{operation} job did not succeed within {} seconds", timeout.as_secs());
        }
        sleep(Duration::from_secs(1)).await;
    }
}

async fn run_cycle() -> Result<()> {
    let (app_name, key) = parse_args()?;
    let db_path = env::var("DB_PATH").context("DB_PATH must point to the daemon's SQLite database")?;
    let state = SqliteState::open_existing(&db_path)
        .await
        .context("open daemon SQLite database without migrations")?;

    let app = state
        .get_app_by_name(&app_name)
        .await
        .context("load disposable application")?
        .ok_or_else(|| anyhow!("configured soak app does not exist"))?;

    // The runner is destructive. Refuse production, archived, or non-pull
    // apps rather than trusting only the shell-level host consent flag.
    if app.env != AppEnv::Dev
        || app.status != AppStatus::Active
        || app.deploy_mode != DeployMode::Pull
        || !app.name.starts_with("soak-")
    {
        bail!("soak target must be an active dev app with a soak- name prefix and pull deploy mode");
    }
    let image_ref = app
        .image_ref
        .clone()
        .filter(|image| !image.trim().is_empty())
        .ok_or_else(|| anyhow!("soak target has no previously deployed image_ref"))?;

    // A fresh, unique key makes each cycle a real new deploy, while the
    // repeated submission within this cycle must return the same durable ID.
    let deploy_key = format!("p13-soak-deploy:{}:{key}", app.id);
    let mut params = DeployJobParams::new(app.id, "p13-soak");
    params.image_ref = Some(image_ref);
    params.strategy = Some("bluegreen".to_string());
    params.repo = app.source_repo.clone();

    let deploy_job = NewJob::new(job_kind::DEPLOY, ACTOR)
        .scoped(format!("app:{}", app.id))
        .idempotent(deploy_key)
        .attempts(1)
        .params(serde_json::to_value(params).context("encode deploy parameters")?);
    let first = state.submit_job(deploy_job.clone()).await.context("submit first deploy")?;
    let duplicate = state.submit_job(deploy_job).await.context("submit duplicate deploy")?;
    if first.id != duplicate.id {
        bail!("duplicate deploy submission created distinct job IDs");
    }
    let deploy_result = wait_for_success(&state, first.id, DEPLOY_TIMEOUT, "deploy").await?;
    if deploy_result.result_json.is_none() {
        bail!("deploy completed without a durable result payload");
    }

    // Awaiting-approval jobs are unclaimable. This proves the durable cancel
    // transition without racing a worker or cancelling user-owned work.
    let cancel_key = format!("p13-soak-cancel:{key}");
    let cancel_job = state
        .submit_job(
            NewJob::new(job_kind::RETENTION_PRUNE, ACTOR)
                .idempotent(cancel_key)
                .awaiting_approval(),
        )
        .await
        .context("submit isolated cancellation probe")?;
    let cancelled = state
        .request_cancel(cancel_job.id, ACTOR)
        .await
        .context("cancel isolated awaiting-approval job")?;
    if cancelled != JobState::Cancelled {
        bail!("cancellation probe ended in state {cancelled}");
    }

    // Run the actual registered retention handler and require its durable
    // report; merely inserting or marking a job complete is not accepted.
    let retention_key = format!("p13-soak-retention:{key}");
    let retention = state
        .submit_job(NewJob::new(job_kind::RETENTION_PRUNE, ACTOR).idempotent(retention_key))
        .await
        .context("submit retention prune")?;
    let retention_result = wait_for_success(&state, retention.id, RETENTION_TIMEOUT, "retention prune").await?;
    let removed = retention_result
        .result_json
        .as_ref()
        .and_then(|value| value.get("removed"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow!("retention prune has no valid removed-count result"))?;

    // Keep stdout machine-readable and free of identifiers or sensitive data.
    println!(
        "{}",
        serde_json::json!({
            "duplicate_job_ids_equal": true,
            "cancel_completed": true,
            "retention_prune_completed": true,
            "deploy_completed": true,
            "retention_removed": removed,
        })
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if let Err(error) = run_cycle().await {
        eprintln!("soak scenario failed: {error:#}");
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_key;

    #[test]
    fn accepts_shell_generated_key() {
        assert!(validate_key("p13-soak-20261123T120000-12345").is_ok());
    }

    #[test]
    fn rejects_empty_oversized_and_shell_metacharacter_keys() {
        assert!(validate_key("").is_err());
        assert!(validate_key(&"x".repeat(139)).is_err());
        assert!(validate_key("p13-soak; rm -rf /").is_err());
    }
}
