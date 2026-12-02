// F2 (Stream B): the `sovereign notify` subcommand.
//
// Implements the `Notify { Channel { Add | List | Remove | Test } }`
// tree declared in `cli.rs`. The dispatcher in `commands.rs` calls
// `run(&cmd, out)` for every `Cmd::Notify` invocation.
//
// Storage-backed (the rows live in `notifier_channel` and
// `notifier_event` from migration 0014_notifier.sql). The Test
// subcommand actually delivers a synthetic event through the
// configured adapter so the operator can verify webhook URLs,
// bot tokens, etc. before relying on the channel in production.

use std::sync::Arc;

use sovereign_core::domain::timestamp::Timestamp;
use sovereign_core::ports::notifier::{ChannelKind, ChannelRecord, NotifyEvent, NotifySeverity};
use sovereign_core::ports::StoragePort;
use sovereign_core::state::AppState;
use sovereign_notify::Notifier;
use sovereign_storage_sqlite::SqliteState;
use uuid::Uuid;

use crate::cli::{ChannelKindArg, NotifyChannelCmd, NotifyCmd};
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

pub async fn run(cmd: &NotifyCmd, out: &Output) -> Dispatch {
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
    let state = AppState {
        storage: storage.clone(),
        runtime: sovereign_core::state::no_runtime(),
        proxy: None,
        secrets: None,
        backup: connect::connect_backup(),
        native: None,
        wake: Default::default(),
        db_path,
    };

    match cmd {
        NotifyCmd::Channel { cmd } => run_channel(&state, cmd, out).await,
    }
}

async fn run_channel(state: &AppState, cmd: &NotifyChannelCmd, out: &Output) -> Dispatch {
    match cmd {
        NotifyChannelCmd::Add {
            label,
            kind,
            config,
            disabled,
        } => run_add(state, label, *kind, config, !*disabled, out).await,
        NotifyChannelCmd::List => run_list(state, out).await,
        NotifyChannelCmd::Remove { id } => run_remove(state, id, out).await,
        NotifyChannelCmd::Test { id, title, body } => run_test(state, id, title, body, out).await,
    }
}

