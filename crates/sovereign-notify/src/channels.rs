#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use sovereign_core::ports::notifier::{
    ChannelKind, ChannelRecord, NotifierPort, NotifyError, NotifyEvent,
};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

fn http() -> Client {
    Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .unwrap_or_else(|_| Client::new())
}

#[derive(Debug, Clone, Default)]
pub struct LogChannel;

impl LogChannel {
    pub fn new(_config: serde_json::Value) -> Result<Self, NotifyError> {
        // Reject unknown formats at construction time so a typo
        // is caught at `notify channel add` rather than at send-time.
        if let Some(fmt) = _config.get("format").and_then(|v| v.as_str()) {
            if !matches!(fmt, "json" | "text") {
                return Err(NotifyError::InvalidConfig {
                    kind: ChannelKind::Log,
                    message: format!("`format` must be one of `json`, `text`; got `{fmt}`"),
                });
            }
        }
        Ok(Self)
    }
}

#[async_trait]
impl NotifierPort for LogChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        match channel
            .config
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("json")
        {
            "text" => info!(
                target: "sovereign.notify",
                "[{}] channel={} title={} body={}",
                event.severity, channel.label, event.title, event.body,
            ),
            _ => info!(
                target: "sovereign.notify",
                channel = %channel.label,
                severity = %event.severity,
                title = %event.title,
                body = %event.body,
                target = ?event.target,
                payload = %event.payload,
                "notify"
            ),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebhookConfig {
    pub url: String,
    #[serde(default)]
    pub headers: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct WebhookChannel {
    cfg: WebhookConfig,
    http: Client,
}

impl WebhookChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: WebhookConfig =
            serde_json::from_value(config.clone()).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Webhook,
                message: e.to_string(),
            })?;
        if cfg.url.is_empty() {
            return Err(NotifyError::InvalidConfig {
                kind: ChannelKind::Webhook,
                message: "url is empty".to_string(),
            });
        }
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for WebhookChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let mut req = self.http.post(&self.cfg.url).json(&event);
        for (k, v) in &self.cfg.headers {
            if let Some(s) = v.as_str() {
                req = req.header(k, s);
            }
        }
        let resp = req.send().await.map_err(|e| NotifyError::Upstream {
            kind: ChannelKind::Webhook,
            status: e.status().map(|s| s.as_u16()),
            message: format!("{}: {e}", channel.label),
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Webhook,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", &body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "webhook delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackConfig {
    #[serde(alias = "webhook_url")]
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub icon_emoji: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SlackChannel {
    cfg: SlackConfig,
    http: Client,
}

impl SlackChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: SlackConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Slack,
                message: e.to_string(),
            })?;
        if cfg.url.is_empty() {
            return Err(NotifyError::InvalidConfig {
                kind: ChannelKind::Slack,
                message: "url is empty".to_string(),
            });
        }
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for SlackChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let color = match event.severity {
            sovereign_core::ports::notifier::NotifySeverity::Info => "#36a64f",
            sovereign_core::ports::notifier::NotifySeverity::Warn => "#daa038",
            sovereign_core::ports::notifier::NotifySeverity::Error => "#d93025",
            sovereign_core::ports::notifier::NotifySeverity::Critical => "#7b1fa2",
        };
        let mut payload = json!({
            "attachments": [{
                "color": color,
                "title": event.title,
                "text": event.body,
                "ts": event.ts.0,
            }]
        });
        if let Some(t) = &event.target {
            payload["attachments"][0]["fields"] =
                json!([{"title": "target", "value": t, "short": true}]);
        }
        if let Some(u) = &self.cfg.username {
            payload["username"] = json!(u);
        }
        if let Some(i) = &self.cfg.icon_emoji {
            payload["icon_emoji"] = json!(i);
        }
        let resp = self
            .http
            .post(&self.cfg.url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Slack,
                status: e.status().map(|s| s.as_u16()),
                message: format!("{e}"),
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Slack,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "slack delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordConfig {
    #[serde(alias = "webhook_url")]
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct DiscordChannel {
    cfg: DiscordConfig,
    http: Client,
}

impl DiscordChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: DiscordConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Discord,
                message: e.to_string(),
            })?;
        if cfg.url.is_empty() {
            return Err(NotifyError::InvalidConfig {
                kind: ChannelKind::Discord,
                message: "url is empty".to_string(),
            });
        }
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for DiscordChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let color = match event.severity {
            sovereign_core::ports::notifier::NotifySeverity::Info => 0x36a64f,
            sovereign_core::ports::notifier::NotifySeverity::Warn => 0xdaa038,
            sovereign_core::ports::notifier::NotifySeverity::Error => 0xd93025,
            sovereign_core::ports::notifier::NotifySeverity::Critical => 0x7b1fa2,
        };
        let payload = json!({
            "embeds": [{
                "title": event.title,
                "description": event.body,
                "color": color,
            }]
        });
        let resp = self
            .http
            .post(&self.cfg.url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Discord,
                status: e.status().map(|s| s.as_u16()),
                message: format!("{e}"),
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Discord,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "discord delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub chat_id: i64,
}

