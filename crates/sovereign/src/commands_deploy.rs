// F4 wiring: the `sovereign deploy` subcommand.
//
// At V0, the wiring is intentionally thin — the heavy lifting is in
// `sovereign_core::use_cases::deploy::start_deploy`. The CLI:
//   1. opens storage at the default path
//   2. resolves the app by name (the CLI gets a `String` from `--app`;
//      we look it up in storage by name, not by id)
//   3. if deploy_mode == Native, call native_deploy()
//   4. otherwise, connect Docker runtime and call start_deploy()
//   5. prints the URL on success / the error on failure
//
// If no Docker daemon is available the subcommand returns a clean
// Upstream error — the operator sees a clear "cannot connect to
// docker" message instead of a bollard stack trace.

use std::sync::Arc;

use anyhow::Context;
use sovereign_core::domain::{
    DeployJobParams, DeployMode, DeploymentEvent, DeploymentStatus, JobState, NewDeployment,
    NewJob, Strategy, Timestamp, job_kind,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{JobPort, RuntimePort, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::deploy;
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::Cmd;
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Run the `deploy` subcommand. The clap-parsed args are passed in
/// directly so this is easy to test.
#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let (app_name, image, strategy, wait, watch, _no_lock, actor, native_binary, native_exec_start, target_server_name, policy_warn_allow) =
        match cmd {
            Cmd::Deploy {
                app,
                image,
                strategy,
                wait,
                watch,
                no_lock,
                native_binary,
                native_exec_start,
                server,
                policy_warn_allow,
            } => (
                app.clone().unwrap_or_default(),
                image.clone(),
                *strategy,
                *wait,
                *watch,
                *no_lock,
                "cli".to_string(),
                native_binary.clone(),
                native_exec_start.clone(),
                server.clone(),
                *policy_warn_allow,
            ),
            _ => return Dispatch::Err(AppExit::Generic),
        };

    // Default the app name to the app.yaml in the current directory.
    // The `--app` help promises "defaults to the app in the current
    // directory", and the cheat sheet's bare `sovereign deploy` step
    // relies on it — so an omitted `--app` reads the same file
    // `sovereign init` writes. An explicit `--app` always wins.
    let app_name = if app_name.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        match default_app_name_in(&cwd) {
            Ok(n) => n,
            Err((code, msg)) => return err(out, code, &msg),
        }
    } else {
        app_name
    };

    // 1. Open storage.
    let db_path = connect::default_db_path();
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

    // 2. Resolve the app by name.
    let app = match storage
        .get_app_by_name(&app_name)
        .await
        .context("looking up app")
    {
        Ok(Some(a)) => a,
        Ok(None) => {
            return err(
                out,
                AppExit::Usage,
                &format!("no app named `{app_name}`. Run `sovereign init` to create one."),
            );
        }
        Err(e) => return err(out, AppExit::Generic, &format!("storage error: {e}")),
    };

    // P23: policy is evaluated before either local or remote/native deploy
    // submission. The daemon worker repeats the decision immediately before
    // the deploy use case so webhook/API jobs cannot bypass this preflight.
    let policy_image = image.as_deref().or(app.image_ref.as_deref()).unwrap_or("<native-artifact>");
    let native_artifact = if app.deploy_mode == DeployMode::Native {
        image.as_deref().or(app.image_ref.as_deref()).map(std::path::Path::new)
    } else { None };
    // Only unlock/decrypt secrets when a database or private Git source may
    // require them for policy evidence. No credential is passed to Rego.
    let policy_needs_secrets = app.config_yaml.contains("database:")
        || app.source_repo.is_some() || app.git_repo.is_some();
    let policy_secrets = if policy_needs_secrets { connect::connect_secrets().await } else { None };
    if let Err(reason) = crate::commands_policy::enforce_deploy(
        &db_path, &app, policy_image, app.env, &actor, policy_warn_allow,
        policy_secrets.as_deref(), native_artifact,
    ).await {
        return err(out, AppExit::Refused, &reason);
    }

    // 3. Branch on deploy mode.
    if app.deploy_mode == DeployMode::Native {
        return run_native(
            out,
            &app_name,
            &app,
            image,
            native_binary,
            native_exec_start,
            cli_strategy_to_core(strategy),
            &db_path,
        )
        .await;
    }

    // Docker path (pull / build / pack modes).
    let image_ref = image
        .or_else(|| app.image_ref.clone())
        .ok_or_else(|| AppError::validation("either --image or app.image_ref must be set"));
    let image_ref = match image_ref {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Usage, &format!("{e}")),
    };

    let _runtime = match connect::connect_runtime().await {
        Ok(r) => r,
        Err(e) => {
            // The attempt is real: record it as a failed deployment so
            // the dashboard, `rollback --list`, and the audit log show
            // the outage instead of silently forgetting it.
            let recorded = record_pre_start_failure(
                &storage,
                app.id,
                &image_ref,
                cli_strategy_to_core(strategy),
                &actor,
                &format!("docker unreachable: {e}"),
            )
            .await;
            let rec = match recorded {
                Some(id) => format!(" — recorded as failed deployment {id}"),
                None => String::new(),
            };
            return err(
                out,
                AppExit::Upstream,
                &format!(
                    "cannot connect to docker: {e}. Is the daemon running? (DOCKER_HOST={:?}){rec}",
                    std::env::var("DOCKER_HOST").ok()
                ),
            );
        }
    };

    // Selected before `storage` is moved into the shared state: the
    // engine choice reads the server rows (V0.6 hosting §2).
    // V0 only ships BlueGreen. Refuse the others with a clear error so
    // the operator is not silently coerced.
    if strategy != crate::cli::Strategy::BlueGreen {
        return err(
            out,
            AppExit::Usage,
            &format!("strategy `{strategy:?}` is not supported in V0; only `bluegreen` is."),
        );
    }

    let jobs = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn JobPort>,
        Err(e) => return err(out, AppExit::Generic, &format!("cannot open storage: {e}")),
    };

    let params = DeployJobParams {
        app_id: app.id,
        image_ref: Some(image_ref.clone()),
        strategy: Some(format!("{:?}", cli_strategy_to_core(strategy)).to_lowercase()),
        commit: None,
        repo: app.source_repo.clone(),
        source: "cli".to_string(),
        policy_warn_allow,
    };

    let target_server = if let Some(server_name) = target_server_name {
        let servers = match storage.list_servers().await {
            Ok(s) => s,
            Err(e) => return err(out, AppExit::Generic, &format!("failed to resolve server: {e}")),
        };
        let Some(s) = servers.into_iter().find(|s| s.hostname == server_name) else {
            return err(out, AppExit::Generic, &format!("server `{server_name}` not found in fleet"));
        };
        if s.status != sovereign_core::domain::ServerStatus::Healthy {
            return err(out, AppExit::Generic, &format!("cannot deploy to server `{server_name}` in state `{}`", s.status));
        }
        if s.protocol_version != sovereign_core::domain::PROTOCOL_VERSION {
            return err(out, AppExit::Generic, &format!("server `{server_name}` has protocol version mismatch (server={}, control_plane={})", s.protocol_version, sovereign_core::domain::PROTOCOL_VERSION));
        }
        Some(s.id)
    } else {
        None
    };

    let kind = if target_server.is_some() {
        job_kind::DEPLOY_REMOTE
    } else {
        job_kind::DEPLOY
    };

    let idempotency_key = format!("deploy:{}:{}", app.name, image_ref);
    let mut new_job = NewJob::new(kind, format!("user:{}", actor))
        .scoped(format!("app:{}", app.id))
        .idempotent(idempotency_key)
        .attempts(1)
        .params(serde_json::to_value(params).unwrap());

    if let Some(srv_id) = target_server {
        new_job = new_job.target_server(srv_id);
    }

    let job = match jobs.submit_job(new_job).await {
        Ok(j) => j,
        Err(e) => return err(out, AppExit::Generic, &format!("failed to submit deploy job: {e}")),
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "deploy job {} submitted for {} (strategy={:?}, wait={})",
            job.id, app.name, cli_strategy_to_core(strategy), wait
        ));
    }

    if !wait && !watch {
        if out.format() != crate::output::Format::Text {
            let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                "job_id": job.id,
                "app": app.name,
                "status": "queued",
            }));
            let _ = out.success(&env);
        }
        return Dispatch::Ok;
    }

    if watch {
        return watch_deployment(&jobs, job.id, &app.name, out).await;
    }

    // Wait parity: block until terminal state or parked state
    let until = Timestamp::now_plus(600);
    let mut current_job = job;
    loop {
        if let Ok(Some(j)) = jobs.get_job(current_job.id).await {
            current_job = j;
            if current_job.state.is_terminal()
                || current_job.state == JobState::NeedsOperator
                || current_job.state == JobState::AwaitingApproval
            {
                break;
            }
        }
        if Timestamp::now() >= until {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    if current_job.state == JobState::Succeeded {
        if out.format() == crate::output::Format::Text {
            let _ = out.ok(&format!("deploy for {} succeeded.", app.name));
        } else {
            let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                "job_id": current_job.id,
                "app": app.name,
                "status": "succeeded",
                "result": current_job.result_json,
            }));
            let _ = out.success(&env);
        }
        Dispatch::Ok
    } else if current_job.state == JobState::NeedsOperator || current_job.state == JobState::AwaitingApproval {
        if out.format() == crate::output::Format::Text {
            let _ = out.warn(&format!(
                "deploy job {} is {}. An operator decides: `sovereign job resume|approve|close {}`",
                current_job.id, current_job.state, current_job.id
            ));
        } else {
            let env = Envelope::<serde_json::Value>::err(
                AppExit::Partial,
                serde_json::json!({ "job_id": current_job.id, "state": current_job.state }),
                format!("job is {}", current_job.state),
            );
            let _ = out.error(&env);
        }
        Dispatch::Err(AppExit::Partial)
    } else {
        let msg = current_job.error.unwrap_or_else(|| format!("deploy failed with state {}", current_job.state));
        if out.format() == crate::output::Format::Text {
            let _ = out.err(&format!("deploy failed: {msg}"));
        } else {
            let env = Envelope::<serde_json::Value>::err(
                AppExit::Generic,
                serde_json::json!({ "job_id": current_job.id, "state": current_job.state }),
                &msg,
            );
            let _ = out.error(&env);
        }
        Dispatch::Err(AppExit::Generic)
    }
}

