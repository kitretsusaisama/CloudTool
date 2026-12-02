//! The notifier port. Implemented in `sovereign-notify` against the
//! 10 in-tree channels (Log, Webhook, Slack, Discord, Telegram, SMTP,
//! PagerDuty, Opsgenie, Signal, ntfy). Adapters fan-out a single
//! `NotifyEvent` to one or more configured channels.
//!
//! The port is a **pure** interface: it does not know about storage
//! (channel configs are loaded by the adapter), the audit log, or
//! the CLI. A use case composes the notifier with the audit log if
//! it wants "every event also emits a notification."
//!
//! Per `docs/enterprise-readiness.md` §3, the channel roster is
//! the same shape as the operations runbook's 10 alerts.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::domain::timestamp::Timestamp;
use crate::error::AppError;

/// The 10 supported alert channels. The discriminant is the
/// stable string written to the `notifier_channel.kind` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// JSON line to stdout / journald. Always on by default.
    Log,
    /// Generic webhook (POST JSON).
    Webhook,
    /// Slack incoming webhook.
    Slack,
    /// Discord webhook.
    Discord,
    /// Telegram bot (via the chatops crate's client).
    Telegram,
    /// SMTP email.
    Email,
    /// PagerDuty Events API v2.
    Pagerduty,
    /// Opsgenie Alerts API.
    Opsgenie,
    /// Signal via signal-cli JSON-RPC.
    Signal,
    /// ntfy.sh (or self-hosted ntfy).
    Ntfy,
}

impl ChannelKind {
    pub const ALL: [ChannelKind; 10] = [
        Self::Log,
        Self::Webhook,
        Self::Slack,
        Self::Discord,
        Self::Telegram,
        Self::Email,
        Self::Pagerduty,
        Self::Opsgenie,
        Self::Signal,
        Self::Ntfy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Webhook => "webhook",
            Self::Slack => "slack",
            Self::Discord => "discord",
            Self::Telegram => "telegram",
            Self::Email => "email",
            Self::Pagerduty => "pagerduty",
            Self::Opsgenie => "opsgenie",
            Self::Signal => "signal",
            Self::Ntfy => "ntfy",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "log" => Some(Self::Log),
            "webhook" => Some(Self::Webhook),
            "slack" => Some(Self::Slack),
            "discord" => Some(Self::Discord),
            "telegram" => Some(Self::Telegram),
            "email" => Some(Self::Email),
            "pagerduty" => Some(Self::Pagerduty),
            "opsgenie" => Some(Self::Opsgenie),
            "signal" => Some(Self::Signal),
            "ntfy" => Some(Self::Ntfy),
            _ => None,
        }
    }
}

impl std::fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Severity. Maps to channel-specific colorings/priorities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifySeverity {
    Info,
    Warn,
    Error,
    Critical,
}

impl NotifySeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

impl std::fmt::Display for NotifySeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single notification event. The struct is the canonical wire
/// shape; the channel adapters serialize it into the channel's
/// native format (Slack blocks, PagerDuty Events v2, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyEvent {
    /// Severity / urgency.
    pub severity: NotifySeverity,
    /// Short, operator-readable title (e.g. "deploy failed: api").
    pub title: String,
    /// Long-form body. Plain text; channels that support markdown
    /// (Slack, Discord) will render a subset.
    pub body: String,
    /// Stable target identifier (e.g. "app:api", "deployment:42",
    /// "backup:abc"). Optional; used by the channel for grouping.
    pub target: Option<String>,
    /// Free-form structured payload. Channels may use this for
    /// dedupe keys, links, etc.
    #[serde(default)]
    pub payload: serde_json::Value,
    /// When the event was emitted. The notifier sets this on receipt.
    pub ts: Timestamp,
}