#[derive(Debug, Clone)]
pub struct TelegramChannel {
    cfg: TelegramConfig,
    http: Client,
}

impl TelegramChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: TelegramConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Telegram,
                message: e.to_string(),
            })?;
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for TelegramChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let emoji = match event.severity {
            sovereign_core::ports::notifier::NotifySeverity::Info => "\u{2139}\u{fe0f}",
            sovereign_core::ports::notifier::NotifySeverity::Warn => "\u{26a0}\u{fe0f}",
            sovereign_core::ports::notifier::NotifySeverity::Error => "\u{1f534}",
            sovereign_core::ports::notifier::NotifySeverity::Critical => "\u{1f6a8}",
        };
        let text = format!("{emoji} *{}*\n{}", event.title, event.body);
        let url = format!(
            "https://api.telegram.org/bot{}/sendMessage",
            self.cfg.bot_token
        );
        let payload = json!({
            "chat_id": self.cfg.chat_id,
            "text": text,
            "parse_mode": "Markdown",
            "disable_web_page_preview": true,
        });
        let resp = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Telegram,
                status: e.status().map(|s| s.as_u16()),
                message: format!("{e}"),
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Telegram,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "telegram delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EmailConfig {
    #[serde(alias = "smtp_host")]
    pub smtp_url: String,
    pub from: String,
    pub to: Vec<String>,
    #[serde(default)]
    pub subject_prefix: Option<String>,
}

#[cfg(feature = "email")]
#[derive(Debug, Clone)]
pub struct EmailChannel {
    cfg: EmailConfig,
}

#[cfg(feature = "email")]
impl EmailChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: EmailConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Email,
                message: e.to_string(),
            })?;
        if cfg.to.is_empty() {
            return Err(NotifyError::InvalidConfig {
                kind: ChannelKind::Email,
                message: "to[] is empty".to_string(),
            });
        }
        Ok(Self { cfg })
    }
}

#[cfg(feature = "email")]
#[async_trait]
impl NotifierPort for EmailChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        use lettre::message::Message;
        use lettre::transport::smtp::SmtpTransport;
        use lettre::Transport;
        let start = Instant::now();
        let prefix = self
            .cfg
            .subject_prefix
            .clone()
            .unwrap_or_else(|| "[sovereign]".to_string());
        let subject = format!("{prefix} {}", event.title);
        let body = format!(
            "Severity: {}\nTarget: {}\n\n{}\n",
            event.severity,
            event.target.as_deref().unwrap_or("-"),
            event.body
        );
        let mut builder =
            Message::builder().from(self.cfg.from.parse().map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Email,
                message: format!("from: {e}"),
            })?);
        for to in &self.cfg.to {
            builder = builder.to(to.parse().map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Email,
                message: format!("to {to}: {e}"),
            })?);
        }
        let email = builder
            .subject(subject)
            .body(body)
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Email,
                message: format!("build: {e}"),
            })?;
        let transport = SmtpTransport::from_url(&self.cfg.smtp_url)
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Email,
                message: format!("smtp: {e}"),
            })?
            .build();
        transport.send(&email).map_err(|e| NotifyError::Upstream {
            kind: ChannelKind::Email,
            message: format!("send: {e}"),
        })?;
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "email delivered");
        Ok(())
    }
}