async fn watch_deployment(
    jobs: &Arc<dyn JobPort>,
    job_id: sovereign_core::domain::JobId,
    app_name: &str,
    out: &Output,
) -> Dispatch {
    let until = Timestamp::now_plus(600);
    let start_time = std::time::Instant::now();
    let mut history_cursor = 0usize;
    let mut last_legacy_step: Option<String> = None;
    let mut last_elapsed = 0.0f64;
    let mut has_history_receipts = false;
    let mut has_monotonic_history = false;

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("Watching deployment for {app_name}..."));
    }

    loop {
        let job = match jobs.get_job(job_id).await {
            Ok(Some(j)) => j,
            Ok(None) => {
                let _ = out.err(&format!("deployment job {job_id} disappeared while watching"));
                return Dispatch::Err(AppExit::Generic);
            }
            Err(error) => {
                let _ = out.err(&format!("cannot read deployment progress: {error}"));
                return Dispatch::Err(AppExit::Upstream);
            }
        };

        let progress = job.progress();
        let history = progress.as_ref()
            .and_then(|value| value.get("history"))
            .and_then(serde_json::Value::as_array);
        if let Some(entries) = history {
            has_history_receipts |= !entries.is_empty();
            for entry in entries.iter().skip(history_cursor) {
                let Some(step) = entry.get("step").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let elapsed = if let Some(elapsed_ms) = entry.get("elapsed_ms").and_then(serde_json::Value::as_u64) {
                    has_monotonic_history = true;
                    elapsed_ms as f64 / 1000.0
                } else {
                    // Older P14 checkpoint rows used wall-clock timestamps.
                    // Keep them readable, but all newly written receipts carry
                    // monotonic elapsed_ms measured by the job worker.
                    entry.get("recorded_at")
                        .and_then(serde_json::Value::as_i64)
                        .map(|seconds| seconds.saturating_sub(job.created_at.as_secs()).max(0) as f64)
                        .unwrap_or_else(|| start_time.elapsed().as_secs_f64())
                };
                let duration = (elapsed - last_elapsed).max(0.0);
                if out.format() == crate::output::Format::Text {
                    let _ = out.text(&format!("  ✓ {:<25} ({:.1}s)", step, duration));
                }
                last_elapsed = elapsed;
            }
            history_cursor = entries.len();
        } else {
            // Compatibility with pre-P14 jobs that only persist the latest
            // progress step and have no bounded history array.
            let step = progress.as_ref()
                .and_then(|value| value.get("step"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or(match job.state {
                    JobState::Queued => "queued",
                    JobState::Running => "running",
                    _ => "settling",
                });
            if last_legacy_step.as_deref() != Some(step) {
                if out.format() == crate::output::Format::Text {
                    let _ = out.text(&format!("  ✓ {:<25} ({:.1}s)", step, start_time.elapsed().as_secs_f64() - last_elapsed));
                }
                last_elapsed = start_time.elapsed().as_secs_f64();
                last_legacy_step = Some(step.to_string());
            }
        }

        if job.state.is_terminal()
            || job.state == JobState::NeedsOperator
            || job.state == JobState::AwaitingApproval
        {
            if job.state == JobState::Succeeded {
                let total_elapsed = if has_history_receipts { last_elapsed } else { start_time.elapsed().as_secs_f64() };
                if out.format() == crate::output::Format::Text {
                    let _ = out.ok(&format!(
                        "Deployment healthy for {} (total: {:.1}s)",
                        app_name,
                        total_elapsed
                    ));
                } else {
                    let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                        "job_id": job.id,
                        "app": app_name,
                        "status": "healthy",
                        "duration_secs": total_elapsed,
                        "progress": progress,
                    }));
                    let _ = out.success(&env);
                }
                return Dispatch::Ok;
            }

            let msg = job.error.as_deref().unwrap_or("unknown error");
            if out.format() == crate::output::Format::Text {
                let _ = out.err(&format!("Deployment ended for {} ({})", app_name, job.state));
                let _ = out.text(&format!("Reason: {msg}"));
                let _ = out.text(&format!("Hint: run 'sovereign explain {}' for full structured failure report.", job.id));
            } else {
                let error = sovereign_core::error::AppError::upstream(msg.to_string());
                let env = Envelope::<serde_json::Value>::err_app(
                    AppExit::Generic,
                    serde_json::json!({"job_id": job.id, "state": job.state, "progress": progress}),
                    &error,
                    format!("deploy ended: {msg}"),
                    Some(format!("job:{}", job.id)),
                );
                let _ = out.error(&env);
            }
            return Dispatch::Err(if job.state == JobState::AwaitingApproval || job.state == JobState::NeedsOperator { AppExit::Partial } else { AppExit::Generic });
        }

        if Timestamp::now() >= until {
            let error = sovereign_core::error::AppError::Overloaded { capacity: "deployment watch timeout", retry_after_secs: 5 };
            if out.format() == crate::output::Format::Text {
                let _ = out.err("Timeout waiting for deployment to settle");
            } else {
                let env = Envelope::<serde_json::Value>::err_app(
                    AppExit::Unavailable,
                    serde_json::json!({"job_id": job_id, "progress": progress}),
                    &error,
                    "timed out waiting for deployment to settle",
                    Some(format!("job:{}", job_id)),
                );
                let _ = out.error(&env);
            }
            return Dispatch::Err(AppExit::Unavailable);
        }

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// The deploy target when `--app` is absent: the `name:` declared by
/// `<cwd>/app.yaml`, the file `sovereign init` writes. Errors carry
/// their exit class — Usage for operator-fixable input (missing or
/// invalid file), Upstream for IO failures.
fn default_app_name_in(cwd: &std::path::Path) -> Result<String, (AppExit, String)> {
    let path = cwd.join("app.yaml");
    let yaml = std::fs::read_to_string(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            (
                AppExit::Usage,
                "no --app given and no app.yaml in the current directory. \
                 Run `sovereign init` first, or pass --app <NAME>."
                    .to_string(),
            )
        } else {
            (
                AppExit::Upstream,
                format!("cannot read {}: {e}", path.display()),
            )
        }
    })?;
    crate::app_yaml::validate(&yaml)
        .map(|cfg| cfg.name)
        .map_err(|errs| {
            (
                AppExit::Usage,
                format!("{} is invalid:\n{}", path.display(), errs.join("\n")),
            )
        })
}