async fn run_add(
    state: &AppState,
    label: &str,
    kind: ChannelKindArg,
    config_json: &str,
    enabled: bool,
    out: &Output,
) -> Dispatch {
    // Parse the config blob so we fail fast on bad JSON.
    let config: serde_json::Value = match serde_json::from_str::<serde_json::Value>(config_json) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return err(
                out,
                AppExit::Usage,
                "--config must be a JSON object (e.g. '{\"url\":\"https://...\"}')",
            );
        }
        Err(e) => {
            return err(
                out,
                AppExit::Usage,
                &format!("--config is not valid JSON: {e}"),
            );
        }
    };

    // Channel-kind-specific shape validation. The adapter does the
    // deep check at send-time, but a fast-fail here gives the
    // operator a clear error before we touch the database.
    let kind_core: ChannelKind = kind.into();
    if let Err(e) = validate_config_shape(kind_core, &config) {
        return err(
            out,
            AppExit::Usage,
            &format!("invalid config for {} channel: {e}", kind_core.as_str()),
        );
    }

    let record = ChannelRecord {
        id: Uuid::new_v4(),
        label: label.to_string(),
        kind: kind_core,
        config: config.clone(),
        config_secret_ref: None,
        enabled,
        created_at: Timestamp::now(),
    };
    if let Err(e) = state.storage.create_notifier_channel(&record).await {
        return err(out, AppExit::Upstream, &format!("storage: {e}"));
    }

    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "added {} channel `{}` (id {})",
            kind_core.as_str(),
            record.label,
            record.id
        ));
    } else {
        let env = Envelope::<ChannelRecord>::ok(record);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

async fn run_list(state: &AppState, out: &Output) -> Dispatch {
    let channels = match state.storage.list_notifier_channels().await {
        Ok(v) => v,
        Err(e) => return err(out, AppExit::Upstream, &format!("storage: {e}")),
    };
    if out.format() == crate::output::Format::Text {
        if channels.is_empty() {
            let _ = out.text("no notification channels configured");
        } else {
            for c in &channels {
                let marker = if c.enabled { " " } else { "-" };
                let _ = out.text(&format!(
                    "{marker} {}  {:9}  {}  created={}",
                    c.id,
                    c.kind.as_str(),
                    c.label,
                    c.created_at
                ));
            }
        }
    } else {
        let env = Envelope::<Vec<ChannelRecord>>::ok(channels);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

async fn run_remove(state: &AppState, id_str: &str, out: &Output) -> Dispatch {
    let id = match Uuid::parse_str(id_str) {
        Ok(u) => u,
        Err(e) => {
            return err(
                out,
                AppExit::Usage,
                &format!("invalid UUID `{id_str}`: {e}"),
            )
        }
    };
    if let Err(e) = state.storage.disable_notifier_channel(id).await {
        return err(out, AppExit::Upstream, &format!("storage: {e}"));
    }
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!("disabled channel {id}"));
    } else {
        let env = Envelope::<RemovedChannel>::ok(RemovedChannel { id });
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

#[allow(clippy::default_constructed_unit_structs)]
async fn run_test(
    state: &AppState,
    id_str: &str,
    title: &str,
    body: &str,
    out: &Output,
) -> Dispatch {
    let id = match Uuid::parse_str(id_str) {
        Ok(u) => u,
        Err(e) => {
            return err(
                out,
                AppExit::Usage,
                &format!("invalid UUID `{id_str}`: {e}"),
            )
        }
    };
    let channels = match state.storage.list_notifier_channels().await {
        Ok(v) => v,
        Err(e) => return err(out, AppExit::Upstream, &format!("storage: {e}")),
    };
    let Some(channel) = channels.into_iter().find(|c| c.id == id) else {
        return err(out, AppExit::Usage, &format!("no channel with id {id}"));
    };
    let event = NotifyEvent {
        severity: NotifySeverity::Info,
        title: title.to_string(),
        body: body.to_string(),
        target: None,
        payload: serde_json::json!({"test": true}),
        ts: Timestamp::now(),
    };
    let result = Notifier::default().deliver(&channel, &event).await;

    // Persist the delivery attempt so it shows up in the event log
    // alongside real production deliveries.
    if let Err(e) = state
        .storage
        .log_notifier_delivery(
            channel.id,
            event.severity.as_str(),
            &event.title,
            &event.body,
            event.target.as_deref(),
            &result.status,
            result.error_message.as_deref(),
            result.latency_ms,
        )
        .await
    {
        // Don't fail the test command just because logging failed;
        // the delivery itself is what the operator is testing.
        tracing::warn!(error = %e, "failed to persist notifier delivery log");
    }

    if result.status == "ok" {
        if out.format() == crate::output::Format::Text {
            let _ = out.ok(&format!(
                "delivered to `{}` ({}) in {} ms",
                channel.label,
                channel.kind.as_str(),
                result.latency_ms
            ));
        } else {
            let env = Envelope::<TestResult>::ok(TestResult {
                channel_id: channel.id,
                status: result.status,
                latency_ms: result.latency_ms,
                error_message: None,
            });
            let _ = out.success(&env);
        }
        Dispatch::Ok
    } else {
        let msg = result.error_message.clone().unwrap_or_default();
        if out.format() == crate::output::Format::Text {
            let _ = out.err(&format!("delivery to `{}` failed: {msg}", channel.label));
        } else {
            let env = Envelope::<TestResult>::ok(TestResult {
                channel_id: channel.id,
                status: result.status,
                latency_ms: result.latency_ms,
                error_message: Some(msg),
            });
            let _ = out.success(&env);
        }
        // Exit 0: the test command itself succeeded; the channel
        // reported an upstream error which is shown in the output.
        Dispatch::Ok
    }
}

#[derive(serde::Serialize)]
struct RemovedChannel {
    id: Uuid,
}

#[derive(serde::Serialize)]
struct TestResult {
    channel_id: Uuid,
    status: String,
    latency_ms: i64,
    error_message: Option<String>,
}

/// Cheap shape validation per channel kind. The adapter does the
/// real network call at send-time, but this catches typos at add-time.
///
/// The required keys below match the `#[derive(Deserialize)]` structs
/// in `sovereign_notify::channels`. `webhook_url` and `url` are both
/// accepted for `Slack`/`Discord` (alias); same for `smtp_host` /
/// `smtp_url` on `Email`. The `to` field on `Email` must be a JSON
/// array of strings (the adapter deserializes it as `Vec<String>`).
fn validate_config_shape(kind: ChannelKind, config: &serde_json::Value) -> Result<(), String> {
    let obj = config.as_object().expect("checked above");
    let str_field = |k: &str| -> Result<(), String> {
        match obj.get(k) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => Ok(()),
            Some(_) => Err(format!("`{k}` must be a non-empty string")),
            None => Err(format!("missing required `{k}` field")),
        }
    };
    let int_field = |k: &str| -> Result<(), String> {
        match obj.get(k) {
            Some(serde_json::Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(()),
            Some(_) => Err(format!("`{k}` must be an integer")),
            None => Err(format!("missing required `{k}` field")),
        }
    };
    let str_array_field = |k: &str| -> Result<(), String> {
        match obj.get(k) {
            Some(serde_json::Value::Array(a)) if !a.is_empty() => {
                if a.iter().all(|v| v.is_string()) {
                    Ok(())
                } else {
                    Err(format!("`{k}` must be an array of strings"))
                }
            }
            Some(_) => Err(format!("`{k}` must be a non-empty array of strings")),
            None => Err(format!("missing required `{k}` field")),
        }
    };
    match kind {
        ChannelKind::Log => Ok(()),
        ChannelKind::Webhook => str_field("url"),
        ChannelKind::Slack => {
            // Accept either `url` (canonical) or `webhook_url` (alias).
            str_field("url").or_else(|_| str_field("webhook_url"))
        }
        ChannelKind::Discord => str_field("url").or_else(|_| str_field("webhook_url")),
        ChannelKind::Telegram => {
            str_field("bot_token")?;
            int_field("chat_id")
        }
        ChannelKind::Email => {
            // Accept either `smtp_url` (canonical) or `smtp_host` (alias).
            // Note: the adapter also accepts `smtp_host` as an alias.
            str_field("smtp_url").or_else(|_| str_field("smtp_host"))?;
            str_field("from")?;
            str_array_field("to")
        }
        ChannelKind::Pagerduty => str_field("routing_key"),
        ChannelKind::Opsgenie => str_field("api_key"),
        ChannelKind::Signal => {
            str_field("rpc_url")?;
            str_field("recipient")
        }
        ChannelKind::Ntfy => str_field("topic"),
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