#[cfg(not(feature = "email"))]
pub struct EmailChannel;

#[cfg(not(feature = "email"))]
impl EmailChannel {
    pub fn new(_config: serde_json::Value) -> Result<Self, NotifyError> {
        Err(NotifyError::InvalidConfig {
            kind: ChannelKind::Email,
            message: "sovereign was built without the 'email' feature; rebuild with --features sovereign-notify/email".to_string(),
        })
    }
}

#[cfg(not(feature = "email"))]
#[async_trait]
impl NotifierPort for EmailChannel {
    async fn send(
        &self,
        _channel: &ChannelRecord,
        _event: &NotifyEvent,
    ) -> Result<(), NotifyError> {
        unreachable!("the constructor refused to build this adapter")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PagerDutyConfig {
    pub routing_key: String,
}

#[derive(Debug, Clone)]
pub struct PagerDutyChannel {
    cfg: PagerDutyConfig,
    http: Client,
}

impl PagerDutyChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: PagerDutyConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Pagerduty,
                message: e.to_string(),
            })?;
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for PagerDutyChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let action = match event.severity {
            sovereign_core::ports::notifier::NotifySeverity::Critical => "trigger",
            sovereign_core::ports::notifier::NotifySeverity::Error => "trigger",
            sovereign_core::ports::notifier::NotifySeverity::Warn => "trigger",
            sovereign_core::ports::notifier::NotifySeverity::Info => "resolve",
        };
        let payload = json!({
            "routing_key": self.cfg.routing_key,
            "event_action": action,
            "dedup_key": event.target.clone().unwrap_or_else(|| event.title.clone()),
            "payload": {
                "summary": format!("{}: {}", event.severity, event.title),
                "source": "sovereign",
                "severity": event.severity.as_str(),
                "custom_details": {
                    "body": event.body,
                    "target": event.target,
                }
            }
        });
        let resp = self
            .http
            .post("https://events.pagerduty.com/v2/enqueue")
            .json(&payload)
            .send()
            .await
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Pagerduty,
                status: e.status().map(|s| s.as_u16()),
                message: format!("{e}"),
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Pagerduty,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), action, "pagerduty delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpsgenieConfig {
    pub api_key: String,
    #[serde(default = "default_opsgenie_region")]
    pub region: String,
    #[serde(default)]
    pub team: Option<String>,
}

fn default_opsgenie_region() -> String {
    "us".to_string()
}

#[derive(Debug, Clone)]
pub struct OpsgenieChannel {
    cfg: OpsgenieConfig,
    http: Client,
}

impl OpsgenieChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: OpsgenieConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Opsgenie,
                message: e.to_string(),
            })?;
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for OpsgenieChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let base = match self.cfg.region.as_str() {
            "eu" => "https://api.eu.opsgenie.com",
            _ => "https://api.opsgenie.com",
        };
        let url = format!("{base}/v2/alerts");
        let mut payload = json!({
            "message": event.title,
            "description": event.body,
            "priority": match event.severity {
                sovereign_core::ports::notifier::NotifySeverity::Info => "P5",
                sovereign_core::ports::notifier::NotifySeverity::Warn => "P4",
                sovereign_core::ports::notifier::NotifySeverity::Error => "P3",
                sovereign_core::ports::notifier::NotifySeverity::Critical => "P1",
            },
        });
        if let Some(t) = self.cfg.team.clone() {
            payload["teams"] = json!([{ "name": t }]);
        }
        if let Some(t) = &event.target {
            payload["alias"] = json!(t);
        }
        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("GenieKey {}", self.cfg.api_key))
            .json(&payload)
            .send()
            .await
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Opsgenie,
                status: e.status().map(|s| s.as_u16()),
                message: format!("{e}"),
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Opsgenie,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "opsgenie delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignalConfig {
    pub rpc_url: String,
    pub recipient: String,
    #[serde(default)]
    pub account: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SignalChannel {
    cfg: SignalConfig,
    http: Client,
}