/// Native deploy path: extract binary from .sov archive, install systemd unit.
///
/// `strategy` rides along so a failed attempt can be *recorded* with
/// what the operator actually asked for. That pushes this to 8 args;
/// a parameter struct would obscure an intentionally thin wiring
/// layer — same policy as `commands_init::run`.
#[allow(clippy::too_many_arguments)]
async fn run_native(
    out: &Output,
    app_name: &str,
    app: &sovereign_core::domain::App,
    archive_path: Option<String>,
    native_binary: Option<String>,
    native_exec_start: Option<String>,
    strategy: Strategy,
    db_path: &std::path::Path,
) -> Dispatch {
    let archive = match archive_path {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            return err(
                out,
                AppExit::Usage,
                "native deploy requires --image <path-to.sov>",
            );
        }
    };
    if !archive.exists() {
        return err(
            out,
            AppExit::Usage,
            &format!("archive not found: {}", archive.display()),
        );
    }

    let binary_path = native_binary.unwrap_or_else(|| app_name.to_string());
    let exec_start = native_exec_start.unwrap_or_else(|| format!("./{app_name} --port {{port}}"));
    let health_path = app.health_path.as_deref().unwrap_or("/health");

    // Decrypt secrets for env injection. Build a minimal AppState
    // just for secret resolution (native deploy doesn't use RuntimePort).
    let storage = match SqliteState::open(db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
        Err(e) => {
            return err(out, AppExit::Upstream, &format!("reopen storage: {e}"));
        }
    };
    let secrets = connect::connect_secrets().await;
    // env_for_deploy needs AppState but we don't have a RuntimePort.
    // Build a minimal state with a dummy runtime (never used for native).
    let dummy_runtime: Arc<dyn RuntimePort> = Arc::new(DummyRuntime);
    let state = AppState {
        storage: storage.clone(),
        runtime: dummy_runtime,
        proxy: None,
        secrets,
        backup: None,
        native: None,
        wake: Default::default(),
        db_path: db_path.to_path_buf(),
    };
    let env = match sovereign_core::use_cases::secret::env_for_deploy(&state, app.id).await {
        Ok(e) => e,
        Err(e) => {
            return err(out, AppExit::Upstream, &format!("secret resolve: {e}"));
        }
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "deploying {} (native mode, archive={})...",
            app.name,
            archive.display()
        ));
    }

    // Open the deployment record before installing — the same
    // begin-then-work shape as `start_deploy` and the webhook's
    // native dispatch, so success and failure share one row
    // lifecycle. Input-validation failures above never reach here
    // (nothing was attempted); a record that cannot be opened aborts
    // the install, matching the docker path where `begin` is
    // mandatory.
    let dep = match storage
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref: archive.display().to_string(),
                strategy,
                triggered_by: "user:cli".to_string(),
                risk_score: None,
                job_id: None,
            },
            "cli",
        )
        .await
    {
        Ok(d) => d,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("could not begin deployment record: {e}"),
            );
        }
    };

    let isolation = storage.get_app_runtime_config(app.id).await.ok();
    match crate::native_runtime::native_deploy(
        app_name,
        &archive,
        &binary_path,
        &exec_start,
        &env,
        health_path,
        isolation,
    )
    .await
    {
        Ok(result) => {
            let url = format!("http://127.0.0.1:{}", result.port);
            // Walk + probe to a terminal state: the row must not sit
            // at `starting` forever, and "is live at" deserves a
            // verified claim. A failed probe marks the row Failed
            // and fails the command — the same contract as
            // `start_deploy`'s `wait` path.
            match finish_native_deployment(&storage, dep.id, result.port, health_path, "cli").await
            {
                Ok(_) => {
                    if out.format() == crate::output::Format::Text {
                        let _ = out.text(&format!(
                            "{} is live at {} (port={}, user={}) — recorded deployment {}",
                            app.name, url, result.port, result.user, dep.id
                        ));
                    } else {
                        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                            "app": app.name,
                            "mode": "native",
                            "port": result.port,
                            "url": url,
                            "bin_path": result.bin_path,
                            "user": result.user,
                            "deployment": dep.id,
                        }));
                        let _ = out.success(&env);
                    }
                    Dispatch::Ok
                }
                Err(reason) => err(
                    out,
                    AppExit::Upstream,
                    &format!(
                        "native deploy installed but healthcheck failed: {reason} — recorded as failed deployment {}",
                        dep.id
                    ),
                ),
            }
        }
        Err(e) => {
            // Same honesty rule as the docker path: the native
            // attempt happened, so the row opened above must move to
            // `Failed` with the reason (best-effort by contract —
            // recording never masks the original error). This is the
            // failure `record_pre_start_failure` used to open itself;
            // the row now exists before the attempt instead.
            let reason = format!("native deploy failed: {e}");
            if let Err(te) = storage
                .transition_deployment(
                    dep.id,
                    DeploymentEvent {
                        to: DeploymentStatus::Failed,
                        error: Some(reason.clone()),
                        failure: None,
                        actor: "user:cli".to_string(),
                    },
                    "cli",
                )
                .await
            {
                tracing::warn!(
                    error = %te,
                    deployment = %dep.id,
                    "native attempt recorded but the Failed transition was rejected"
                );
            }
            err(
                out,
                AppExit::Upstream,
                &format!("{reason} — recorded as failed deployment {}", dep.id),
            )
        }
    }
}

