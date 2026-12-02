// P7: Built-in chatops commands — /help, /status, /apps, /doctor,
// /secret, /deploy, /rollback, /backup, /deployments, /start (binding).

use std::sync::Arc;

use async_trait::async_trait;

use crate::commands::{
    BindingCodeStore, BindingStore, ChatopsError, Command, CommandContext, CommandRegistry,
    CommandResponse,
};
use crate::telegram::TelegramClient;
use crate::types::{InlineKeyboardButton, InlineKeyboardMarkup};
use sovereign_core::ports::StoragePort;

/// /help — list available commands.
pub struct HelpCmd {
    pub registry: Arc<tokio::sync::RwLock<CommandRegistry>>,
}

#[async_trait]
impl Command for HelpCmd {
    fn name(&self) -> &'static str {
        "help"
    }
    fn requires_binding(&self) -> bool {
        false
    }

    async fn run(
        &self,
        _ctx: &CommandContext,
        _args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        let reg = self.registry.read().await;
        let names = reg.command_names();
        let mut lines = vec!["Available commands:".to_string()];
        for name in &names {
            lines.push(format!("  /{name}"));
        }
        Ok(CommandResponse::text(lines.join("\n")))
    }
}

/// /start <code> — bind Telegram chat to sovereign user.
pub struct StartCmd {
    pub binding_codes: Arc<dyn BindingCodeStore>,
    pub bindings: Arc<dyn BindingStore>,
}

#[async_trait]
impl Command for StartCmd {
    fn name(&self) -> &'static str {
        "start"
    }
    fn requires_binding(&self) -> bool {
        false
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Ok(CommandResponse::text(
                "Usage: /start <6-digit-code>\nGet the code from: sovereign chatops init",
            ));
        }
        let code = &args[0];
        match self.binding_codes.consume_code(code).await? {
            Some(user_id) => {
                self.bindings.bind(ctx.chat_id, &user_id).await?;
                Ok(CommandResponse::text(format!(
                    "Bound to user {user_id}. You can now use bot commands."
                )))
            }
            None => Ok(CommandResponse::text(
                "Invalid or expired code. Get a new one: sovereign chatops init",
            )),
        }
    }
}

/// /status — fleet summary. Real implementation queries StoragePort.
pub struct StatusCmd;

#[async_trait]
impl Command for StatusCmd {
    fn name(&self) -> &'static str {
        "status"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        _args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        let apps = ctx
            .storage
            .list_apps(None)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        if apps.is_empty() {
            return Ok(CommandResponse::text("Fleet status: no apps configured."));
        }

        let mut lines = vec![format!(
            "Fleet status ({} app{}):",
            apps.len(),
            if apps.len() == 1 { "" } else { "s" }
        )];
        for app in &apps {
            let current = ctx
                .storage
                .get_current_deployment(app.id)
                .await
                .map_err(|e| ChatopsError::Storage(e.to_string()))?;
            let status_str = match current {
                Some(dep) => format!("{} ({})", dep.status, dep.image_ref),
                None => "no deployments".to_string(),
            };
            lines.push(format!("  {} [{}] — {}", app.name, app.env, status_str));
        }
        Ok(CommandResponse::text(lines.join("\n")))
    }
}

/// /apps — list user's apps. Real implementation queries StoragePort.
pub struct AppsCmd;

#[async_trait]
impl Command for AppsCmd {
    fn name(&self) -> &'static str {
        "apps"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        _args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        let apps = ctx
            .storage
            .list_apps(None)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        if apps.is_empty() {
            return Ok(CommandResponse::text("No apps configured."));
        }

        let mut lines = vec![format!("Apps ({}):", apps.len())];
        for app in &apps {
            lines.push(format!(
                "  {} — mode={} env={} status={}",
                app.name, app.deploy_mode, app.env, app.status
            ));
        }
        Ok(CommandResponse::text(lines.join("\n")))
    }
}

/// /doctor — run sovereign doctor summary. Checks schema version + table count.
pub struct DoctorCmd;

#[async_trait]
impl Command for DoctorCmd {
    fn name(&self) -> &'static str {
        "doctor"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        _args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        let mut checks = Vec::new();

        // Storage check
        match ctx.storage.schema_version().await {
            Ok(Some(v)) => checks.push(format!("Storage: schema v{v} ✓")),
            Ok(None) => checks.push("Storage: no schema (not initialized)".to_string()),
            Err(e) => checks.push(format!("Storage: ERROR — {e}")),
        }

        // Table count
        match ctx.storage.core_tables().await {
            Ok(tables) => checks.push(format!("Tables: {} core tables ✓", tables.len())),
            Err(e) => checks.push(format!("Tables: ERROR — {e}")),
        }

        // Audit count
        match ctx.storage.count_audit().await {
            Ok(n) => checks.push(format!("Audit events: {n}")),
            Err(e) => checks.push(format!("Audit: ERROR — {e}")),
        }

        // App count
        match ctx.storage.list_apps(None).await {
            Ok(apps) => checks.push(format!("Apps: {} configured", apps.len())),
            Err(e) => checks.push(format!("Apps: ERROR — {e}")),
        }

        Ok(CommandResponse::text(format!(
            "Doctor results:\n{}",
            checks.join("\n")
        )))
    }
}

/// /secret list <app> — list secret keys (never values).
pub struct SecretListCmd;

#[async_trait]
impl Command for SecretListCmd {
    fn name(&self) -> &'static str {
        "secret"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() || args[0] != "list" {
            return Ok(CommandResponse::text("Usage: /secret list <app>"));
        }
        if args.len() < 2 {
            return Err(ChatopsError::MissingArgument("app name".to_string()));
        }
        let app_name = &args[1];
        let app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        let secrets = ctx
            .storage
            .list_secrets(app.id)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        if secrets.is_empty() {
            return Ok(CommandResponse::text(format!("No secrets for {app_name}.")));
        }

        let mut lines = vec![format!("Secrets for {app_name} ({}):", secrets.len())];
        for s in &secrets {
            lines.push(format!("  {} [v{}] — {}", s.key, s.version, s.status));
        }
        Ok(CommandResponse::text(lines.join("\n")))
    }
}

/// /deploy <app> — trigger a deploy. Shows confirmation keyboard.
pub struct DeployCmd;

#[async_trait]
impl Command for DeployCmd {
    fn name(&self) -> &'static str {
        "deploy"
    }
    fn is_mutating(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Err(ChatopsError::MissingArgument("app name".to_string()));
        }
        let app_name = &args[0];

        // Verify app exists
        let app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        // Get current deployment for context
        let current = ctx
            .storage
            .get_current_deployment(app.id)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        let current_str = match &current {
            Some(dep) => format!("current: {} ({})", dep.image_ref, dep.status),
            None => "no current deployment".to_string(),
        };

        // Show confirmation keyboard
        let keyboard = InlineKeyboardMarkup::row(vec![
            InlineKeyboardButton::callback("Approve", format!("deploy:confirm:{app_name}")),
            InlineKeyboardButton::callback("Cancel", format!("deploy:cancel:{app_name}")),
        ]);

        Ok(CommandResponse::with_keyboard(
            format!("Deploy `{app_name}`?\n{current_str}"),
            keyboard,
        ))
    }
}

/// /rollback <app> — rollback to previous version. Shows confirmation keyboard.
pub struct RollbackCmd;

