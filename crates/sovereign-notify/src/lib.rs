//! Notification adapter: 10 in-tree channels.
//!
//! Per `docs/enterprise-readiness.md` §3 (the 10 alert channels
//! listed in `docs/operations-runbook.md` §3.1-3.10), the
//! in-tree channel roster is:
//!
//! | kind       | transport                       | new dep |
//! |------------|----------------------------------|---------|
//! | `log`       | stdout / journald (tracing)      | (none)  |
//! | `webhook`   | HTTP POST JSON                   | (none)  |
//! | `slack`     | incoming webhook (Block Kit)     | (none)  |
//! | `discord`   | webhook (embeds)                 | (none)  |
//! | `telegram`  | Bot API (sovereign-chatops)      | (none)  |
//! | `email`     | SMTP (lettre)                    | lettre  |
//! | `pagerduty` | Events API v2                    | (none)  |
//! | `opsgenie`  | Alerts API                       | (none)  |
//! | `signal`    | signal-cli JSON-RPC              | (none)  |
//! | `ntfy`      | HTTP POST                        | (none)  |
//!
//! The port trait is `sovereign_core::ports::NotifierPort`. Each
//! channel is a `pub struct XxxChannel` with a `new(config)`
//! constructor that validates the config. The dispatcher
//! (`Notifier`) holds the static set of channel adapters and
//! fans out a single `NotifyEvent` to whichever channels the
//! caller asked for.

#![deny(unsafe_code)]
#![allow(missing_docs)]

pub mod channels;
pub mod notifier;

pub use channels::{
    DiscordChannel, EmailChannel, LogChannel, NtfyChannel, OpsgenieChannel, PagerDutyChannel,
    SignalChannel, SlackChannel, TelegramChannel, WebhookChannel,
};
pub use notifier::Notifier;

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
