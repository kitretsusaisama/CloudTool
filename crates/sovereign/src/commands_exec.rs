// `sovereign exec` — execute command non-interactively in an app container.

use std::sync::Arc;
use std::time::Duration;

use sovereign_core::ports::{ExecOptions, StoragePort};
use sovereign_core::state::{AppState, WakeHandles};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::Cmd;
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::Output;

#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let (app_name, timeout_secs, json, argv) = match cmd {
        Cmd::Exec {
            app,
            timeout,
            json,
            argv,
        } => (app.clone(), *timeout, *json, argv.clone()),
        _ => return Dispatch::Err(AppExit::Generic),
    };

    if std::env::var("SOVEREIGN_ALLOW_EXEC").as_deref() != Ok("1") {
        let _ = out.err("error: exec is disabled (code=exec_disabled). Set SOVEREIGN_ALLOW_EXEC=1 to enable.");
        return Dispatch::Err(AppExit::Generic);
    }

    if argv.is_empty() {
        let _ = out.err("error: command to execute must be specified after `--`");
        return Dispatch::Err(AppExit::Usage);
    }

    let db_path = connect::default_db_path();
    let storage = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
        Err(e) => {
            let _ = out.err(&format!(
                "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                db_path.display()
            ));
            return Dispatch::Err(AppExit::Upstream);
        }
    };

    let app = match storage.get_app_by_name(&app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            let _ = out.err(&format!("no app named `{app_name}`."));
            return Dispatch::Err(AppExit::Usage);
        }
        Err(e) => {
            let _ = out.err(&format!("storage error: {e}"));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    if app.deploy_mode == sovereign_core::domain::DeployMode::Native {
        let _ = out.err("error: exec is unsupported for native deployments (code=exec_unsupported)");
        return Dispatch::Err(AppExit::Unavailable);
    }

    let runtime = match connect::connect_runtime().await {
        Ok(rt) => rt,
        Err(e) => {
            let _ = out.err(&format!("runtime error: {e}"));
            return Dispatch::Err(AppExit::Upstream);
        }
    };

    let secrets = connect::connect_secrets().await;
    let proxy = connect::connect_proxy(&storage).await;

    let native = Some(Arc::new(crate::native_runtime::NativeRuntime::new())
        as Arc<dyn sovereign_core::ports::SystemdNativePort>);

    let state = AppState {
        storage,
        runtime,
        proxy,
        secrets,
        backup: None,
        native,
        wake: WakeHandles::default(),
        db_path,
    };

    let opts = ExecOptions {
        timeout: Duration::from_secs(timeout_secs.clamp(1, 300) as u64),
        max_output: 64 * 1024,
    };

    match sovereign_core::use_cases::exec::exec_in_app(&state, app.id, "operator", argv, opts).await {
        Ok(res) => {
            if json {
                let obj = serde_json::json!({
                    "exit_code": res.exit_code,
                    "stdout": res.stdout,
                    "stderr": res.stderr,
                    "stdout_truncated": res.stdout_truncated,
                    "stderr_truncated": res.stderr_truncated,
                    "duration_ms": res.duration_ms,
                });
                if let Ok(s) = serde_json::to_string(&obj) {
                    let _ = out.text(&s);
                }
                if res.exit_code != 0 {
                    return Dispatch::Err(AppExit::Generic);
                }
            } else {
                if !res.stdout.is_empty() {
                    let _ = out.text(&res.stdout);
                }
                if !res.stderr.is_empty() {
                    let _ = out.err(&res.stderr);
                }
                if res.exit_code != 0 {
                    let _ = out.err(&format!("command exited with status {}", res.exit_code));
                    return Dispatch::Err(AppExit::Generic);
                }
            }
            Dispatch::Ok
        }
        Err(e) => {
            let _ = out.err(&format!("exec error: {e}"));
            Dispatch::Err(AppExit::Generic)
        }
    }
}