#[async_trait]
impl Command for RollbackCmd {
    fn name(&self) -> &'static str {
        "rollback"
    }
    fn is_mutating(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Err(ChatopsError::MissingArgument("app name".to_string()));
        }
        let app_name = &args[0];

        let app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        let current = ctx
            .storage
            .get_current_deployment(app.id)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        let current_str = match &current {
            Some(dep) => format!("current: {} ({})", dep.image_ref, dep.status),
            None => "no current deployment".to_string(),
        };

        let keyboard = InlineKeyboardMarkup::row(vec![
            InlineKeyboardButton::callback(
                "Confirm Rollback",
                format!("rollback:confirm:{app_name}"),
            ),
            InlineKeyboardButton::callback("Cancel", format!("rollback:cancel:{app_name}")),
        ]);

        Ok(CommandResponse::with_keyboard(
            format!("Rollback `{app_name}`?\n{current_str}"),
            keyboard,
        ))
    }
}

/// /backup <app> — trigger a backup. Shows confirmation keyboard.
pub struct BackupCmd;

#[async_trait]
impl Command for BackupCmd {
    fn name(&self) -> &'static str {
        "backup"
    }
    fn is_mutating(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Err(ChatopsError::MissingArgument("app name".to_string()));
        }
        let app_name = &args[0];

        // Verify app exists
        let _app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        let keyboard = InlineKeyboardMarkup::row(vec![
            InlineKeyboardButton::callback("Confirm Backup", format!("backup:confirm:{app_name}")),
            InlineKeyboardButton::callback("Cancel", format!("backup:cancel:{app_name}")),
        ]);

        Ok(CommandResponse::with_keyboard(
            format!("Backup `{app_name}`?"),
            keyboard,
        ))
    }
}

// ---------------------------------------------------------------------------
// The host commands (V0.6 §S5)
// ---------------------------------------------------------------------------
//
// These are the commands that need the **host**: a systemd unit, an
// nginx vhost, a certificate. The chatops crate owns the protocol
// (the command, the confirmation keyboard, the rate limit, the audit
// trail); the capability is injected through
// [`crate::host_actions::HostActions`], so the crate never calls apt
// or systemctl itself.
//
// `/service status` is the one read-only command in this group: the
// spec lists it with the mutating ones, but asking for a status does
// not change anything, and making the operator press "Approve" to
// read a status would be hostile.

/// `/app restart <app>` — re-deploy the image the app is running.
pub struct AppRestartCmd;

#[async_trait]
impl Command for AppRestartCmd {
    fn name(&self) -> &'static str {
        "app"
    }
    fn is_mutating(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.len() < 2 {
            return Err(ChatopsError::MissingArgument(
                "app restart <app>".to_string(),
            ));
        }
        if !args[0].eq_ignore_ascii_case("restart") {
            return Err(ChatopsError::UnknownCommand(format!("app {}", args[0])));
        }
        let app_name = &args[1];
        let app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        // A restart re-deploys the *current* image. An app with no
        // image has nothing to restart.
        let Some(image) = app.image_ref.clone().filter(|i| !i.is_empty()) else {
            return Err(ChatopsError::MissingArgument(format!(
                "`{app_name}` has no current image; deploy it first"
            )));
        };

        let keyboard = InlineKeyboardMarkup::row(vec![
            InlineKeyboardButton::callback(
                "Confirm Restart",
                format!("apprestart:confirm:{app_name}"),
            ),
            InlineKeyboardButton::callback("Cancel", format!("apprestart:cancel:{app_name}")),
        ]);
        Ok(CommandResponse::with_keyboard(
            format!("Restart `{app_name}` (re-deploy {image})?"),
            keyboard,
        ))
    }
}

/// `/service status <kind>` — report a managed system service's status.
pub struct ServiceStatusCmd;

#[async_trait]
impl Command for ServiceStatusCmd {
    fn name(&self) -> &'static str {
        "service"
    }
    fn is_mutating(&self) -> bool {
        // The command covers `restart` and `install` as well as
        // `status`, and it is counted as mutating as a whole — which
        // is what the spec asks for (it lists `/service status` with
        // the mutating commands). The cost is that a status read uses
        // one of the hourly mutating-command slots; the benefit is
        // that a new mutating subcommand cannot be added without
        // being rate-limited.
        true
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.len() < 2 {
            return Err(ChatopsError::MissingArgument(
                "service status <kind>".to_string(),
            ));
        }
        let verb = args[0].to_ascii_lowercase();
        let kind = &args[1];

        match verb.as_str() {
            "status" => {
                let host = ctx.host.as_ref().ok_or_else(|| {
                    ChatopsError::Upstream("this deployment has no host access".to_string())
                })?;
                let report = host
                    .service_status(kind)
                    .await
                    .map_err(ChatopsError::Upstream)?;
                Ok(CommandResponse::text(report))
            }
            "restart" | "install" => {
                // The callback data carries the *action* name, which
                // must match `PendingAction::action_name()` — that is
                // what the confirmation gate compares against.
                let action_name = match verb.as_str() {
                    "restart" => "servicerestart",
                    _ => "serviceinstall",
                };
                let keyboard = InlineKeyboardMarkup::row(vec![
                    InlineKeyboardButton::callback(
                        "Confirm",
                        format!("{action_name}:confirm:{kind}"),
                    ),
                    InlineKeyboardButton::callback(
                        "Cancel",
                        format!("{action_name}:cancel:{kind}"),
                    ),
                ]);
                Ok(CommandResponse::with_keyboard(
                    format!("{} the {kind} service?", verb),
                    keyboard,
                ))
            }
            other => Err(ChatopsError::UnknownCommand(format!("service {other}"))),
        }
    }
}

/// `/phpmyadmin link <app>` — write the per-user phpMyAdmin vhost.
pub struct PhpMyAdminLinkCmd;

#[async_trait]
impl Command for PhpMyAdminLinkCmd {
    fn name(&self) -> &'static str {
        "phpmyadmin"
    }
    fn is_mutating(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.len() < 2 {
            return Err(ChatopsError::MissingArgument(
                "phpmyadmin link <app>".to_string(),
            ));
        }
        if !args[0].eq_ignore_ascii_case("link") {
            return Err(ChatopsError::UnknownCommand(format!(
                "phpmyadmin {}",
                args[0]
            )));
        }
        let app_name = &args[1];
        ctx.storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        let keyboard = InlineKeyboardMarkup::row(vec![
            InlineKeyboardButton::callback("Confirm", format!("phpmyadminlink:confirm:{app_name}")),
            InlineKeyboardButton::callback("Cancel", format!("phpmyadminlink:cancel:{app_name}")),
        ]);
        Ok(CommandResponse::with_keyboard(
            format!("Link a phpMyAdmin vhost for `{app_name}`?"),
            keyboard,
        ))
    }
}

/// `/le issue <domain>` — issue a Let's Encrypt certificate.
pub struct LeIssueCmd;

#[async_trait]
impl Command for LeIssueCmd {
    fn name(&self) -> &'static str {
        "le"
    }
    fn is_mutating(&self) -> bool {
        true
    }

    async fn run(
        &self,
        _ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.len() < 2 {
            return Err(ChatopsError::MissingArgument(
                "le issue <domain>".to_string(),
            ));
        }
        if !args[0].eq_ignore_ascii_case("issue") {
            return Err(ChatopsError::UnknownCommand(format!("le {}", args[0])));
        }
        let domain = &args[1];

        let keyboard = InlineKeyboardMarkup::row(vec![
            InlineKeyboardButton::callback("Confirm", format!("leissue:confirm:{domain}")),
            InlineKeyboardButton::callback("Cancel", format!("leissue:cancel:{domain}")),
        ]);
        Ok(CommandResponse::with_keyboard(
            format!("Issue a certificate for `{domain}`?"),
            keyboard,
        ))
    }
}

