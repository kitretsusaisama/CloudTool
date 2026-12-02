//! The `Notifier` facade. Holds nothing; methods are static and
//! delegate to `channels::Dispatcher` (which dispatches to the
//! right adapter based on the channel kind) plus an optional
//! delivery logger that records every attempt to the
//! `notifier_event` table.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::time::Instant;

use sovereign_core::domain::ErrorClass;
use sovereign_core::ports::notifier::{ChannelRecord, NotifyEvent, NotifySeverity};
use tracing::{info, warn};

use crate::channels::Dispatcher;

/// The notifier. No state.
#[derive(Debug, Default, Clone, Copy)]
pub struct Notifier;

impl Notifier {
    /// Deliver `event` to `channel`. Latency and outcome are
    /// returned so the caller can log the delivery to the
    /// `notifier_event` table.
    pub async fn deliver(&self, channel: &ChannelRecord, event: &NotifyEvent) -> DeliveryResult {
        let start = Instant::now();
        let outcome = Dispatcher::dispatch(channel, event).await;
        let latency_ms = start.elapsed().as_millis() as i64;
        let class = outcome.as_ref().err().map(|e| e.class());
        match &outcome {
            Ok(()) => info!(
                channel = %channel.label,
                kind = %channel.kind,
                latency_ms,
                "delivered"
            ),
            Err(e) => warn!(
                channel = %channel.label,
                kind = %channel.kind,
                error = %e,
                latency_ms,
                "delivery failed"
            ),
        }
        DeliveryResult {
            status: if outcome.is_ok() {
                "ok".to_string()
            } else {
                "error".to_string()
            },
            error_message: outcome.err().map(|e| e.to_string()),
            class,
            latency_ms,
        }
    }

    /// Convenience: severity-as-error helper for callers that just
    /// want to emit a critical alert.
    pub async fn critical(
        &self,
        channel: &ChannelRecord,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> DeliveryResult {
        let event = NotifyEvent {
            severity: NotifySeverity::Critical,
            title: title.into(),
            body: body.into(),
            target: None,
            payload: serde_json::Value::Null,
            ts: sovereign_core::domain::timestamp::Timestamp::now(),
        };
        self.deliver(channel, &event).await
    }
}

/// The result of a single delivery attempt. The CLI / API layer
/// persists this to `notifier_event`.
#[derive(Debug, Clone)]
pub struct DeliveryResult {
    pub status: String,
    pub error_message: Option<String>,
    pub class: Option<ErrorClass>,
    pub latency_ms: i64,
}