impl SignalChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: SignalConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Signal,
                message: e.to_string(),
            })?;
        if cfg.rpc_url.is_empty() || cfg.recipient.is_empty() {
            return Err(NotifyError::InvalidConfig {
                kind: ChannelKind::Signal,
                message: "rpc_url or recipient is empty".to_string(),
            });
        }
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for SignalChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let text = format!("[{}] {}\n{}", event.severity, event.title, event.body);
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": "send",
            "id": uuid::Uuid::new_v4().to_string(),
            "params": {
                "recipient": [self.cfg.recipient.clone()],
                "message": text,
            }
        });
        if let Some(a) = &self.cfg.account {
            payload["params"]["account"] = json!(a);
        }
        let resp = self
            .http
            .post(&self.cfg.rpc_url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| NotifyError::Upstream {
                kind: ChannelKind::Signal,
                status: e.status().map(|s| s.as_u16()),
                message: format!("{e}"),
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Signal,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "signal delivered");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct NtfyConfig {
    pub topic: String,
    #[serde(default = "default_ntfy_server")]
    pub server: String,
    #[serde(default)]
    pub auth_token: Option<String>,
}

fn default_ntfy_server() -> String {
    "https://ntfy.sh".to_string()
}

#[derive(Debug, Clone)]
pub struct NtfyChannel {
    cfg: NtfyConfig,
    http: Client,
}

impl NtfyChannel {
    pub fn new(config: serde_json::Value) -> Result<Self, NotifyError> {
        let cfg: NtfyConfig =
            serde_json::from_value(config).map_err(|e| NotifyError::InvalidConfig {
                kind: ChannelKind::Ntfy,
                message: e.to_string(),
            })?;
        if cfg.topic.is_empty() {
            return Err(NotifyError::InvalidConfig {
                kind: ChannelKind::Ntfy,
                message: "topic is empty".to_string(),
            });
        }
        Ok(Self { cfg, http: http() })
    }
}

#[async_trait]
impl NotifierPort for NtfyChannel {
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        let start = Instant::now();
        let url = format!(
            "{}/{}",
            self.cfg.server.trim_end_matches('/'),
            self.cfg.topic
        );
        let priority = match event.severity {
            sovereign_core::ports::notifier::NotifySeverity::Info => "3",
            sovereign_core::ports::notifier::NotifySeverity::Warn => "4",
            sovereign_core::ports::notifier::NotifySeverity::Error => "5",
            sovereign_core::ports::notifier::NotifySeverity::Critical => "5",
        };
        let tags = format!("sovereign,{}", event.severity.as_str());
        let body = format!("{}\n{}", event.title, event.body);
        let mut req = self
            .http
            .post(&url)
            .header("Title", &event.title)
            .header("Priority", priority)
            .header("Tags", tags)
            .body(body);
        if let Some(t) = &self.cfg.auth_token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.map_err(|e| NotifyError::Upstream {
            kind: ChannelKind::Ntfy,
            status: e.status().map(|s| s.as_u16()),
            message: format!("{e}"),
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(NotifyError::Upstream {
                kind: ChannelKind::Ntfy,
                status: Some(status.as_u16()),
                message: format!("{status}: {}", body.chars().take(500).collect::<String>()),
            });
        }
        info!(channel = %channel.label, latency_ms = %start.elapsed().as_millis(), "ntfy delivered");
        Ok(())
    }
}

pub struct Dispatcher;

impl Dispatcher {
    pub async fn dispatch(channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError> {
        match channel.kind {
            ChannelKind::Log => {
                LogChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Webhook => {
                WebhookChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Slack => {
                SlackChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Discord => {
                DiscordChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Telegram => {
                TelegramChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Email => {
                EmailChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Pagerduty => {
                PagerDutyChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Opsgenie => {
                OpsgenieChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Signal => {
                SignalChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
            ChannelKind::Ntfy => {
                NtfyChannel::new(channel.config.clone())?
                    .send(channel, event)
                    .await
            }
        }
    }
}

pub type AnyChannel = Arc<dyn NotifierPort>;