/// /deployments <app> — list last 5 deployments.
pub struct DeploymentsCmd;
#[async_trait]
impl Command for DeploymentsCmd {
    fn name(&self) -> &'static str {
        "deployments"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Err(ChatopsError::MissingArgument("app name".to_string()));
        }
        let app_name = &args[0];

        let app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        let deps = ctx
            .storage
            .list_deployments(app.id, 5)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        if deps.is_empty() {
            return Ok(CommandResponse::text(format!(
                "No deployments for {app_name}."
            )));
        }

        let mut lines = vec![format!("Recent deployments for {app_name}:")];
        for d in &deps {
            let age = format_age(d.started_at);
            lines.push(format!(
                "  {} — {} ({}) {}",
                &d.id.to_string()[..8],
                d.image_ref,
                d.status,
                age
            ));
        }
        Ok(CommandResponse::text(lines.join("\n")))
    }
}

/// /monitor <app> — one-shot CPU/RAM/disk for the host.
pub struct MonitorCmd;

#[async_trait]
impl Command for MonitorCmd {
    fn name(&self) -> &'static str {
        "monitor"
    }

    async fn run(
        &self,
        _ctx: &CommandContext,
        _args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        // Host-level stats. On Linux we read /proc/stat + /proc/meminfo
        // synchronously (one-shot is fine). On macOS/Windows we report
        // a clean "not supported on this OS" line. Per-app stats would
        // come from cgroup/systemd and are out of scope for /monitor.
        let stats = read_host_stats().await;
        Ok(CommandResponse::text(stats))
    }
}

/// /watch <app> — start live status monitoring for an app.
pub struct WatchCmd;

#[async_trait]
impl Command for WatchCmd {
    fn name(&self) -> &'static str {
        "watch"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Err(ChatopsError::MissingArgument("app name".to_string()));
        }
        let app_name = &args[0];

        // Verify app exists
        let app = ctx
            .storage
            .get_app_by_name(app_name)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?
            .ok_or_else(|| ChatopsError::AppNotFound(app_name.clone()))?;

        // Get current deployment status
        let current = ctx
            .storage
            .get_current_deployment(app.id)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        let status_str = match &current {
            Some(dep) => format!("{} ({})", dep.status, dep.image_ref),
            None => "no deployments".to_string(),
        };

        Ok(CommandResponse::text(format!(
            "👀 Watching `{app_name}` (updates every 30s, /unwatch to stop)\n\n    Current: {status_str}"
        )))
    }
}

/// /unwatch — stop live status monitoring.
pub struct UnwatchCmd;

#[async_trait]
impl Command for UnwatchCmd {
    fn name(&self) -> &'static str {
        "unwatch"
    }

    async fn run(
        &self,
        _ctx: &CommandContext,
        _args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        // The actual watch state is managed by ChatStateManager in the poller.
        // This command just tells the user it was stopped; the poller checks
        // state_mgr.stop_watching() on each tick.
        Ok(CommandResponse::text(
            "Stopped watching. Send /watch <app> to start again.",
        ))
    }
}

/// /audit — show recent audit events.
pub struct AuditCmd;

#[async_trait]
impl Command for AuditCmd {
    fn name(&self) -> &'static str {
        "audit"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        let limit: u32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(10);

        let query = sovereign_core::domain::audit::AuditQuery {
            limit: limit.min(25),
            ..Default::default()
        };

        let events = ctx
            .storage
            .query_audit(query)
            .await
            .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        if events.is_empty() {
            return Ok(CommandResponse::text("No audit events."));
        }

        let mut lines = vec![format!("Audit events ({}):", events.len())];
        for ev in &events {
            let ts = chrono::DateTime::from_timestamp(ev.ts.0, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| ev.ts.0.to_string());
            lines.push(format!(
                "  [{}] {} — {} {}",
                ts,
                ev.actor,
                ev.kind,
                ev.target.as_deref().unwrap_or("")
            ));
        }
        Ok(CommandResponse::text(lines.join("\n")))
    }
}

/// /notify <app> <events> — configure notification preferences.
pub struct NotifyCmd;

#[async_trait]
impl Command for NotifyCmd {
    fn name(&self) -> &'static str {
        "notify"
    }

    async fn run(
        &self,
        ctx: &CommandContext,
        args: &[String],
    ) -> Result<CommandResponse, ChatopsError> {
        if args.is_empty() {
            return Ok(CommandResponse::text(
                "Usage: /notify <app|all> <events>\n\
                 Events: deploys, failures, all\n\
                 Example: /notify all deploys,failures",
            ));
        }
        // Per-user notification preferences. The preferences are
        // recorded as an audit event so the operator has a paper
        // trail of who set what. A persistent notify_preference table
        // is the V1 add once the sovereign-notify crate ships (Stream
        // B of the MNC plan); until then the audit log is the source
        // of truth.
        let target = &args[0];
        let events = if args.len() > 1 { &args[1] } else { "failures" };
        let event = sovereign_core::domain::audit::AuditEvent {
            id: None,
            ts: sovereign_core::domain::timestamp::Timestamp::now(),
            actor: ctx.user_id.clone(),
            kind: sovereign_core::domain::audit::kind::DOCTOR_RUN,
            target: Some(format!("notify:{target}")),
            payload: serde_json::json!({
                "target": target,
                "events": events,
                "kind": "notify_pref_set",
            }),
            policy_decision: None,
        };
        if let Err(e) = ctx.storage.append_audit(event).await {
            return Err(ChatopsError::Storage(e.to_string()));
        }
        tracing::info!(target, events, user = %ctx.user_id, "notify preference recorded");
        Ok(CommandResponse::text(format!(
            "Notification preferences recorded for `{target}`: {events}"
        )))
    }
}

// ---------------------------------------------------------------------------
// Helper: format age from timestamp
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Helper: read host-level CPU/RAM/disk stats
// ---------------------------------------------------------------------------

async fn read_host_stats() -> String {
    #[cfg(target_os = "linux")]
    {
        let cpu = read_cpu_pct().await;
        let (ram_used_mb, ram_total_mb) = read_meminfo().await;
        let (disk_used_gb, disk_total_gb) = read_df_root().await;
        return format!(
            "Host monitor (live):\n  CPU: {cpu}%\n  RAM: {ram_used_mb}MB / {ram_total_mb}MB\n  Disk: {disk_used_gb}GB / {disk_total_gb}GB"
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        "Host monitor: not supported on this OS (Linux only).".to_string()
    }
}

#[cfg(target_os = "linux")]
async fn read_cpu_pct() -> String {
    let s1 = match tokio::fs::read_to_string("/proc/stat").await {
        Ok(s) => s,
        Err(_) => return "—".into(),
    };
    let total1: u64 = s1
        .lines()
        .find(|l| l.starts_with("cpu "))
        .map(|l| {
            l.split_whitespace()
                .skip(1)
                .filter_map(|x| x.parse::<u64>().ok())
                .sum()
        })
        .unwrap_or(0);
    let idle1: u64 = s1
        .lines()
        .find(|l| l.starts_with("cpu "))
        .and_then(|l| l.split_whitespace().nth(4))
        .and_then(|x| x.parse::<u64>().ok())
        .unwrap_or(0);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let s2 = match tokio::fs::read_to_string("/proc/stat").await {
        Ok(s) => s,
        Err(_) => return "—".into(),
    };
    let total2: u64 = s2
        .lines()
        .find(|l| l.starts_with("cpu "))
        .map(|l| {
            l.split_whitespace()
                .skip(1)
                .filter_map(|x| x.parse::<u64>().ok())
                .sum()
        })
        .unwrap_or(0);
    let idle2: u64 = s2
        .lines()
        .find(|l| l.starts_with("cpu "))
        .and_then(|l| l.split_whitespace().nth(4))
        .and_then(|x| x.parse::<u64>().ok())
        .unwrap_or(0);
    let dtotal = total2.saturating_sub(total1);
    let didle = idle2.saturating_sub(idle1);
    if dtotal == 0 {
        return "0.0".into();
    }
    let pct = 100.0 * (dtotal.saturating_sub(didle)) as f64 / dtotal as f64;
    format!("{pct:.1}")
}

#[cfg(target_os = "linux")]
async fn read_meminfo() -> (String, String) {
    let s = match tokio::fs::read_to_string("/proc/meminfo").await {
        Ok(s) => s,
        Err(_) => return ("—".into(), "—".into()),
    };
    let total_kb = parse_kb(&s, "MemTotal");
    let avail_kb = parse_kb(&s, "MemAvailable");
    match (total_kb, avail_kb) {
        (Some(t), Some(a)) if t > 0 => {
            let used = t.saturating_sub(a);
            ((used / 1024).to_string(), (t / 1024).to_string())
        }
        _ => ("—".into(), "—".into()),
    }
}

#[cfg(target_os = "linux")]
fn parse_kb(s: &str, key: &str) -> Option<u64> {
    s.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|x| x.parse::<u64>().ok())
}