/// Record a deploy attempt that failed *before* any row existed —
/// e.g. the container runtime was unreachable, or a webhook
/// dispatcher had no executor for the app's mode. (The native path
/// opens its own row before installing — see `run_native` and the
/// webhook's `execute_native_archive` — so its failures transition
/// that row instead of coming through here.) Mirrors the use
/// case's begin → Failed transaction so every attempt is visible in
/// `rollback --list`, the dashboard, the TUI, and the audit log:
/// a failure the product cannot see is a failure the operator
/// cannot act on.
///
/// Best-effort by design — recording problems are logged and
/// swallowed so they can never mask the original deploy error.
/// Returns the recorded deployment id (`None` when even the insert
/// failed) so callers can reference it in the error message.
///
/// `pub(crate)`: the webhook dispatcher reuses this for dispatches
/// that fail before `start_deploy` can begin a row (unreachable
/// runtime, missing executor) — one recording mechanism, both entry
/// points.
pub(crate) async fn record_pre_start_failure(
    storage: &Arc<dyn StoragePort>,
    app_id: sovereign_core::domain::AppId,
    image_ref: &str,
    strategy: Strategy,
    actor: &str,
    reason: &str,
) -> Option<sovereign_core::domain::DeploymentId> {
    let dep = match storage
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: image_ref.to_string(),
                strategy,
                triggered_by: format!("user:{actor}"),
                risk_score: None,
                job_id: None,
            },
            actor,
        )
        .await
    {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(
                error = %e,
                app_id = %app_id,
                "deploy: could not open a record for the failed attempt"
            );
            return None;
        }
    };
    if let Err(e) = storage
        .transition_deployment(
            dep.id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some(reason.to_string()),
                failure: None,
                actor: format!("user:{actor}"),
            },
            actor,
        )
        .await
    {
        tracing::warn!(
            error = %e,
            deployment = %dep.id,
            "deploy: attempt recorded but the Failed transition was rejected"
        );
    } else {
        tracing::info!(
            deployment = %dep.id,
            app_id = %app_id,
            "recorded failed deploy attempt"
        );
    }
    Some(dep.id)
}

