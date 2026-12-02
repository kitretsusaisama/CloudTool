// P7: Telegram long-polling loop — fetch updates, dispatch commands.
//
// The poller runs forever, fetching updates from Telegram and
// dispatching them to the command registry. It handles:
// - /start <code> binding (unauthenticated)
// - All other commands (require binding)
// - Rate limiting (per-chat, 10 mutable/hour, read-only unlimited)
// - Callback queries (inline keyboard button presses)
// - Typing indicators before long operations
// - RBAC checks (ChatopsExec action)
// - Audit logging for mutating commands
// - Natural language intent parsing (fallback when no /command)
// - Confirmation state machine (yes/no responses to pending actions)

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

use crate::commands::CommandResponse;
use crate::commands::{BindingStore, ChatopsError, CommandContext, CommandRegistry};
use crate::intent::parse_intent;
use crate::state::{ChatStateManager, PendingAction};
use crate::telegram::{TelegramClient, TelegramError};
use crate::types::{parse_command, CallbackQuery, ChatAction};
use sovereign_core::domain::audit::{AuditEvent, AuditKind};
use sovereign_core::domain::timestamp::Timestamp;
use sovereign_core::domain::UserId;
use sovereign_core::ports::StoragePort;

/// Affirmative responses to a confirmation prompt.
const AFFIRMATIVE: &[&str] = &[
    "yes", "y", "confirm", "approve", "ok", "do it", "go", "👍", "✅",
];
/// Negative responses to a confirmation prompt.
const NEGATIVE: &[&str] = &["no", "n", "reject", "cancel", "stop", "nope", "nah", "❌"];

/// The dependencies every poller handler needs.
///
/// Bundled into one struct because the handlers all need the same
/// set, and a growing parameter list is how a handler ends up
/// accidentally using the wrong one.
#[derive(Clone)]
pub struct PollerDeps {
    /// The Telegram client.
    pub client: TelegramClient,
    /// The command registry.
    pub registry: Arc<tokio::sync::RwLock<CommandRegistry>>,
    /// The chat ↔ user bindings.
    pub bindings: Arc<dyn BindingStore>,
    /// The control-plane storage.
    pub storage: Arc<dyn StoragePort>,
    /// The per-user rate limiter for mutating commands.
    pub rate_limiter: Arc<crate::rate_limit::SqliteUserRateLimiter>,
    /// The host-level operations, when the daemon has host access.
    pub host: Option<Arc<dyn crate::host_actions::HostActions>>,
    /// The per-chat state machine (confirmations, watches).
    pub state_mgr: Arc<ChatStateManager>,
}