#[cfg(target_os = "linux")]
async fn read_df_root() -> (String, String) {
    let out = match tokio::process::Command::new("df")
        .args(["-BG", "--output=used,size", "/"])
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        _ => return ("—".into(), "—".into()),
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let line = s.lines().nth(1).unwrap_or("");
    let mut it = line.split_whitespace();
    let used = it.next().unwrap_or("—").trim_end_matches('G').to_string();
    let total = it.next().unwrap_or("—").trim_end_matches('G').to_string();
    (used, total)
}

// ---------------------------------------------------------------------------
// Helper: format age from timestamp
// ---------------------------------------------------------------------------

fn format_age(ts: sovereign_core::domain::timestamp::Timestamp) -> String {
    let now = sovereign_core::domain::timestamp::Timestamp::now();
    let diff_secs = now.0 - ts.0;
    if diff_secs < 0 {
        return "in the future".to_string();
    }
    let diff_secs = diff_secs as u64;
    if diff_secs < 60 {
        format!("{diff_secs}s ago")
    } else if diff_secs < 3600 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 86400 {
        format!("{}h ago", diff_secs / 3600)
    } else {
        format!("{}d ago", diff_secs / 86400)
    }
}

// ---------------------------------------------------------------------------
// builtins() constructor
// ---------------------------------------------------------------------------