/// Walk an in-flight native deployment to a terminal state: the
/// progress chain (V0 has no distinct build/push steps for a native
/// install — same convention as `start_deploy`), then an HTTP probe
/// of the allocated port. Only a passed probe earns `Healthy`;
/// everything else ends `Failed` with the reason in `error`.
///
/// This helper performs both terminal transitions itself, so callers
/// report the outcome — they never re-transition. Returns the final
/// deployment on success; `Err(reason)` when the row ended `Failed`
/// (or could not be moved there — recording is best-effort, and the
/// returned reason says which).
///
/// `pub(crate)`: shared by the CLI's native path (`run_native`) and
/// the webhook's native dispatch — one recording mechanism, both
/// entry points.
pub(crate) async fn finish_native_deployment(
    storage: &Arc<dyn StoragePort>,
    deployment_id: sovereign_core::domain::DeploymentId,
    port: u16,
    health_path: &str,
    actor: &str,
) -> Result<sovereign_core::domain::Deployment, String> {
    // Progress walk: Pending → Building → Pushing → Starting.
    for to in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
    ] {
        let event = DeploymentEvent {
            to,
            error: None,
            failure: None,
            actor: format!("user:{actor}"),
        };
        if let Err(e) = storage
            .transition_deployment(deployment_id, event, actor)
            .await
        {
            // Force-failing is legal from every state. Best-effort:
            // a broken storage will likely reject this too, but the
            // returned reason surfaces the truth either way.
            let reason = format!("state walk to {to} failed: {e}");
            let _ = storage
                .transition_deployment(
                    deployment_id,
                    DeploymentEvent {
                        to: DeploymentStatus::Failed,
                        error: Some(reason.clone()),
                        failure: None,
                        actor: format!("user:{actor}"),
                    },
                    actor,
                )
                .await;
            return Err(reason);
        }
    }

    // Terminal decision: only a passed probe earns `Healthy`.
    let probe = sovereign_core::use_cases::health::probe_http(
        "127.0.0.1",
        port,
        health_path,
        deploy::DEFAULT_PROBE_TIMEOUT,
    )
    .await;
    if probe.ok {
        let event = DeploymentEvent {
            to: DeploymentStatus::Healthy,
            error: None,
            failure: None,
            actor: format!("user:{actor}"),
        };
        return match storage
            .transition_deployment(deployment_id, event, actor)
            .await
        {
            Ok(dep) => Ok(dep),
            Err(e) => Err(format!(
                "healthy, but the final transition was rejected: {e}"
            )),
        };
    }

    let reason = probe
        .error
        .unwrap_or_else(|| "healthcheck failed".to_string());
    if let Err(e) = storage
        .transition_deployment(
            deployment_id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some(reason.clone()),
                failure: None,
                actor: format!("user:{actor}"),
            },
            actor,
        )
        .await
    {
        tracing::warn!(
            error = %e,
            deployment = %deployment_id,
            "native attempt probed unhealthy but the Failed transition was rejected"
        );
    }
    Err(reason)
}

