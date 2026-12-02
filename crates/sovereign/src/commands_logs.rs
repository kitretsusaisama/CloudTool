// `sovereign logs` — stream logs from a running app.
//
// For Docker mode: streams container logs via bollard.
// For native mode: tails the systemd journal (journalctl -u sovereign-<app>).
// Dynamic secret redaction applies across both modes.

use std::sync::Arc;

use futures::StreamExt;
use sovereign_core::domain::DeployMode;
use sovereign_core::ports::{LogOptions, StoragePort, Stream};
use sovereign_core::state::{AppState, WakeHandles};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::Cmd;
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::Output;

pub fn parse_since(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(ts) = s.parse::<i64>() {
        return (ts >= 0).then_some(ts);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        let timestamp = dt.timestamp();
        return (timestamp >= 0).then_some(timestamp);
    }
    // Relative duration (e.g. 10s, 5m, 2h, 1d), with checked arithmetic.
    let (number, multiplier) = if let Some(n) = s.strip_suffix('s') {
        (n, 1i64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60i64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600i64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400i64)
    } else {
        return None;
    };
    let amount = number.parse::<i64>().ok()?;
    if amount < 0 {
        return None;
    }
    let delta = amount.checked_mul(multiplier)?;
    chrono::Utc::now().timestamp().checked_sub(delta)
}

#[instrument(skip(out))]
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let (app_name, tail, follow, since_raw, grep, json, timestamps) = match cmd {
        Cmd::Logs {
            app,
            tail,
            follow,
            since,
            grep,
            json,
            timestamps,
            no_timestamps,
        } => (
            app.clone(),
            *tail,
            *follow,
            since.clone(),
            grep.clone(),
            *json,
            *timestamps && !*no_timestamps,
        ),
        _ => return Dispatch::Err(AppExit::Generic),
    };

    let since = if let Some(raw) = since_raw {
        match parse_since(&raw) {
            Some(ts) => Some(ts),
            None => {
                let _ = out.err(&format!(
                    "invalid --since argument `{raw}`: expected unix timestamp, RFC3339, or duration (e.g. 10m, 1h)"
                ));
                return Dispatch::Err(AppExit::Usage);
            }
        }
    } else {
        None
    };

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

    // Native journal access must not require a Docker daemon. The no-op
    // runtime is deliberately installed only for this Native-only use case;
    // the logs use case dispatches to SystemdNativePort and never calls it.
    let deployment = match storage.get_current_deployment(app.id).await {
        Ok(deployment) => deployment,
        Err(error) => {
            let _ = out.err(&format!("cannot resolve current deployment: {error}"));
            return Dispatch::Err(AppExit::Upstream);
        }
    };
    let requires_local_runtime = app.deploy_mode != DeployMode::Native
        && deployment.as_ref().is_some_and(|deployment| deployment.target_server.is_none());
    let runtime = if requires_local_runtime {
        match connect::connect_runtime().await {
            Ok(rt) => rt,
            Err(e) => {
                let _ = out.err(&format!("runtime error: {e}"));
                return Dispatch::Err(AppExit::Upstream);
            }
        }
    } else {
        // Native and remote log requests must not require a local Docker
        // daemon. The use case either dispatches the native journal or
        // returns the explicit remote-command-ledger limitation.
        sovereign_core::state::no_runtime()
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

    let opts = LogOptions {
        tail,
        follow,
        since,
        grep,
    };

    let mut stream = match sovereign_core::use_cases::logs::open_logs(&state, app.id, "operator", opts).await {
        Ok(s) => s,
        Err(e) => {
            let _ = out.err(&format!("error opening logs: {e}"));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    while let Some(line_res) = stream.next().await {
        match line_res {
            Ok(line) => {
                if json {
                    let obj = serde_json::json!({
                        "ts": line.ts,
                        "stream": line.stream.to_string(),
                        "line": line.line,
                    });
                    if let Ok(json_str) = serde_json::to_string(&obj) {
                        let _ = out.text(&json_str);
                    }
                } else {
                    let formatted = if timestamps {
                        if let Some(ts) = line.ts {
                            if let Some(dt) = chrono::DateTime::from_timestamp(ts, 0) {
                                format!("[{}] {}", dt.to_rfc3339(), line.line)
                            } else {
                                format!("[{ts}] {}", line.line)
                            }
                        } else {
                            line.line.clone()
                        }
                    } else {
                        line.line.clone()
                    };

                    if line.stream == Stream::Stderr {
                        let _ = out.err(&formatted);
                    } else {
                        let _ = out.text(&formatted);
                    }
                }
            }
            Err(e) => {
                let _ = out.err(&format!("log stream error: {e}"));
                break;
            }
        }
    }

    Dispatch::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_since_formats() {
        assert_eq!(parse_since("1730000000"), Some(1730000000));
        assert!(parse_since("2026-01-01T00:00:00Z").is_some());
        assert!(parse_since("10m").is_some());
        assert!(parse_since("2h").is_some());
        assert!(parse_since("1d").is_some());
        assert!(parse_since("invalid").is_none());
    }
}