/// Build a CommandRegistry with all built-in commands.
pub fn builtins(
    registry: Arc<tokio::sync::RwLock<CommandRegistry>>,
    binding_codes: Arc<dyn BindingCodeStore>,
    bindings: Arc<dyn BindingStore>,
    storage: Arc<dyn StoragePort>,
    _client: Arc<TelegramClient>,
) -> CommandRegistry {
    let mut reg = CommandRegistry::new();
    reg.register(Arc::new(HelpCmd {
        registry: registry.clone(),
    }));
    reg.register(Arc::new(StartCmd {
        binding_codes,
        bindings,
    }));
    reg.register(Arc::new(StatusCmd));
    reg.register(Arc::new(AppsCmd));
    reg.register(Arc::new(DoctorCmd));
    reg.register(Arc::new(SecretListCmd));
    reg.register(Arc::new(DeployCmd));
    reg.register(Arc::new(RollbackCmd));
    reg.register(Arc::new(BackupCmd));
    reg.register(Arc::new(AppRestartCmd));
    reg.register(Arc::new(ServiceStatusCmd));
    reg.register(Arc::new(PhpMyAdminLinkCmd));
    reg.register(Arc::new(LeIssueCmd));
    reg.register(Arc::new(DeploymentsCmd));
    reg.register(Arc::new(MonitorCmd));
    reg.register(Arc::new(WatchCmd));
    reg.register(Arc::new(UnwatchCmd));
    reg.register(Arc::new(AuditCmd));
    reg.register(Arc::new(NotifyCmd));
    let _ = storage; // used by command structs via CommandContext
    let _ = _client;
    reg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::InMemoryBindingCodeStore;
    use crate::commands::InMemoryBindingStore;
    fn test_ctx(chat_id: i64) -> CommandContext {
        CommandContext {
            user_id: "user1".to_string(),
            chat_id,
            message_id: 1,
            from: None,
            raw_text: "/status".to_string(),
            storage: Arc::new(NoOpStorage),
            host: None,
        }
    }

    // Minimal NoOp storage for tests that don't need real data
    struct NoOpStorage;

    #[async_trait::async_trait]
    impl sovereign_core::ports::StoragePort for NoOpStorage {
        async fn schema_version(&self) -> Result<Option<i64>, sovereign_core::error::AppError> {
            Ok(Some(9))
        }
        async fn core_tables(&self) -> Result<Vec<String>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn get_app(
            &self,
            _id: sovereign_core::domain::id::AppId,
        ) -> Result<Option<sovereign_core::domain::app::App>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn get_app_by_name(
            &self,
            _name: &str,
        ) -> Result<Option<sovereign_core::domain::app::App>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn list_apps(
            &self,
            _owner: Option<&str>,
        ) -> Result<Vec<sovereign_core::domain::app::App>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn create_app(
            &self,
            _new: sovereign_core::domain::app::NewApp,
            _actor: &str,
        ) -> Result<sovereign_core::domain::app::App, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn update_app(
            &self,
            _id: sovereign_core::domain::id::AppId,
            _update: sovereign_core::domain::app::AppUpdate,
            _expected_version: i64,
            _actor: &str,
        ) -> Result<sovereign_core::domain::app::App, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn archive_app(
            &self,
            _id: sovereign_core::domain::id::AppId,
            _expected_version: i64,
            _actor: &str,
        ) -> Result<sovereign_core::domain::app::App, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn begin_deployment(
            &self,
            _new: sovereign_core::domain::deployment::NewDeployment,
            _actor: &str,
        ) -> Result<sovereign_core::domain::deployment::Deployment, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn acquire_deploy_lease(
            &self,
            _app: sovereign_core::domain::id::AppId,
            _holder: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn release_deploy_lease(
            &self,
            _app: sovereign_core::domain::id::AppId,
            _reason: &str,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn list_deploy_leases(
            &self,
        ) -> Result<
            Vec<sovereign_core::domain::deployment::DeployLease>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn list_incomplete_deployments(
            &self,
        ) -> Result<
            Vec<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn transition_deployment(
            &self,
            _id: sovereign_core::domain::id::DeploymentId,
            _event: sovereign_core::domain::deployment::DeploymentEvent,
            _actor: &str,
        ) -> Result<sovereign_core::domain::deployment::Deployment, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn get_deployment(
            &self,
            _id: sovereign_core::domain::id::DeploymentId,
        ) -> Result<
            Option<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(None)
        }
        async fn set_deployment_job_id(
            &self,
            _id: sovereign_core::domain::id::DeploymentId,
            _job_id: sovereign_core::domain::id::JobId,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn get_deployment_by_job_id(
            &self,
            _job_id: sovereign_core::domain::id::JobId,
        ) -> Result<
            Option<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(None)
        }
        async fn set_deployment_failure(
            &self,
            _id: sovereign_core::domain::id::DeploymentId,
            _failure: &sovereign_core::domain::failure::FailureReport,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn list_deployments(
            &self,
            _app: sovereign_core::domain::id::AppId,
            _limit: u32,
        ) -> Result<
            Vec<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn get_current_deployment(
            &self,
            _app: sovereign_core::domain::id::AppId,
        ) -> Result<
            Option<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(None)
        }
        async fn list_healthy_deployments_before(
            &self,
            _app: sovereign_core::domain::id::AppId,
            _before: sovereign_core::domain::timestamp::Timestamp,
            _limit: u32,
        ) -> Result<
            Vec<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn list_healthy_deployments_before_id(
            &self,
            _app: sovereign_core::domain::id::AppId,
            _before: sovereign_core::domain::id::DeploymentId,
            _limit: u32,
        ) -> Result<
            Vec<sovereign_core::domain::deployment::Deployment>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn set_rollback_target(
            &self,
            _id: sovereign_core::domain::id::DeploymentId,
            _target: sovereign_core::domain::id::DeploymentId,
            _actor: &str,
        ) -> Result<sovereign_core::domain::deployment::Deployment, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn set_deployment_host_port(
            &self,
            _id: sovereign_core::domain::id::DeploymentId,
            _host_port: u16,
            _actor: &str,
        ) -> Result<sovereign_core::domain::deployment::Deployment, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn add_domain(
            &self,
            _new: sovereign_core::domain::hostname::NewDomain,
            _actor: &str,
        ) -> Result<sovereign_core::domain::hostname::Domain, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn remove_domain(
            &self,
            _id: sovereign_core::domain::id::DomainId,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn list_domains(
            &self,
            _app: sovereign_core::domain::id::AppId,
        ) -> Result<Vec<sovereign_core::domain::hostname::Domain>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn put_secret(
            &self,
            _new: sovereign_core::domain::secret::NewSecret,
            _actor: &str,
        ) -> Result<sovereign_core::domain::secret::Secret, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn get_secret(
            &self,
            _id: sovereign_core::domain::id::SecretId,
        ) -> Result<Option<sovereign_core::domain::secret::Secret>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn list_secrets(
            &self,
            _app: sovereign_core::domain::id::AppId,
        ) -> Result<Vec<sovereign_core::domain::secret::Secret>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn delete_secret(
            &self,
            _id: sovereign_core::domain::id::SecretId,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn rotate_secret(
            &self,
            _id: sovereign_core::domain::id::SecretId,
            _new_ciphertext: Vec<u8>,
            _actor: &str,
        ) -> Result<sovereign_core::domain::secret::Secret, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn set_secret_status(
            &self,
            _id: sovereign_core::domain::id::SecretId,
            _status: sovereign_core::domain::secret::SecretStatus,
            _actor: &str,
        ) -> Result<sovereign_core::domain::secret::Secret, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn add_server(
            &self,
            _new: sovereign_core::domain::server::NewServer,
        ) -> Result<sovereign_core::domain::server::Server, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn get_server(
            &self,
            _id: sovereign_core::domain::id::ServerId,
        ) -> Result<Option<sovereign_core::domain::server::Server>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn list_servers(
            &self,
        ) -> Result<Vec<sovereign_core::domain::server::Server>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn set_server_status(
            &self,
            _id: sovereign_core::domain::id::ServerId,
            _status: sovereign_core::domain::server::ServerStatus,
            _actor: &str,
        ) -> Result<sovereign_core::domain::server::Server, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn touch_server(
            &self,
            _id: sovereign_core::domain::id::ServerId,
            _at: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn remove_server(
            &self,
            _id: sovereign_core::domain::id::ServerId,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn set_server_hosting_mode(
            &self,
            _id: sovereign_core::domain::id::ServerId,
            _engine: sovereign_core::domain::hosting::ProxyEngine,
            _tls_mode: sovereign_core::domain::hosting::TlsMode,
            _actor: &str,
        ) -> Result<sovereign_core::domain::server::Server, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn begin_backup(
            &self,
            _new: sovereign_core::domain::backup::NewBackup,
            _actor: &str,
        ) -> Result<sovereign_core::domain::backup::Backup, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn complete_backup(
            &self,
            _id: sovereign_core::domain::id::BackupId,
            _status: sovereign_core::domain::backup::BackupStatus,
            _size_bytes: Option<i64>,
            _location: Option<String>,
            _error: Option<String>,
            _actor: &str,
        ) -> Result<sovereign_core::domain::backup::Backup, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn verify_backup(
            &self,
            _id: sovereign_core::domain::id::BackupId,
            _verify_result: serde_json::Value,
            _actor: &str,
        ) -> Result<sovereign_core::domain::backup::Backup, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn get_backup(
            &self,
            _id: sovereign_core::domain::id::BackupId,
        ) -> Result<Option<sovereign_core::domain::backup::Backup>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn list_backups(
            &self,
            _limit: u32,
        ) -> Result<Vec<sovereign_core::domain::backup::Backup>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn delete_backup(
            &self,
            _id: sovereign_core::domain::id::BackupId,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn prune_backups(
            &self,
            _keep_last: Option<u32>,
            _older_than: Option<sovereign_core::domain::timestamp::Timestamp>,
            _actor: &str,
        ) -> Result<Vec<sovereign_core::domain::id::BackupId>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn prune_operational(
            &self,
            _older_than: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<
            sovereign_core::domain::retention::RetentionReport,
            sovereign_core::error::AppError,
        > {
            Ok(Default::default())
        }
        async fn create_user(
            &self,
            _new: sovereign_core::domain::user::NewUser,
        ) -> Result<sovereign_core::domain::user::User, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn get_user(
            &self,
            _id: sovereign_core::domain::id::UserId,
        ) -> Result<Option<sovereign_core::domain::user::User>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn get_user_by_email(
            &self,
            _email: &str,
        ) -> Result<Option<sovereign_core::domain::user::User>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn list_users(
            &self,
        ) -> Result<Vec<sovereign_core::domain::user::User>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn set_user_role(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _role: sovereign_core::domain::user::UserRole,
            _actor: &str,
        ) -> Result<sovereign_core::domain::user::User, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn touch_user(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _at: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn set_user_password_hash(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _hash: Option<&str>,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn get_user_password_hash(
            &self,
            _id: sovereign_core::domain::id::UserId,
        ) -> Result<Option<String>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn set_user_display_name(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _display_name: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn disable_user(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _at: sovereign_core::domain::timestamp::Timestamp,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn enable_user(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn get_user_disabled_at(
            &self,
            _id: sovereign_core::domain::id::UserId,
        ) -> Result<
            Option<sovereign_core::domain::timestamp::Timestamp>,
            sovereign_core::error::AppError,
        > {
            Ok(None)
        }
        async fn login_throttle_state(
            &self,
            _email: &str,
            _ip: &str,
            _ip_since: sovereign_core::domain::timestamp::Timestamp,
            _account_since: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<
            sovereign_core::domain::login_throttle::LoginThrottleState,
            sovereign_core::error::AppError,
        > {
            Ok(Default::default())
        }
        async fn record_login_failure(
            &self,
            _email: &str,
            _ip: &str,
            _at: sovereign_core::domain::timestamp::Timestamp,
            _since: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<u32, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn clear_login_failures(
            &self,
            _email: &str,
            _actor: Option<&str>,
        ) -> Result<u64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn get_user_by_oidc_subject(
            &self,
            _subject: &str,
        ) -> Result<Option<sovereign_core::domain::user::User>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn get_user_oidc_subject(
            &self,
            _id: sovereign_core::domain::id::UserId,
        ) -> Result<Option<String>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn set_user_oidc_subject(
            &self,
            _id: sovereign_core::domain::id::UserId,
            _subject: Option<&str>,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn create_api_token(
            &self,
            _user_id: sovereign_core::domain::id::UserId,
            _name: &str,
            _hash: &str,
            _scopes: &str,
            _created_at: sovereign_core::domain::timestamp::Timestamp,
            _expires_at: Option<sovereign_core::domain::timestamp::Timestamp>,
        ) -> Result<sovereign_core::domain::user::ApiToken, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn list_api_tokens(
            &self,
            _user_id: sovereign_core::domain::id::UserId,
        ) -> Result<Vec<sovereign_core::domain::user::ApiToken>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn list_all_api_tokens(
            &self,
        ) -> Result<Vec<sovereign_core::domain::user::ApiToken>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn get_api_token(
            &self,
            _user_id: sovereign_core::domain::id::UserId,
            _name: &str,
        ) -> Result<Option<sovereign_core::domain::user::ApiToken>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn delete_api_token(
            &self,
            _user_id: sovereign_core::domain::id::UserId,
            _name: &str,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn prune_expired_api_tokens(
            &self,
            _now: sovereign_core::domain::Timestamp,
        ) -> Result<u64, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn get_bootstrap_admin(
            &self,
        ) -> Result<Option<sovereign_core::domain::id::UserId>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn set_bootstrap_admin(
            &self,
            _user_id: sovereign_core::domain::id::UserId,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn append_audit(
            &self,
            _event: sovereign_core::domain::audit::AuditEvent,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn query_audit(
            &self,
            _q: sovereign_core::domain::audit::AuditQuery,
        ) -> Result<Vec<sovereign_core::domain::audit::AuditEvent>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn count_audit(&self) -> Result<i64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn vacuum_into(
            &self,
            _target_path: &std::path::Path,
        ) -> Result<u64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn record_update(
            &self,
            _record: &sovereign_core::ports::update::UpdateRecord,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn last_update(
            &self,
        ) -> Result<
            Option<sovereign_core::ports::update::UpdateRecord>,
            sovereign_core::error::AppError,
        > {
            Ok(None)
        }
        async fn list_updates(
            &self,
            _limit: u32,
        ) -> Result<Vec<sovereign_core::ports::update::UpdateRecord>, sovereign_core::error::AppError>
        {
            Ok(vec![])
        }
        async fn mark_update_rolled_back(
            &self,
            _sha256: &str,
            _rolled_back_from: Option<&str>,
            _rollback_reason: Option<&str>,
            _rolled_back_by: Option<&str>,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn create_notifier_channel(
            &self,
            _channel: &sovereign_core::ports::notifier::ChannelRecord,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn list_notifier_channels(
            &self,
        ) -> Result<
            Vec<sovereign_core::ports::notifier::ChannelRecord>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn disable_notifier_channel(
            &self,
            _id: uuid::Uuid,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn log_notifier_delivery(
            &self,
            _channel_id: uuid::Uuid,
            _severity: &str,
            _title: &str,
            _body: &str,
            _target: Option<&str>,
            _status: &str,
            _error_message: Option<&str>,
            _latency_ms: i64,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn update_server_heartbeat(
            &self,
            _id: sovereign_core::domain::id::ServerId,
            _at: sovereign_core::domain::timestamp::Timestamp,
            _v: Option<&str>,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn add_ssh_key(
            &self,
            _k: sovereign_core::domain::ssh_key::NewSshKey,
        ) -> Result<sovereign_core::domain::ssh_key::SshKey, sovereign_core::error::AppError>
        {
            unimplemented!()
        }
        async fn get_ssh_key_by_fingerprint(
            &self,
            _f: &str,
        ) -> Result<Option<sovereign_core::domain::ssh_key::SshKey>, sovereign_core::error::AppError>
        {
            Ok(None)
        }
        async fn touch_ssh_key(
            &self,
            _id: sovereign_core::domain::id::SshKeyId,
            _at: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn create_credential(
            &self,
            _cred: sovereign_core::domain::ServerCredential,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn get_credential_by_hash(
            &self,
            _secret_hash: &str,
        ) -> Result<Option<sovereign_core::domain::ServerCredential>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn consume_enroll_credential(
            &self,
            _secret_hash: &str,
            _at: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<Option<sovereign_core::domain::ServerCredential>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn revoke_credentials(
            &self,
            _server_id: sovereign_core::domain::ServerId,
            _kind: Option<&str>,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn touch_credential(
            &self,
            _id: uuid::Uuid,
            _at: sovereign_core::domain::timestamp::Timestamp,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn append_app_metric(
            &self,
            _m: sovereign_core::domain::app_metric::AppMetric,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn list_app_metrics(
            &self,
            _a: sovereign_core::domain::id::AppId,
            _l: u32,
        ) -> Result<
            Vec<sovereign_core::domain::app_metric::AppMetric>,
            sovereign_core::error::AppError,
        > {
            Ok(vec![])
        }
        async fn get_git_source(
            &self,
            _app_id: sovereign_core::domain::id::AppId,
        ) -> Result<Option<sovereign_core::domain::GitSource>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn upsert_git_source(
            &self,
            _source: sovereign_core::domain::GitSource,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn delete_git_source(
            &self,
            _app_id: sovereign_core::domain::id::AppId,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn list_pollable_sources(
            &self,
        ) -> Result<Vec<sovereign_core::domain::GitSource>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn record_observed_commit(
            &self,
            _app_id: sovereign_core::domain::id::AppId,
            _expected_prev: Option<&str>,
            _commit: &str,
            _at: sovereign_core::domain::Timestamp,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn record_deployed_commit(
            &self,
            _app_id: sovereign_core::domain::id::AppId,
            _expected_prev: Option<&str>,
            _commit: &str,
            _at: sovereign_core::domain::Timestamp,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn insert_event(
            &self,
            _source: &str,
            _external_id: &str,
            _payload_hash: &str,
            _seen_at: sovereign_core::domain::Timestamp,
        ) -> Result<sovereign_core::domain::InsertEventOutcome, sovereign_core::error::AppError> {
            Ok(sovereign_core::domain::InsertEventOutcome::New)
        }
        async fn attach_job(
            &self,
            _source: &str,
            _external_id: &str,
            _job_id: sovereign_core::domain::id::JobId,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn count_inbox_since(
            &self,
            _source: &str,
            _since: sovereign_core::domain::Timestamp,
        ) -> Result<u32, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn list_recent_events(
            &self,
            _limit: u32,
        ) -> Result<Vec<sovereign_core::domain::InboxEvent>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn prune_inbox_before(
            &self,
            _cutoff: sovereign_core::domain::Timestamp,
        ) -> Result<u64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn insert_build_record(
            &self,
            _record: sovereign_core::domain::NewBuildRecord,
        ) -> Result<sovereign_core::domain::BuildRecord, sovereign_core::error::AppError> {
            Err(sovereign_core::error::AppError::internal("NoOpStorage"))
        }
        async fn get_build_record(
            &self,
            _id: sovereign_core::domain::BuildId,
        ) -> Result<Option<sovereign_core::domain::BuildRecord>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn list_build_records(
            &self,
            _app_id: sovereign_core::domain::AppId,
            _limit: u32,
        ) -> Result<Vec<sovereign_core::domain::BuildRecord>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn update_build_record_state(
            &self,
            _id: sovereign_core::domain::BuildId,
            _state: sovereign_core::domain::BuildState,
            _image_digest: Option<&str>,
            _error: Option<&str>,
            _log_ref: Option<&str>,
            _finished_at: Option<sovereign_core::domain::Timestamp>,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn enqueue_outbox(
            &self,
            _topic: &str,
            _payload_json: &str,
            _dedupe_key: Option<&str>,
            _correlation_id: Option<&str>,
            _now: sovereign_core::domain::Timestamp,
        ) -> Result<sovereign_core::domain::EnqueueOutcome, sovereign_core::error::AppError> {
            Ok(sovereign_core::domain::EnqueueOutcome::Enqueued(sovereign_core::domain::OutboxId::new()))
        }
        async fn claim_outbox_batch(
            &self,
            _now: sovereign_core::domain::Timestamp,
            _lease_secs: i64,
            _limit: u32,
        ) -> Result<Vec<sovereign_core::domain::OutboxMessage>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn settle_outbox(
            &self,
            _id: sovereign_core::domain::OutboxId,
            _success: bool,
            _error: Option<&str>,
            _next_try_at: Option<sovereign_core::domain::Timestamp>,
            _dead: bool,
            _now: sovereign_core::domain::Timestamp,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn count_pending_outbox(&self) -> Result<u64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn prune_delivered_outbox(
            &self,
            _cutoff: sovereign_core::domain::Timestamp,
        ) -> Result<u64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn list_outbox_subscriptions(
            &self,
            _topic: Option<&str>,
        ) -> Result<Vec<sovereign_core::domain::OutboxSubscription>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn add_outbox_subscription(
            &self,
            topic: &str,
            channel_id: uuid::Uuid,
            min_severity: &str,
            now: sovereign_core::domain::Timestamp,
        ) -> Result<sovereign_core::domain::OutboxSubscription, sovereign_core::error::AppError> {
            Ok(sovereign_core::domain::OutboxSubscription {
                id: uuid::Uuid::new_v4(),
                topic: topic.to_string(),
                channel_id,
                min_severity: min_severity.to_string(),
                enabled: true,
                created_at: now,
            })
        }
        async fn remove_outbox_subscription(
            &self,
            _topic: &str,
            _channel_id: uuid::Uuid,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(true)
        }
        async fn create_backup_set(
            &self,
            _backup_set: sovereign_core::domain::BackupSet,
            _artifacts: Vec<sovereign_core::domain::BackupArtifact>,
            _actor: &str,
        ) -> Result<sovereign_core::domain::BackupSet, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn get_backup_set(
            &self,
            _id: sovereign_core::domain::BackupId,
        ) -> Result<Option<sovereign_core::domain::BackupSet>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn list_backup_sets(
            &self,
            _limit: u32,
        ) -> Result<Vec<sovereign_core::domain::BackupSet>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn list_backup_artifacts(
            &self,
            _backup_set_id: sovereign_core::domain::BackupId,
        ) -> Result<Vec<sovereign_core::domain::BackupArtifact>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn update_backup_set_state(
            &self,
            _id: sovereign_core::domain::BackupId,
            _state: sovereign_core::domain::BackupSetState,
            _actor: &str,
        ) -> Result<sovereign_core::domain::BackupSet, sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn delete_backup_set(
            &self,
            _id: sovereign_core::domain::BackupId,
            _actor: &str,
        ) -> Result<(), sovereign_core::error::AppError> {
            unimplemented!()
        }
        async fn get_data_epoch(&self) -> Result<i64, sovereign_core::error::AppError> {
            Ok(0)
        }
        async fn increment_data_epoch(&self) -> Result<i64, sovereign_core::error::AppError> {
            Ok(1)
        }
        async fn upsert_cloud_credential(
            &self,
            _cred: sovereign_core::domain::CloudCredential,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn get_cloud_credential(
            &self,
            _provider: &str,
            _key_name: &str,
        ) -> Result<Option<sovereign_core::domain::CloudCredential>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn list_cloud_credentials(
            &self,
        ) -> Result<Vec<sovereign_core::domain::CloudCredential>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn delete_cloud_credential(
            &self,
            _provider: &str,
            _key_name: &str,
        ) -> Result<bool, sovereign_core::error::AppError> {
            Ok(false)
        }
        async fn get_preview_policy(
            &self,
            _app_id: sovereign_core::domain::AppId,
        ) -> Result<Option<sovereign_core::domain::PreviewPolicy>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn set_preview_policy(
            &self,
            _policy: &sovereign_core::domain::PreviewPolicy,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn create_preview(
            &self,
            _prev: &sovereign_core::domain::PreviewEnvironment,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn get_preview(
            &self,
            _id: sovereign_core::domain::PreviewId,
        ) -> Result<Option<sovereign_core::domain::PreviewEnvironment>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn get_preview_by_hostname(
            &self,
            _hostname: &str,
        ) -> Result<Option<sovereign_core::domain::PreviewEnvironment>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn find_open_preview(
            &self,
            _base_app_id: sovereign_core::domain::AppId,
            _branch: &str,
        ) -> Result<Option<sovereign_core::domain::PreviewEnvironment>, sovereign_core::error::AppError> {
            Ok(None)
        }
        async fn list_previews(
            &self,
            _base_app_id: sovereign_core::domain::AppId,
        ) -> Result<Vec<sovereign_core::domain::PreviewEnvironment>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn list_expired_previews(
            &self,
            _now: sovereign_core::domain::Timestamp,
        ) -> Result<Vec<sovereign_core::domain::PreviewEnvironment>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
        async fn update_preview_status(
            &self,
            _id: sovereign_core::domain::PreviewId,
            _status: sovereign_core::domain::PreviewStatus,
            _shadow_app_id: Option<sovereign_core::domain::AppId>,
            _image_ref: Option<&str>,
            _url: Option<&str>,
            _job_id: Option<sovereign_core::domain::JobId>,
            _now: sovereign_core::domain::Timestamp,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn update_preview_commit(
            &self,
            _id: sovereign_core::domain::PreviewId,
            _commit_sha: Option<&str>,
            _expires_at: Option<sovereign_core::domain::Timestamp>,
            _now: sovereign_core::domain::Timestamp,
        ) -> Result<(), sovereign_core::error::AppError> {
            Ok(())
        }
        async fn list_apps_by_kind(
            &self,
            _kind: sovereign_core::domain::AppKind,
        ) -> Result<Vec<sovereign_core::domain::App>, sovereign_core::error::AppError> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn help_lists_commands() {
        let reg = Arc::new(tokio::sync::RwLock::new(CommandRegistry::new()));
        let bc: Arc<dyn BindingCodeStore> = Arc::new(InMemoryBindingCodeStore::new());
        let bs: Arc<dyn BindingStore> = Arc::new(InMemoryBindingStore::new());
        let storage: Arc<dyn StoragePort> = Arc::new(NoOpStorage);
        let client = Arc::new(TelegramClient::new("test"));
        let built = builtins(reg.clone(), bc, bs, storage, client);
        *reg.write().await = built;

        let cmd = HelpCmd { registry: reg };
        let ctx = test_ctx(1);
        let result = cmd.run(&ctx, &[]).await.unwrap();
        match result {
            CommandResponse::Text(t) => {
                assert!(t.contains("/status"));
                assert!(t.contains("/deploy"));
            }
            _ => panic!("expected Text"),
        }
    }

    /// Every command the spec names for S5 must be registered.
    ///
    /// The registry is the bot's whole vocabulary: a command that is
    /// not registered is "unknown command" to the user, however
    /// carefully it was written.
    #[tokio::test]
    async fn the_registry_contains_every_spec_command() {
        let reg = Arc::new(tokio::sync::RwLock::new(CommandRegistry::new()));
        let bc: Arc<dyn BindingCodeStore> = Arc::new(InMemoryBindingCodeStore::new());
        let bs: Arc<dyn BindingStore> = Arc::new(InMemoryBindingStore::new());
        let storage: Arc<dyn StoragePort> = Arc::new(NoOpStorage);
        let client = Arc::new(TelegramClient::new("test"));
        let built = builtins(reg.clone(), bc, bs, storage, client);
        *reg.write().await = built;

        let registry = reg.read().await;
        for name in [
            "help",
            "start",
            "status",
            "apps",
            "doctor",
            "secret",
            "deploy",
            "rollback",
            "backup",
            "app",
            "service",
            "phpmyadmin",
            "le",
            "deployments",
            "watch",
            "unwatch",
            "audit",
            "notify",
        ] {
            assert!(
                registry.get(name).is_some(),
                "the command /{name} must be registered"
            );
        }
    }

    /// The host commands are mutating: they change the host. A
    /// command that is not counted as mutating would bypass the
    /// per-user rate limit — which is the control that stops one
    /// compromised phone from draining the fleet.
    #[tokio::test]
    async fn the_host_commands_are_mutating() {
        let reg = Arc::new(tokio::sync::RwLock::new(CommandRegistry::new()));
        let bc: Arc<dyn BindingCodeStore> = Arc::new(InMemoryBindingCodeStore::new());
        let bs: Arc<dyn BindingStore> = Arc::new(InMemoryBindingStore::new());
        let storage: Arc<dyn StoragePort> = Arc::new(NoOpStorage);
        let client = Arc::new(TelegramClient::new("test"));
        let built = builtins(reg.clone(), bc, bs, storage, client);
        *reg.write().await = built;

        let registry = reg.read().await;
        for name in ["app", "service", "phpmyadmin", "le"] {
            let cmd = registry.get(name).expect("registered");
            assert!(
                cmd.is_mutating(),
                "/{name} changes the host and must count against the rate limit"
            );
        }
    }

    /// The host commands must show a confirmation keyboard — that is
    /// the whole safety mechanism.
    #[tokio::test]
    async fn the_host_commands_ask_for_confirmation() {
        let reg = Arc::new(tokio::sync::RwLock::new(CommandRegistry::new()));
        let bc: Arc<dyn BindingCodeStore> = Arc::new(InMemoryBindingCodeStore::new());
        let bs: Arc<dyn BindingStore> = Arc::new(InMemoryBindingStore::new());
        let storage: Arc<dyn StoragePort> = Arc::new(NoOpStorage);
        let client = Arc::new(TelegramClient::new("test"));
        let built = builtins(reg.clone(), bc, bs, storage, client);
        *reg.write().await = built;

        let registry = reg.read().await;
        let ctx = test_ctx(1);

        // `/service restart nginx` must propose, not execute.
        let cmd = registry.get("service").expect("registered");
        let response = cmd
            .run(&ctx, &["restart".to_string(), "nginx".to_string()])
            .await
            .expect("runs");
        match response {
            CommandResponse::TextWithKeyboard { text, keyboard } => {
                assert!(text.contains("nginx"), "{text}");
                // The callback data must name the action, so the
                // confirmation gate can match it.
                let data: Vec<String> = keyboard
                    .inline_keyboard
                    .iter()
                    .flatten()
                    .map(|b| b.callback_data.clone().unwrap_or_default())
                    .collect();
                assert!(
                    data.iter().any(|d| d == "servicerestart:confirm:nginx"),
                    "the confirm button must carry the action and the subject: {data:?}"
                );
            }
            other => panic!("expected a confirmation keyboard, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_requires_code() {
        let bc: Arc<dyn BindingCodeStore> = Arc::new(InMemoryBindingCodeStore::new());
        let bs: Arc<dyn BindingStore> = Arc::new(InMemoryBindingStore::new());
        let cmd = StartCmd {
            binding_codes: bc,
            bindings: bs,
        };
        let ctx = test_ctx(123);
        let result = cmd.run(&ctx, &[]).await.unwrap();
        match result {
            CommandResponse::Text(t) => assert!(t.contains("Usage")),
            _ => panic!("expected Text"),
        }
    }

    #[tokio::test]
    async fn start_binds_valid_code() {
        let bc: Arc<dyn BindingCodeStore> = Arc::new(InMemoryBindingCodeStore::new());
        let bs: Arc<dyn BindingStore> = Arc::new(InMemoryBindingStore::new());
        let code = bc.create_code("alice").await.unwrap();
        let cmd = StartCmd {
            binding_codes: bc,
            bindings: bs.clone(),
        };
        let ctx = test_ctx(456);
        let result = cmd.run(&ctx, &[code]).await.unwrap();
        match result {
            CommandResponse::Text(t) => assert!(t.contains("Bound to user alice")),
            _ => panic!("expected Text"),
        }
        assert_eq!(
            bs.get_user_id(456).await.unwrap(),
            Some("alice".to_string())
        );
    }

    #[tokio::test]
    async fn status_empty_fleet() {
        let ctx = test_ctx(1);
        let cmd = StatusCmd;
        let result = cmd.run(&ctx, &[]).await.unwrap();
        match result {
            CommandResponse::Text(t) => assert!(t.contains("no apps")),
            _ => panic!("expected Text"),
        }
    }

    #[tokio::test]
    async fn deploy_requires_app() {
        let ctx = test_ctx(1);
        let cmd = DeployCmd;
        let err = cmd.run(&ctx, &[]).await.unwrap_err();
        assert!(matches!(err, ChatopsError::MissingArgument(_)));
    }

    #[tokio::test]
    async fn deploy_shows_error_for_missing_app() {
        let ctx = test_ctx(1);
        let cmd = DeployCmd;
        let err = cmd.run(&ctx, &["myapp".to_string()]).await.unwrap_err();
        assert!(matches!(err, ChatopsError::AppNotFound(_)));
    }

    #[tokio::test]
    async fn rollback_shows_error_for_missing_app() {
        let ctx = test_ctx(1);
        let cmd = RollbackCmd;
        let err = cmd.run(&ctx, &["myapp".to_string()]).await.unwrap_err();
        assert!(matches!(err, ChatopsError::AppNotFound(_)));
    }

    #[tokio::test]
    async fn backup_shows_error_for_missing_app() {
        let ctx = test_ctx(1);
        let cmd = BackupCmd;
        let err = cmd.run(&ctx, &["myapp".to_string()]).await.unwrap_err();
        assert!(matches!(err, ChatopsError::AppNotFound(_)));
    }

    #[test]
    fn deploy_is_mutating() {
        assert!(DeployCmd.is_mutating());
        assert!(RollbackCmd.is_mutating());
        assert!(BackupCmd.is_mutating());
        assert!(!StatusCmd.is_mutating());
        assert!(!AppsCmd.is_mutating());
        assert!(!HelpCmd {
            registry: Arc::new(tokio::sync::RwLock::new(CommandRegistry::new()))
        }
        .is_mutating());
    }

    #[test]
    fn format_age_seconds() {
        let now = sovereign_core::domain::timestamp::Timestamp::now();
        assert_eq!(format_age(now), "0s ago");
    }

    #[tokio::test]
    async fn watch_requires_app() {
        let ctx = test_ctx(1);
        let cmd = WatchCmd;
        let err = cmd.run(&ctx, &[]).await.unwrap_err();
        assert!(matches!(err, ChatopsError::MissingArgument(_)));
    }

    #[tokio::test]
    async fn watch_missing_app() {
        let ctx = test_ctx(1);
        let cmd = WatchCmd;
        let err = cmd
            .run(&ctx, &["nonexistent".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(err, ChatopsError::AppNotFound(_)));
    }

    #[tokio::test]
    async fn unwatch_returns_text() {
        let ctx = test_ctx(1);
        let cmd = UnwatchCmd;
        let result = cmd.run(&ctx, &[]).await.unwrap();
        match result {
            CommandResponse::Text(t) => assert!(t.contains("Stopped")),
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn watch_not_mutating() {
        assert!(!WatchCmd.is_mutating());
        assert!(!UnwatchCmd.is_mutating());
        assert!(!AuditCmd.is_mutating());
        assert!(!NotifyCmd.is_mutating());
    }

    #[tokio::test]
    async fn audit_returns_empty_for_noop() {
        let ctx = test_ctx(1);
        let cmd = AuditCmd;
        let result = cmd.run(&ctx, &[]).await.unwrap();
        match result {
            CommandResponse::Text(t) => assert!(t.contains("No audit events")),
            _ => panic!("expected Text"),
        }
    }

    #[tokio::test]
    async fn notify_usage_when_no_args() {
        let ctx = test_ctx(1);
        let cmd = NotifyCmd;
        let result = cmd.run(&ctx, &[]).await.unwrap();
        match result {
            CommandResponse::Text(t) => assert!(t.contains("Usage")),
            _ => panic!("expected Text"),
        }
    }

    #[tokio::test]
    async fn notify_sets_preference() {
        let ctx = test_ctx(1);
        let cmd = NotifyCmd;
        let result = cmd
            .run(&ctx, &["all".into(), "deploys".into()])
            .await
            .unwrap();
        match result {
            CommandResponse::Text(t) => {
                assert!(t.contains("all"));
                assert!(t.contains("deploys"));
            }
            _ => panic!("expected Text"),
        }
    }
}