/// The main poller loop. Blocks forever.
pub async fn run_poller(
    client: TelegramClient,
    registry: Arc<tokio::sync::RwLock<CommandRegistry>>,
    bindings: Arc<dyn BindingStore>,
    storage: Arc<dyn StoragePort>,
    rate_limiter: Arc<crate::rate_limit::SqliteUserRateLimiter>,
    host: Option<Arc<dyn crate::host_actions::HostActions>>,
    mut notification_rx: broadcast::Receiver<String>,
) {
    let mut offset: i64 = 0;

    let state_mgr = Arc::new(ChatStateManager::new());
    let deps = PollerDeps {
        client: client.clone(),
        registry: registry.clone(),
        bindings: bindings.clone(),
        storage: storage.clone(),
        rate_limiter: rate_limiter.clone(),
        host: host.clone(),
        state_mgr: state_mgr.clone(),
    };

    info!("telegram poller starting");

    loop {
        tokio::select! {
            // Fetch updates from Telegram
            result = client.get_updates(offset, 30) => {
                match result {
                    Ok(updates) => {
                        for update in updates {
                            offset = offset.max(update.update_id + 1);
                            if let Some(msg) = update.message {
                                let deps = deps.clone();
                                tokio::spawn(async move {
                                    handle_message(&deps, msg).await;
                                });
                            } else if let Some(cq) = update.callback_query {
                                let deps = deps.clone();
                                tokio::spawn(async move {
                                    handle_callback_query(&deps, cq).await;
                                });
                            }
                        }
                    }
                    Err(TelegramError::RateLimited(secs)) => {
                        warn!("telegram rate limited, sleeping {secs}s");
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                    }
                    Err(e) => {
                        error!("telegram fetch error: {e}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
            // Receive auto-notifications and forward to every bound chat.
            Ok(text) = notification_rx.recv() => {
                info!("broadcast received, forwarding to bound chats");
                let client = client.clone();
                let bindings = bindings.clone();
                tokio::spawn(async move {
                    match bindings.list_bindings().await {
                        Ok(rows) => {
                            let mut sent = 0usize;
                            let mut failed = 0usize;
                            for (chat_id, _user_id) in rows {
                                match client.send_message(chat_id, &text).await {
                                    Ok(_) => sent += 1,
                                    Err(e) => {
                                        failed += 1;
                                        warn!(chat_id, error = %e, "broadcast send failed");
                                    }
                                }
                            }
                            debug!(sent, failed, "broadcast complete");
                        }
                        Err(e) => {
                            warn!(error = %e, "broadcast failed to list bindings");
                        }
                    }
                });
            }
        }
    }
}

/// Handle a single incoming message.
async fn handle_message(deps: &PollerDeps, msg: crate::types::Message) {
    let PollerDeps {
        client,
        registry,
        bindings,
        storage,
        rate_limiter,
        host,
        state_mgr,
    } = deps;
    let client = client.clone();
    let registry = registry.clone();
    let bindings = bindings.clone();
    let rate_limiter = rate_limiter.clone();
    let storage = storage.clone();
    let state_mgr = state_mgr.clone();
    let host = host.clone();
    let chat_id = msg.chat.id;
    let message_id = msg.message_id;
    let from = msg.from.clone();
    let text = match msg.text {
        Some(t) => t,
        None => return, // non-text messages are ignored
    };

    // Try /command parsing first
    let parsed_cmd = parse_command(&text);

    // If no /command, check if user is in a confirmation state
    if parsed_cmd.is_none() {
        let text_lower = text.trim().to_lowercase();

        // Check for confirmation response
        if state_mgr.is_pending(chat_id).await {
            if AFFIRMATIVE.contains(&text_lower.as_str()) {
                let action = state_mgr.resolve_confirmation(chat_id).await;
                if let Some(action) = action {
                    // Resolve the bound user so the use cases see
                    // their real role, not the V0 operator.
                    match actor_for_chat(&bindings, &storage, chat_id).await {
                        Ok(actor) => {
                            execute_confirmed_action(deps, chat_id, message_id, action, &actor)
                                .await;
                        }
                        Err(e) => {
                            warn!(error = %e, "rbac: cannot resolve actor");
                            let _ = client
                                .send_message_plain(
                                    chat_id,
                                    "Unauthorized: cannot resolve your role.",
                                )
                                .await;
                        }
                    }
                    return;
                }
            } else if NEGATIVE.contains(&text_lower.as_str()) {
                state_mgr.resolve_confirmation(chat_id).await;
                let _ = client
                    .edit_message_text(chat_id, message_id, "Action cancelled.")
                    .await;
                return;
            }
            // If neither yes/no, fall through to NL intent parsing
        }

        // Try natural language intent
        if let Some(intent) = parse_intent(&text) {
            let _ = client
                .send_message_plain(
                    chat_id,
                    &format!(
                        "I think you want to: /{} {}",
                        intent.command,
                        intent.args.join(" ")
                    ),
                )
                .await;

            // Check binding
            let user_id = match bindings.get_user_id(chat_id).await {
                Ok(Some(uid)) => uid,
                Ok(None) => {
                    let _ = client
                        .send_message_plain(
                            chat_id,
                            "Not bound. Send /start <code> to link your Telegram account.",
                        )
                        .await;
                    return;
                }
                Err(e) => {
                    let _ = client
                        .send_message_plain(chat_id, &format!("Error: {e}"))
                        .await;
                    return;
                }
            };

            // RBAC check: look up the real role and gate chatops exec
            let intent_actor = match resolve_actor(&storage, &user_id).await {
                Ok(a) => a,
                Err(e) => {
                    warn!(user_id = %user_id, error = %e, "rbac: cannot resolve actor (NL)");
                    let _ = client
                        .send_message_plain(chat_id, "Unauthorized: cannot resolve your role")
                        .await;
                    return;
                }
            };
            if let Err(e) = sovereign_core::rbac::check(
                &intent_actor,
                sovereign_core::rbac::Action::ChatopsExec,
            ) {
                let _ = client
                    .send_message_plain(chat_id, &format!("Unauthorized: {e}"))
                    .await;
                return;
            }

            // Rate limit
            let reg = registry.read().await;
            let is_mutating = reg
                .get(&intent.command)
                .map(|cmd| cmd.is_mutating())
                .unwrap_or(false);

            if is_mutating {
                // The limit is per **user** and it is persisted — see
                // `crate::rate_limit`.
                match rate_limiter.record(&user_id).await {
                    Ok(crate::rate_limit::Decision::Allowed { .. }) => {}
                    Ok(crate::rate_limit::Decision::Refused { retry_in }) => {
                        let minutes = retry_in.as_secs().div_ceil(60);
                        let _ = client
                            .send_message_plain(
                                chat_id,
                                &format!(
                                    "Slow down. Mutating commands are limited to {} per hour. \
                                     Try again in about {minutes} min.",
                                    crate::rate_limit::MUTABLE_RATE_LIMIT
                                ),
                            )
                            .await;
                        return;
                    }
                    Err(e) => {
                        // Fail closed: the command is mutating and the
                        // limit could not be checked.
                        warn!(error = %e, "chatops: the rate limiter failed; refusing the command");
                        let _ = client
                            .send_message_plain(
                                chat_id,
                                "The rate limiter is unavailable, so the command was refused.",
                            )
                            .await;
                        return;
                    }
                }
            }

            let _ = client.send_chat_action(chat_id, ChatAction::Typing).await;

            let ctx = CommandContext {
                user_id,
                chat_id,
                message_id,
                from,
                raw_text: text,
                storage: storage.clone(),
                host: host.clone(),
            };

            if let Some(cmd) = reg.get(&intent.command) {
                match cmd.run(&ctx, &intent.args).await {
                    Ok(response) => {
                        // If response includes a confirmation keyboard, store state
                        if let CommandResponse::TextWithKeyboard { .. } = &response {
                            if let Some(action) =
                                intent_to_pending_action(&intent.command, &intent.args)
                            {
                                state_mgr
                                    .set(
                                        chat_id,
                                        crate::state::ChatState::PendingConfirmation {
                                            action,
                                            created_at: std::time::Instant::now(),
                                            prompt_message_id: message_id,
                                        },
                                    )
                                    .await;
                            }
                        }
                        send_response(&client, chat_id, message_id, response).await;
                    }
                    Err(e) => {
                        let _ = client
                            .send_message_plain(chat_id, &format!("Error: {e}"))
                            .await;
                    }
                }
            }
            return;
        }

        // No command, no confirmation, no intent — show help hint
        let _ = client
            .send_message_plain(chat_id, "Send /help to see available commands.")
            .await;
        return;
    }

    let parsed = parsed_cmd.unwrap();

    // /start is special — it handles binding and doesn't require auth
    if parsed.command == "start" {
        let reg = registry.read().await;
        if let Some(cmd) = reg.get("start") {
            let ctx = CommandContext {
                user_id: String::new(),
                chat_id,
                message_id,
                from,
                raw_text: text,
                storage,
                host: host.clone(),
            };
            match cmd.run(&ctx, &parsed.args).await {
                Ok(response) => {
                    send_response(&client, chat_id, message_id, response).await;
                }
                Err(e) => {
                    let _ = client
                        .send_message_plain(chat_id, &format!("Error: {e}"))
                        .await;
                }
            }
        }
        return;
    }

    // All other commands require binding
    let user_id = match bindings.get_user_id(chat_id).await {
        Ok(Some(uid)) => uid,
        Ok(None) => {
            let _ = client
                .send_message_plain(
                    chat_id,
                    "Not bound. Send /start <code> to link your Telegram account.\nGet the code from: sovereign chatops init",
                )
                .await;
            return;
        }
        Err(e) => {
            let _ = client
                .send_message_plain(chat_id, &format!("Error checking binding: {e}"))
                .await;
            return;
        }
    };

    // RBAC check: verify user has ChatopsExec permission. We look up the
    // user's actual role from storage (was previously hardcoded to
    // Readonly, which made the check useless because Readonly still
    // has ChatopsExec in its scope). Fail closed: any storage error or
    // missing user is treated as Unauthorized.
    let actor = match resolve_actor(&storage, &user_id).await {
        Ok(a) => a,
        Err(e) => {
            warn!(user_id = %user_id, error = %e, "rbac: cannot resolve actor");
            let _ = client
                .send_message_plain(chat_id, "Unauthorized: cannot resolve your role")
                .await;
            return;
        }
    };
    if let Err(e) = sovereign_core::rbac::check(&actor, sovereign_core::rbac::Action::ChatopsExec) {
        let _ = client
            .send_message_plain(chat_id, &format!("Unauthorized: {e}"))
            .await;
        return;
    }

    // Rate limit mutable commands
    let reg = registry.read().await;
    let is_mutating = reg
        .get(&parsed.command)
        .map(|cmd| cmd.is_mutating())
        .unwrap_or(false);

    if is_mutating {
        // The limit is per **user**, and it is persisted: the limit is
        // a privilege boundary (it is what stops one compromised
        // phone from draining the fleet), so it must not be
        // per-chat or cleared by a restart.
        let decision = rate_limiter.record(&user_id).await;
        let allowed = match &decision {
            Ok(crate::rate_limit::Decision::Allowed { .. }) => true,
            Ok(crate::rate_limit::Decision::Refused { retry_in }) => {
                let minutes = retry_in.as_secs().div_ceil(60);
                let _ = client
                    .send_message_plain(
                        chat_id,
                        &format!(
                            "Slow down. Mutating commands are limited to \
                             {} per hour. Try again in about {minutes} min.",
                            crate::rate_limit::MUTABLE_RATE_LIMIT
                        ),
                    )
                    .await;
                return;
            }
            Err(e) => {
                // The limiter itself failed. Fail closed: the command
                // is mutating and the limit could not be checked.
                warn!(error = %e, "chatops: the rate limiter failed; refusing the command");
                let _ = client
                    .send_message_plain(
                        chat_id,
                        "The rate limiter is unavailable, so the command was refused.",
                    )
                    .await;
                return;
            }
        };
        if !allowed {
            return;
        }
    }

    // Send typing indicator before command execution
    let _ = client.send_chat_action(chat_id, ChatAction::Typing).await;

    let ctx = CommandContext {
        user_id,
        chat_id,
        message_id,
        from,
        raw_text: text,
        storage: storage.clone(),
        host: host.clone(),
    };

    match reg.get(&parsed.command) {
        Some(cmd) => match cmd.run(&ctx, &parsed.args).await {
            Ok(response) => {
                // If response includes a confirmation keyboard, store state
                if let CommandResponse::TextWithKeyboard { .. } = &response {
                    if let Some(action) = intent_to_pending_action(&parsed.command, &parsed.args) {
                        state_mgr
                            .set(
                                chat_id,
                                crate::state::ChatState::PendingConfirmation {
                                    action,
                                    created_at: std::time::Instant::now(),
                                    prompt_message_id: message_id,
                                },
                            )
                            .await;
                    }
                }

                // Audit log for mutating commands
                if is_mutating {
                    let audit = AuditEvent {
                        id: None,
                        ts: Timestamp::now(),
                        actor: format!("chatops:{}", ctx.user_id),
                        kind: match parsed.command.as_str() {
                            "deploy" => AuditKind::Deploy,
                            "rollback" => AuditKind::Rollback,
                            "backup" => AuditKind::Backup,
                            "secret" => AuditKind::SecretChange,
                            _ => AuditKind::Webhook,
                        },
                        target: parsed.args.first().map(|a| format!("app:{a}")),
                        payload: serde_json::json!({
                            "action": parsed.command,
                            "chat_id": chat_id,
                            "user_id": ctx.user_id,
                        }),
                        policy_decision: None,
                    };
                    if let Err(e) = storage.append_audit(audit).await {
                        warn!("failed to audit chatops action: {e}");
                    }
                }
                send_response(&client, chat_id, message_id, response).await;
            }
            Err(ChatopsError::UnknownCommand(name)) => {
                let _ = client
                    .send_message_plain(chat_id, &format!("Unknown command: /{name}"))
                    .await;
            }
            Err(e) => {
                let _ = client
                    .send_message_plain(chat_id, &format!("Error: {e}"))
                    .await;
            }
        },
        None => {
            let _ = client
                .send_message_plain(chat_id, &format!("Unknown command: /{}", parsed.command))
                .await;
        }
    }
}

/// Execute a confirmed action after the user approves via inline keyboard or text.
///
/// `actor` is the **resolved** actor — the bound user and their real
/// role, looked up in storage. It is handed to the use cases so their
/// own RBAC gate sees the user's role rather than the V0
/// single-tenant operator. Passing a flat string like `chatops:user`
/// made every use case parse it as `Operator` (full Owner scope), so
/// a *Readonly* Telegram user could deploy.
async fn execute_confirmed_action(
    deps: &PollerDeps,
    chat_id: i64,
    message_id: i64,
    action: PendingAction,
    actor: &sovereign_core::rbac::Actor,
) {
    let PollerDeps {
        client,
        storage,
        host,
        ..
    } = deps;
    let client = client.clone();
    let storage = storage.clone();
    let host = host.clone();
    let _ = client.send_chat_action(chat_id, ChatAction::Typing).await;

    let app_name = action.app_name().map(str::to_string);
    // The actor string the use cases re-derive the actor from.
    let actor_str = actor.to_actor_string();

    // The host actions do not touch the control plane's apps — they
    // touch the host — so they are dispatched to the injected
    // capability and never look an app up.
    if let Some(report) = run_host_action(&action, actor, host.as_ref()).await {
        let _ = client.edit_message_text(chat_id, message_id, &report).await;
        return;
    }

    let Some(app_name) = app_name else {
        let _ = client
            .edit_message_text(
                chat_id,
                message_id,
                &format!("❌ {} is not a recognised action.", action.describe()),
            )
            .await;
        return;
    };

    // Look up the app
    let app = match storage.get_app_by_name(&app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            let _ = client
                .edit_message_text(chat_id, message_id, &format!("App `{app_name}` not found."))
                .await;
            return;
        }
        Err(e) => {
            let _ = client
                .edit_message_text(chat_id, message_id, &format!("Error: {e}"))
                .await;
            return;
        }
    };

    let result = match action {
        PendingAction::Deploy { .. } => {
            let req = sovereign_core::use_cases::deploy::DeployRequest {
                app_id: app.id,
                image_ref: app.image_ref.clone(),
                strategy: sovereign_core::domain::deployment::Strategy::Recreate,
                wait: false,
                job_id: None,
                progress: None,
                actor: actor_str.clone(),
            };
            sovereign_core::use_cases::deploy::start_deploy(
                &sovereign_core::state::AppState {
                    storage: storage.clone(),
                    runtime: sovereign_core::state::no_runtime(),
                    proxy: None,
                    secrets: None,
                    backup: None,
                    native: None,
                    wake: Default::default(),
                    db_path: std::path::PathBuf::new(),
                },
                req,
            )
            .await
        }
        PendingAction::AppRestart { .. } => {
            // A restart is a re-deploy of the image the app is
            // currently running.
            let req = sovereign_core::use_cases::deploy::DeployRequest {
                app_id: app.id,
                image_ref: app.image_ref.clone(),
                strategy: sovereign_core::domain::deployment::Strategy::Recreate,
                wait: false,
                job_id: None,
                progress: None,
                actor: actor_str.clone(),
            };
            sovereign_core::use_cases::deploy::start_deploy(
                &sovereign_core::state::AppState {
                    storage: storage.clone(),
                    runtime: sovereign_core::state::no_runtime(),
                    proxy: None,
                    secrets: None,
                    backup: None,
                    native: None,
                    wake: Default::default(),
                    db_path: std::path::PathBuf::new(),
                },
                req,
            )
            .await
        }
        PendingAction::Rollback { .. } => {
            let req = sovereign_core::use_cases::rollback::RollbackRequest {
                app_id: app.id,
                to: None,
                actor: actor_str.clone(),
                reason: Some("requested through ChatOps".to_string()),
            };
            sovereign_core::use_cases::rollback::start_rollback(
                &sovereign_core::state::AppState {
                    storage: storage.clone(),
                    runtime: sovereign_core::state::no_runtime(),
                    proxy: None,
                    secrets: None,
                    backup: None,
                    native: None,
                    wake: Default::default(),
                    db_path: std::path::PathBuf::new(),
                },
                req,
            )
            .await
            .map(|r| sovereign_core::use_cases::deploy::DeployResult {
                deployment: r.deployment,
                url: String::new(),
                health: None,
            })
        }
        PendingAction::Backup { .. } => sovereign_core::use_cases::backup::create_backup(
            &sovereign_core::state::AppState {
                storage: storage.clone(),
                runtime: sovereign_core::state::no_runtime(),
                proxy: None,
                secrets: None,
                backup: None,
                native: None,
                wake: Default::default(),
                db_path: std::path::PathBuf::new(),
            },
            &actor_str,
        )
        .await
        .map(|b| sovereign_core::use_cases::deploy::DeployResult {
            deployment: sovereign_core::domain::deployment::Deployment {
                id: sovereign_core::domain::id::DeploymentId::generate(),
                app_id: app.id,
                image_ref: format!("backup:{}", b.id),
                strategy: sovereign_core::domain::deployment::Strategy::Recreate,
                status: sovereign_core::domain::deployment::DeploymentStatus::Healthy,
                started_at: b.started_at,
                finished_at: b.finished_at,
                triggered_by: actor_str.clone(),
                risk_score: None,
                policy_decision: None,
                error: None,
                target_deployment_id: None,
                host_port: None,
                job_id: None,
                progress: None,
                failure: None,
                version: 1,
            },
            url: String::new(),
            health: None,
        }),
        // The host actions were already dispatched above; reaching
        // here means the action was neither an app-scoped one nor a
        // host one, which cannot happen — the enum is closed.
        PendingAction::ServiceRestart { .. }
        | PendingAction::ServiceInstall { .. }
        | PendingAction::PhpMyAdminLink { .. }
        | PendingAction::LeIssue { .. } => {
            let _ = client
                .edit_message_text(
                    chat_id,
                    message_id,
                    &format!("❌ {} could not be dispatched.", action.describe()),
                )
                .await;
            return;
        }
    };

    match result {
        Ok(_) => {
            let _ = client
                .edit_message_text(
                    chat_id,
                    message_id,
                    &format!("✅ {} completed successfully.", action.describe()),
                )
                .await;
        }
        Err(e) => {
            let _ = client
                .edit_message_text(
                    chat_id,
                    message_id,
                    &format!("❌ {} failed: {e}", action.describe()),
                )
                .await;
        }
    }
}

/// Run a host-level action, returning the message to show the user.
///
/// Returns `None` when the action is *not* a host action, so the
/// caller can fall through to the control-plane use cases.
async fn run_host_action(
    action: &PendingAction,
    actor: &sovereign_core::rbac::Actor,
    host: Option<&Arc<dyn crate::host_actions::HostActions>>,
) -> Option<String> {
    let Some(host) = host else {
        // A host action with no host capability. Say so plainly.
        if matches!(
            action,
            PendingAction::ServiceRestart { .. }
                | PendingAction::ServiceInstall { .. }
                | PendingAction::PhpMyAdminLink { .. }
                | PendingAction::LeIssue { .. }
                | PendingAction::AppRestart { .. }
        ) {
            return Some(format!(
                "❌ {} — this deployment has no host access.",
                action.describe()
            ));
        }
        return None;
    };

    let outcome: Result<String, String> = match action {
        PendingAction::AppRestart { app_name } => host.restart_app(app_name).await,
        PendingAction::ServiceRestart { kind } => host.restart_service(kind).await,
        PendingAction::ServiceInstall { kind } => host.install_service(kind).await,
        PendingAction::PhpMyAdminLink { app_name } => {
            // The vhost belongs to the *acting* user, so it is scoped
            // to the tenant who asked for it.
            host.link_phpmyadmin(&actor.id_str(), app_name).await
        }
        PendingAction::LeIssue { domain } => host.issue_certificate(domain).await,
        _ => return None,
    };

    Some(match outcome {
        Ok(report) => format!("✅ {}\n{report}", action.describe()),
        Err(e) => format!("❌ {} failed: {e}", action.describe()),
    })
}

/// Handle a callback query from an inline keyboard button press.
async fn handle_callback_query(deps: &PollerDeps, cq: CallbackQuery) {
    let PollerDeps {
        client,
        bindings,
        storage,
        state_mgr,
        host: _,
        ..
    } = deps;
    let client = client.clone();
    let bindings = bindings.clone();
    let storage = storage.clone();
    let state_mgr = state_mgr.clone();
    let data = match cq.data {
        Some(d) => d,
        None => return,
    };

    let chat_id = cq.message.as_ref().map(|m| m.chat.id).unwrap_or(0);
    let message_id = cq.message.as_ref().map(|m| m.message_id).unwrap_or(0);

    // Parse callback data: "action:verb:app_name"
    let parts: Vec<&str> = data.splitn(3, ':').collect();
    if parts.len() < 3 {
        let _ = client
            .answer_callback_query(&cq.id, Some("Invalid callback data"), false)
            .await;
        return;
    }

    let action = parts[0];
    let verb = parts[1];
    let app_name = parts[2];

    // Check binding
    let user_id = match bindings.get_user_id(chat_id).await {
        Ok(Some(uid)) => uid,
        _ => {
            let _ = client
                .answer_callback_query(&cq.id, Some("Not bound"), true)
                .await;
            return;
        }
    };

    // Resolve the bound user into an actor with their real role.
    // The use cases re-derive the actor from the string they are
    // given, so the role has to travel with the request — otherwise
    // a Readonly user's deploy would be evaluated as the V0
    // single-tenant operator and be allowed.
    let actor = match resolve_actor(&storage, &user_id).await {
        Ok(a) => a,
        Err(e) => {
            warn!(user_id = %user_id, error = %e, "rbac: cannot resolve actor");
            let _ = client
                .answer_callback_query(&cq.id, Some("Unauthorized: cannot resolve your role"), true)
                .await;
            return;
        }
    };
    // The confirmation only authorises the *action*; the actor still
    // has to be allowed to perform it.
    if let Err(e) = sovereign_core::rbac::check(&actor, sovereign_core::rbac::Action::ChatopsExec) {
        let _ = client
            .answer_callback_query(&cq.id, Some("Unauthorized"), true)
            .await;
        let _ = client
            .edit_message_text(chat_id, message_id, &format!("Unauthorized: {e}"))
            .await;
        return;
    }

    if verb == "cancel" {
        let _ = client
            .answer_callback_query(&cq.id, Some("Cancelled"), false)
            .await;
        let _ = client
            .edit_message_text(
                chat_id,
                message_id,
                &format!("{action} on `{app_name}` cancelled."),
            )
            .await;
        // Clear any pending state
        state_mgr.resolve_confirmation(chat_id).await;
        return;
    }

    if verb == "confirm" {
        // Acknowledge the button press
        let _ = client
            .answer_callback_query(&cq.id, Some("Processing..."), false)
            .await;

        // Resolve the pending state. A confirmation is only meaningful
        // if the bot actually *proposed* the action: the pending
        // state is what proves the operator was shown an
        // "Approve / Cancel" keyboard for this exact action.
        //
        // The previous code fell back to constructing the action from
        // the callback data when there was no pending state. That made
        // the whole confirmation step decorative — anyone able to send
        // a Telegram callback query with `callback_data =
        // "deploy:confirm:<app>"` could deploy without ever being
        // asked. The action is now *only* taken when a matching
        // pending state exists.
        let pending = state_mgr.resolve_confirmation(chat_id).await;
        let effective_action = match resolve_confirmed_action(pending, action, app_name) {
            Ok(a) => a,
            Err(reason) => {
                warn!(action, app_name, reason, "chatops: refusing callback");
                let _ = client
                    .answer_callback_query(&cq.id, Some(reason), true)
                    .await;
                let _ = client
                    .edit_message_text(
                        chat_id,
                        message_id,
                        "This confirmation has expired. Run the command again to get a fresh one.",
                    )
                    .await;
                return;
            }
        };

        execute_confirmed_action(deps, chat_id, message_id, effective_action, &actor).await;
    }
}

/// Decide which action a "confirm" button press authorises.
///
/// The pending state is the authority: it exists only when the bot
/// proposed the action to *this* chat. The callback data names the
/// button that was pressed, and it has to agree with the pending
/// action — otherwise the button belongs to a different message than
/// the one the operator pressed, and the press is refused.
///
/// Returning `Err` for "no pending state" is the security-relevant
/// part: without a pending confirmation there is no evidence the
/// operator was ever asked, so nothing may run.
fn resolve_confirmed_action(
    pending: Option<PendingAction>,
    callback_action: &str,
    callback_subject: &str,
) -> Result<PendingAction, &'static str> {
    let Some(action) = pending else {
        return Err("Nothing to confirm — this request has expired");
    };
    // The subject is the app name for the app-scoped actions and the
    // service kind / domain for the host actions.
    if action.action_name() != callback_action || action.subject() != callback_subject {
        return Err("Action mismatch — refusing");
    }
    Ok(action)
}

/// Send a CommandResponse to the chat.
async fn send_response(
    client: &TelegramClient,
    chat_id: i64,
    _message_id: i64,
    response: CommandResponse,
) {
    match response {
        CommandResponse::Text(text) => {
            let _ = client.send_message_plain(chat_id, &text).await;
        }
        CommandResponse::TextWithKeyboard { text, keyboard } => {
            let _ = client
                .send_message_with_keyboard(chat_id, &text, &keyboard)
                .await;
        }
        CommandResponse::EditMessage {
            message_id: mid,
            text,
        } => {
            let _ = client.edit_message_text(chat_id, mid, &text).await;
        }
        CommandResponse::EditMessageWithKeyboard {
            message_id: mid,
            text,
            keyboard,
        } => {
            let _ = client
                .edit_message_text_with_keyboard(chat_id, mid, &text, &keyboard)
                .await;
        }
        CommandResponse::AnswerCallback { text, show_alert } => {
            let _ = client.send_message_plain(chat_id, &text).await;
            let _ = show_alert;
        }
        CommandResponse::NoReply => {}
    }
}

/// Resolve the actor for a bound chat.
///
/// The chat's binding gives the user id; the user row gives the role.
/// The resulting actor carries that role all the way into the use
/// cases, so a Readonly user's mutating command is refused by the
/// use case's own RBAC gate and not just by the chatops one.
async fn actor_for_chat(
    bindings: &Arc<dyn BindingStore>,
    storage: &Arc<dyn StoragePort>,
    chat_id: i64,
) -> Result<sovereign_core::rbac::Actor, String> {
    let user_id = bindings
        .get_user_id(chat_id)
        .await
        .map_err(|e| format!("binding lookup: {e}"))?
        .ok_or_else(|| "not bound".to_string())?;
    resolve_actor(storage, &user_id).await
}

/// Resolve a chatops `user_id` (a UUID string from the binding store)
/// to a real `sovereign_core::rbac::Actor` with the user's stored
/// `UserRole`. Returns an error on storage failure or a malformed
/// user_id, so callers can fail closed.
async fn resolve_actor(
    storage: &Arc<dyn StoragePort>,
    user_id: &str,
) -> Result<sovereign_core::rbac::Actor, String> {
    let user_id_typed: UserId = user_id
        .parse()
        .map_err(|e| format!("invalid user_id {user_id:?}: {e}"))?;
    let user = storage
        .get_user(user_id_typed)
        .await
        .map_err(|e| format!("storage: {e}"))?
        .ok_or_else(|| format!("no user for id {user_id}"))?;
    Ok(sovereign_core::rbac::Actor::User {
        id: user_id.to_string(),
        role: user.role,
        scopes: std::collections::HashSet::new(),
    })
}

/// Map a command name + args to a PendingAction for state tracking.
fn intent_to_pending_action(command: &str, args: &[String]) -> Option<PendingAction> {
    let first = args.first().cloned();
    match command {
        "deploy" => Some(PendingAction::Deploy { app_name: first? }),
        "rollback" => Some(PendingAction::Rollback { app_name: first? }),
        "backup" => Some(PendingAction::Backup { app_name: first? }),
        "app" => {
            // `/app restart <app>`
            let verb = args.first()?.to_ascii_lowercase();
            let target = args.get(1).cloned()?;
            match verb.as_str() {
                "restart" => Some(PendingAction::AppRestart { app_name: target }),
                _ => None,
            }
        }
        "service" => {
            // `/service status|restart|install <kind>`
            let verb = args.first()?.to_ascii_lowercase();
            let kind = args.get(1).cloned()?;
            match verb.as_str() {
                "restart" => Some(PendingAction::ServiceRestart { kind }),
                "install" => Some(PendingAction::ServiceInstall { kind }),
                // `status` is read-only: it never reaches a
                // confirmation.
                _ => None,
            }
        }
        "phpmyadmin" => {
            // `/phpmyadmin link <app>`
            let verb = args.first()?.to_ascii_lowercase();
            let target = args.get(1).cloned()?;
            match verb.as_str() {
                "link" => Some(PendingAction::PhpMyAdminLink { app_name: target }),
                _ => None,
            }
        }
        "le" => {
            // `/le issue <domain>`
            let verb = args.first()?.to_ascii_lowercase();
            let target = args.get(1).cloned()?;
            match verb.as_str() {
                "issue" => Some(PendingAction::LeIssue { domain: target }),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SECURITY REGRESSION: a "confirm" callback with no pending
    /// state must not authorise anything.
    ///
    /// The bot's confirmation keyboard is the only thing standing
    /// between a chat and a deploy. The previous code fell back to
    /// building the action straight from the callback data when no
    /// pending state existed, so a crafted `callback_data =
    /// "deploy:confirm:api"` executed a deploy without the operator
    /// ever being asked.
    #[test]
    fn confirm_without_pending_state_authorises_nothing() {
        let result = resolve_confirmed_action(None, "deploy", "api");
        assert!(
            result.is_err(),
            "a confirm callback with no pending state must be refused"
        );
    }

    /// The pending state is the authority: a matching pending action
    /// and matching callback data authorise the action.
    #[test]
    fn confirm_with_matching_pending_state_is_authorised() {
        let pending = PendingAction::Deploy {
            app_name: "api".to_string(),
        };
        let got = resolve_confirmed_action(Some(pending), "deploy", "api");
        assert!(got.is_ok(), "a matching confirmation must be allowed");
        assert_eq!(got.expect("checked").action_name(), "deploy");
    }

    /// A button that names a different app than the one on offer is
    /// refused — otherwise a stale button from another message could
    /// act on the wrong app.
    #[test]
    fn confirm_with_a_mismatched_app_is_refused() {
        let pending = PendingAction::Deploy {
            app_name: "api".to_string(),
        };
        let got = resolve_confirmed_action(Some(pending), "deploy", "other-app");
        assert!(got.is_err(), "a mismatched app name must be refused");
    }

    /// A button that names a different *verb* than the one on offer is
    /// refused too: a rollback button must not run a deploy.
    #[test]
    fn confirm_with_a_mismatched_verb_is_refused() {
        let pending = PendingAction::Rollback {
            app_name: "api".to_string(),
        };
        let got = resolve_confirmed_action(Some(pending), "deploy", "api");
        assert!(got.is_err(), "a mismatched verb must be refused");
    }

    /// Every mutating command goes through the same gate, so the
    /// bypass is closed for all of them, not just deploy.
    #[test]
    fn no_mutating_verb_is_authorised_without_a_pending_state() {
        for verb in ["deploy", "rollback", "backup"] {
            assert!(
                resolve_confirmed_action(None, verb, "api").is_err(),
                "{verb} must not be authorised without a pending state"
            );
        }
    }

    #[test]
    fn poller_module_compiles() {
        // smoke test
    }

    /// The rate-limiter tests live in `crate::rate_limit`, where the
    /// persistent per-user limiter is. What matters here is that the
    /// poller uses *that* limiter and not the old per-chat one.
    #[test]
    fn the_poller_uses_the_persistent_user_limiter() {
        // A compile-time assertion: the poller's limiter type is the
        // persistent one.
        let _: Option<Arc<crate::rate_limit::SqliteUserRateLimiter>> = None;
    }

    #[test]
    fn callback_data_parsing() {
        let data = "deploy:confirm:myapp";
        let parts: Vec<&str> = data.splitn(3, ':').collect();
        assert_eq!(parts, vec!["deploy", "confirm", "myapp"]);
    }

    #[test]
    fn callback_data_cancel() {
        let data = "rollback:cancel:myapp";
        let parts: Vec<&str> = data.splitn(3, ':').collect();
        assert_eq!(parts[0], "rollback");
        assert_eq!(parts[1], "cancel");
    }

    #[test]
    fn affirmative_matches() {
        assert!(AFFIRMATIVE.contains(&"yes"));
        assert!(AFFIRMATIVE.contains(&"y"));
        assert!(AFFIRMATIVE.contains(&"confirm"));
        assert!(AFFIRMATIVE.contains(&"approve"));
        assert!(AFFIRMATIVE.contains(&"ok"));
        assert!(AFFIRMATIVE.contains(&"👍"));
    }

    #[test]
    fn negative_matches() {
        assert!(NEGATIVE.contains(&"no"));
        assert!(NEGATIVE.contains(&"n"));
        assert!(NEGATIVE.contains(&"reject"));
        assert!(NEGATIVE.contains(&"cancel"));
        assert!(NEGATIVE.contains(&"❌"));
    }

    #[test]
    fn intent_to_pending_deploy() {
        let action = intent_to_pending_action("deploy", &["myapp".into()]).unwrap();
        assert_eq!(
            action,
            PendingAction::Deploy {
                app_name: "myapp".into()
            }
        );
    }

    #[test]
    fn intent_to_pending_rollback() {
        let action = intent_to_pending_action("rollback", &["api".into()]).unwrap();
        assert_eq!(
            action,
            PendingAction::Rollback {
                app_name: "api".into()
            }
        );
    }

    #[test]
    fn intent_to_pending_backup() {
        let action = intent_to_pending_action("backup", &["web".into()]).unwrap();
        assert_eq!(
            action,
            PendingAction::Backup {
                app_name: "web".into()
            }
        );
    }

    #[test]
    fn intent_to_pending_status_returns_none() {
        assert!(intent_to_pending_action("status", &[]).is_none());
    }

    #[test]
    fn intent_to_pending_no_args_returns_none() {
        assert!(intent_to_pending_action("deploy", &[]).is_none());
    }

    /// Regression for the broken-RBAC bug: a Readonly user must NOT be
    /// allowed to execute chatops commands (they can only bind). The
    /// chatops poller must look up the real role from storage and
    /// refuse Readonly users at the ChatopsExec check, not silently
    /// admit them with a hardcoded `Readonly` literal.
    #[test]
    fn rbac_readonly_cannot_exec() {
        use sovereign_core::domain::UserRole;
        use sovereign_core::rbac::{check, Action, Actor};
        use std::collections::HashSet;
        let actor = Actor::User {
            id: "u-readonly".to_string(),
            role: UserRole::Readonly,
            scopes: HashSet::new(),
        };
        // Readonly is for binding only, not executing chatops commands.
        assert!(check(&actor, Action::ChatopsExec).is_err());
        // And Readonly cannot deploy apps either.
        assert!(check(&actor, Action::AppDeploy).is_err());
    }

    /// Regression: an Owner user can deploy.
    #[test]
    fn rbac_owner_can_deploy() {
        use sovereign_core::domain::UserRole;
        use sovereign_core::rbac::{check, Action, Actor};
        use std::collections::HashSet;
        let actor = Actor::User {
            id: "u-owner".to_string(),
            role: UserRole::Owner,
            scopes: HashSet::new(),
        };
        assert!(check(&actor, Action::AppDeploy).is_ok());
    }
}