/// A configured channel. The `config` JSON shape is channel-specific.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelRecord {
    /// Stable ID (UUID).
    pub id: uuid::Uuid,
    /// Display label (operator-readable).
    pub label: String,
    /// The kind.
    pub kind: ChannelKind,
    /// Channel-specific configuration.
    /// - `log`: `{"format": "json" | "text"}`
    /// - `webhook`: `{"url": "https://...", "headers": {...}}`
    /// - `slack` / `discord`: `{"url": "https://hooks.../..."}`
    /// - `telegram`: `{"bot_token": "123:abc", "chat_id": 42}`
    /// - `email`: `{"smtp_url": "smtp://...", "from": "a@x", "to": ["b@x"]}`
    /// - `pagerduty`: `{"routing_key": "..."}`
    /// - `opsgenie`: `{"api_key": "...", "team": "..."}`
    /// - `signal`: `{"rpc_url": "http://127.0.0.1:8080", "recipient": "+1555..."}`
    /// - `ntfy`: `{"topic": "sovereign", "server": "https://ntfy.sh"}`
    pub config: serde_json::Value,
    /// Vault reference if sensitive credentials are kept out of cleartext config.
    #[serde(default)]
    pub config_secret_ref: Option<String>,
    /// Whether the channel is active. Disabled channels stay in the
    /// table so an audit trail of "we turned off Slack" exists.
    pub enabled: bool,
    /// When the channel was created.
    pub created_at: Timestamp,
}

/// New channel input.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewChannel {
    pub label: String,
    pub kind: ChannelKind,
    pub config: serde_json::Value,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Error type for notifier operations.
#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    #[error("invalid config for {kind}: {message}")]
    InvalidConfig { kind: ChannelKind, message: String },
    #[error("channel not found: {0}")]
    ChannelNotFound(String),
    #[error("upstream error from {kind}: {message}")]
    Upstream {
        kind: ChannelKind,
        status: Option<u16>,
        message: String,
    },
    #[error("config not parseable as JSON: {0}")]
    ConfigParse(String),
    #[error("ambiguous outcome from {kind}: {message}")]
    Ambiguous { kind: ChannelKind, message: String },
}

impl NotifyError {
    /// Classify the failure for outbox retry/backoff/deadletter logic.
    pub fn class(&self) -> crate::domain::ErrorClass {
        use crate::domain::ErrorClass;
        match self {
            Self::InvalidConfig { .. } | Self::ChannelNotFound(_) | Self::ConfigParse(_) => {
                ErrorClass::Permanent
            }
            Self::Ambiguous { .. } => ErrorClass::Ambiguous,
            Self::Upstream { status, message, .. } => {
                if let Some(code) = status {
                    match code {
                        429 | 500..=599 => ErrorClass::Retryable,
                        400..=499 => ErrorClass::Permanent,
                        _ => ErrorClass::Retryable,
                    }
                } else {
                    let lower = message.to_lowercase();
                    if lower.contains("timeout")
                        || lower.contains("connection refused")
                        || lower.contains("dns")
                        || lower.contains("reset")
                        || lower.contains("smtp 4")
                    {
                        ErrorClass::Retryable
                    } else {
                        ErrorClass::Permanent
                    }
                }
            }
        }
    }
}

impl From<NotifyError> for AppError {
    fn from(e: NotifyError) -> Self {
        match e {
            NotifyError::InvalidConfig { message, .. } | NotifyError::ConfigParse(message) => {
                AppError::validation(message)
            }
            NotifyError::ChannelNotFound(_id) => AppError::NotFound("notifier_channel"),
            NotifyError::Upstream { message, .. } => AppError::upstream(message),
            NotifyError::Ambiguous { message, .. } => AppError::upstream(message),
        }
    }
}

/// The notifier port. The single trait the use cases know about.
#[async_trait]
pub trait NotifierPort: Send + Sync {
    /// Send a single event to one specific channel. The channel is
    /// expected to be already configured and stored by the caller
    /// (typically `sovereign notify channel add`).
    async fn send(&self, channel: &ChannelRecord, event: &NotifyEvent) -> Result<(), NotifyError>;

    /// Send to every enabled channel whose kind matches. Convenience
    /// for the common "broadcast this event to all channels" case.
    /// The default implementation iterates the supplied slice and
    /// calls `send` for each.
    async fn broadcast(
        &self,
        channels: &[ChannelRecord],
        event: &NotifyEvent,
    ) -> Vec<(uuid::Uuid, Result<(), NotifyError>)> {
        let mut out = Vec::with_capacity(channels.len());
        for c in channels {
            if !c.enabled {
                continue;
            }
            let result = self.send(c, event).await;
            out.push((c.id, result));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_kind_roundtrip() {
        for k in ChannelKind::ALL {
            assert_eq!(ChannelKind::from_str(k.as_str()), Some(k));
        }
    }

    #[test]
    fn channel_kind_unknown_str_is_none() {
        assert_eq!(ChannelKind::from_str("carrier-pigeon"), None);
    }
}