/// Convert the CLI's clap-derive `Strategy` enum into the core's
/// domain `Strategy` enum.
fn cli_strategy_to_core(s: crate::cli::Strategy) -> Strategy {
    match s {
        crate::cli::Strategy::BlueGreen => Strategy::BlueGreen,
        crate::cli::Strategy::Rolling => Strategy::Rolling,
        crate::cli::Strategy::Recreate => Strategy::Recreate,
    }
}

/// Re-export `connect::default_db_path` for callers that still
/// reference it as `commands_deploy::default_db_path`.
pub(crate) fn default_db_path() -> std::path::PathBuf {
    connect::default_db_path()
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

/// Placeholder runtime for native deploy (secret resolution only).
/// Never actually called — native deploy uses sovereign-systemd directly.
struct DummyRuntime;

#[async_trait::async_trait]
impl RuntimePort for DummyRuntime {
    async fn pull_image(&self, _: &str) -> Result<String, AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn create_container(
        &self,
        _: sovereign_core::ports::ContainerSpec,
    ) -> Result<String, AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn start_container(&self, _: &str) -> Result<(), AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn stop_container(&self, _: &str, _: std::time::Duration) -> Result<(), AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn remove_container(&self, _: &str) -> Result<(), AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn healthcheck(
        &self,
        _: &str,
        _: u16,
        _: &str,
        _: std::time::Duration,
    ) -> Result<sovereign_core::ports::HealthResult, AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn container_host_port(&self, _: &str, _: u16) -> Result<u16, AppError> {
        Err(AppError::internal("dummy runtime"))
    }
    async fn describe_service(
        &self,
        _: &str,
    ) -> Result<sovereign_core::ports::ServiceState, AppError> {
        Err(AppError::internal("dummy runtime"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sovereign-deploy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The `--app` help promises "defaults to the app in the current
    /// directory": an omitted `--app` resolves the `name:` declared
    /// by `./app.yaml`.
    #[test]
    fn default_app_name_reads_app_yaml() {
        let dir = fresh_dir();
        std::fs::write(
            dir.join("app.yaml"),
            "name: from-yaml\nframework: generic\nport: 8080\nhealth_path: /health\nstrategy: bluegreen\nshutdown_grace_period: 10s\n",
        )
        .unwrap();
        let got = default_app_name_in(&dir).expect("resolves");
        assert_eq!(got, "from-yaml");
    }

    /// No `--app` and no `app.yaml` is an operator mistake: Usage,
    /// with both recovery paths spelled out.
    #[test]
    fn default_app_name_missing_file_is_usage() {
        let dir = fresh_dir();
        let err = default_app_name_in(&dir).expect_err("no app.yaml");
        assert!(matches!(err.0, AppExit::Usage));
        assert!(err.1.contains("no --app"), "message: {}", err.1);
        assert!(err.1.contains("sovereign init"), "message: {}", err.1);
    }

    /// An unparsable `app.yaml` must not silently pick a name.
    #[test]
    fn default_app_name_invalid_yaml_is_usage() {
        let dir = fresh_dir();
        std::fs::write(
            dir.join("app.yaml"),
            "name: Not A Valid Name\nport: notaport\n",
        )
        .unwrap();
        let err = default_app_name_in(&dir).expect_err("invalid yaml");
        assert!(matches!(err.0, AppExit::Usage));
        assert!(err.1.contains("invalid"), "message: {}", err.1);
    }

    /// A deploy attempt that fails before any row exists (runtime
    /// unreachable, dispatch with no executor) must still leave a
    /// `Failed` row: the dashboard's
    /// Deploys pane, `rollback --list`, the TUI, and the audit log
    /// all read this table — an attempt the product cannot see is an
    /// attempt the operator cannot act on.
    #[tokio::test]
    async fn record_pre_start_failure_creates_failed_row() {
        use sovereign_core::domain::{DeploymentStatus, NewApp};

        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("sovereign.db");
        let state = SqliteState::open(&db).await.expect("open");
        let storage: Arc<dyn StoragePort> = Arc::new(state);
        let app = storage
            .create_app(
                NewApp {
                    name: "rec".into(),
                    owner: "system".into(),
                    config_yaml: "name: rec\n".into(),
                    ..Default::default()
                },
                "cli",
            )
            .await
            .expect("app");

        let id = record_pre_start_failure(
            &storage,
            app.id,
            "ghcr.io/x:v1",
            Strategy::BlueGreen,
            "cli",
            "docker unreachable: ping failed",
        )
        .await
        .expect("recorded");

        let deps = storage.list_deployments(app.id, 10).await.expect("list");
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].id, id);
        assert_eq!(deps[0].status, DeploymentStatus::Failed);
        assert_eq!(deps[0].image_ref, "ghcr.io/x:v1");
        assert_eq!(deps[0].triggered_by, "user:cli");
        assert!(
            deps[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("docker unreachable"),
            "the failure reason must survive: {:?}",
            deps[0].error
        );
    }

    /// Recording is best-effort by contract: an app id that violates
    /// the FK yields `None` (logged, not raised) so the original
    /// deploy error stays the one the operator sees.
    #[tokio::test]
    async fn record_pre_start_failure_never_panics_on_unknown_app() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("sovereign.db");
        let state = SqliteState::open(&db).await.expect("open");
        let storage: Arc<dyn StoragePort> = Arc::new(state);

        let id = record_pre_start_failure(
            &storage,
            sovereign_core::domain::AppId::generate(),
            "img:1",
            Strategy::BlueGreen,
            "cli",
            "boom",
        )
        .await;
        assert!(id.is_none(), "FK violation must yield None, not a row");
    }

    /// Shared setup for the walk/probe tests: an app with a freshly
    /// begun `Pending` row, exactly as `run_native` opens it before
    /// installing. The returned `TempDir` must outlive the storage
    /// handle, so it is part of the tuple.
    async fn pending_native_row(
        name: &str,
    ) -> (
        tempfile::TempDir,
        Arc<dyn StoragePort>,
        sovereign_core::domain::AppId,
        sovereign_core::domain::DeploymentId,
    ) {
        use sovereign_core::domain::NewApp;

        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("sovereign.db");
        let state = SqliteState::open(&db).await.expect("open");
        let storage: Arc<dyn StoragePort> = Arc::new(state);
        let app = storage
            .create_app(
                NewApp {
                    name: name.to_string(),
                    owner: "system".into(),
                    config_yaml: format!("name: {name}\n"),
                    ..Default::default()
                },
                "cli",
            )
            .await
            .expect("app");
        let dep = storage
            .begin_deployment(
                NewDeployment {
                    app_id: app.id,
                    image_ref: format!("{name}.sov"),
                    strategy: Strategy::BlueGreen,
                    triggered_by: "user:cli".to_string(),
                    risk_score: None,
                    job_id: None,
                },
                "cli",
            )
            .await
            .expect("begin");
        (dir, storage, app.id, dep.id)
    }

    /// The shared walk + probe must not leave a native row stuck at
    /// `starting`: an unreachable port ends it `Failed` with the
    /// probe's reason — the same terminal-state guarantee the docker
    /// `wait` path gives.
    #[tokio::test]
    async fn finish_native_deployment_probe_failure_marks_failed() {
        let (_dir, storage, app_id, dep_id) = pending_native_row("nat-fail").await;

        // Port 1: nothing can listen there without admin rights, so
        // the probe is refused quickly and deterministically.
        let reason = finish_native_deployment(&storage, dep_id, 1, "/health", "cli")
            .await
            .expect_err("an unreachable port cannot be healthy");
        assert!(reason.contains("http:"), "probe reason: {reason}");

        let deps = storage.list_deployments(app_id, 10).await.expect("list");
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].status, DeploymentStatus::Failed);
        assert!(
            deps[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("http:"),
            "the probe reason must survive: {:?}",
            deps[0].error
        );
        assert_eq!(deps[0].triggered_by, "user:cli");
    }

    /// The healthy path: walk + probe against a live listener lands
    /// the row terminal (`Healthy`, no error) — the shape a
    /// successful CLI native deploy now takes (previously it left no
    /// row at all).
    #[tokio::test]
    async fn finish_native_deployment_reaches_healthy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Minimal HTTP/1.1 listener answering 200 to any request.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .await;
                });
            }
        });

        let (_dir, storage, app_id, dep_id) = pending_native_row("nat-ok").await;
        let dep = finish_native_deployment(&storage, dep_id, port, "/health", "cli")
            .await
            .expect("a 200 response is healthy");
        assert_eq!(dep.status, DeploymentStatus::Healthy);

        let deps = storage.list_deployments(app_id, 10).await.expect("list");
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].status, DeploymentStatus::Healthy);
        assert!(deps[0].error.is_none(), "healthy rows carry no error");
        assert_eq!(deps[0].triggered_by, "user:cli");
    }
}
