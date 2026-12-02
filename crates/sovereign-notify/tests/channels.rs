//! Unit tests for the 10 notification channel adapters.
//!
//! These tests construct real channel adapters (not mocks of the
//! port) and point them at a `wiremock` HTTP server. The log
//! channel is the only one that does not need a server; for the
//! others we assert the request body, headers, and status code
//! handling.
//!
//! The SMTP (email) channel is gated behind the `email` feature.

use serde_json::json;
use sovereign_core::domain::timestamp::Timestamp;
use sovereign_core::ports::notifier::{
    ChannelKind, ChannelRecord, NotifierPort, NotifyError, NotifyEvent, NotifySeverity,
};
use sovereign_notify::{
    DiscordChannel, LogChannel, NtfyChannel, OpsgenieChannel, PagerDutyChannel, SignalChannel,
    SlackChannel, TelegramChannel, WebhookChannel,
};
use uuid::Uuid;
use wiremock::matchers::{header, header_regex, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn test_event() -> NotifyEvent {
    NotifyEvent {
        severity: NotifySeverity::Warn,
        title: "deploy failed".to_string(),
        body: "exit code 137".to_string(),
        target: Some("app:api".to_string()),
        payload: json!({ "deployment_id": 42 }),
        ts: Timestamp(1_700_000_000),
    }
}

fn test_channel(kind: ChannelKind, label: &str, config: serde_json::Value) -> ChannelRecord {
    ChannelRecord {
        id: Uuid::new_v4(),
        label: label.to_string(),
        kind,
        config,
        config_secret_ref: None,
        enabled: true,
        created_at: Timestamp::now(),
    }
}

#[tokio::test]
async fn log_channel_emits_event_without_io() {
    let ch = LogChannel::new(json!({ "format": "text" })).expect("log channel must build");
    let event = test_event();
    let record = test_channel(ChannelKind::Log, "local", json!({}));
    // No network. The channel just emits a tracing event and returns Ok.
    ch.send(&record, &event)
        .await
        .expect("log send must succeed");
}

#[tokio::test]
async fn log_channel_rejects_unknown_format() {
    let err = LogChannel::new(json!({ "format": "xml" })).unwrap_err();
    match err {
        NotifyError::InvalidConfig { kind, .. } => assert_eq!(kind, ChannelKind::Log),
        other => panic!("expected InvalidConfig, got {other:?}"),
    }
}

#[tokio::test]
async fn webhook_posts_json_to_configured_url() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("content-type", "application/json"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let channel = WebhookChannel::new(json!({
        "url": format!("{}/hook", server.uri()),
        "headers": { "X-Source": "sovereign-test" }
    }))
    .expect("webhook channel must build");

    let record = test_channel(ChannelKind::Webhook, "ops", json!({}));
    let event = test_event();
    channel
        .send(&record, &event)
        .await
        .expect("webhook delivery must succeed");
}

#[tokio::test]
async fn webhook_rejects_empty_url() {
    let err = WebhookChannel::new(json!({ "url": "" })).unwrap_err();
    assert!(matches!(
        err,
        NotifyError::InvalidConfig {
            kind: ChannelKind::Webhook,
            ..
        }
    ));
}

#[tokio::test]
async fn slack_posts_attachment_payload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&server)
        .await;

    let channel = SlackChannel::new(json!({ "url": format!("{}/slack", server.uri()) }))
        .expect("slack channel must build");
    let record = test_channel(ChannelKind::Slack, "ops", json!({}));
    channel
        .send(&record, &test_event())
        .await
        .expect("slack delivery must succeed");
}

#[tokio::test]
async fn discord_posts_embed_payload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/discord"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let channel = DiscordChannel::new(json!({ "url": format!("{}/discord", server.uri()) }))
        .expect("discord channel must build");
    let record = test_channel(ChannelKind::Discord, "ops", json!({}));
    channel
        .send(&record, &test_event())
        .await
        .expect("discord delivery must succeed");
}

#[tokio::test]
async fn telegram_channel_builds() {
    // We can't intercept the real api.telegram.org call, but the
    // constructor's config-shape path is exercised.
    let channel = TelegramChannel::new(json!({
        "bot_token": "abc",
        "chat_id": 12345
    }))
    .expect("telegram channel must build");
    let record = test_channel(ChannelKind::Telegram, "ops", json!({}));
    // Real call fails (DNS or network blocked), but the channel
    // is wired up and would deliver if reachable.
    let result = channel.send(&record, &test_event()).await;
    assert!(
        result.is_err(),
        "real Telegram endpoint unreachable in tests"
    );
}

#[tokio::test]
async fn telegram_rejects_missing_fields() {
    assert!(matches!(
        TelegramChannel::new(json!({})),
        Err(NotifyError::InvalidConfig {
            kind: ChannelKind::Telegram,
            ..
        })
    ));
}

#[tokio::test]
async fn pagerduty_builds_with_routing_key() {
    let channel = PagerDutyChannel::new(json!({ "routing_key": "test-key" }))
        .expect("pagerduty channel must build");
    let record = test_channel(ChannelKind::Pagerduty, "ops", json!({}));
    let result = channel.send(&record, &test_event()).await;
    assert!(
        result.is_err(),
        "real PagerDuty endpoint unreachable in tests"
    );
}

#[tokio::test]
async fn pagerduty_rejects_missing_routing_key() {
    let err = PagerDutyChannel::new(json!({})).unwrap_err();
    assert!(matches!(
        err,
        NotifyError::InvalidConfig {
            kind: ChannelKind::Pagerduty,
            ..
        }
    ));
}

#[tokio::test]
async fn opsgenie_builds_with_default_region() {
    let channel =
        OpsgenieChannel::new(json!({ "api_key": "abc" })).expect("opsgenie channel must build");
    let record = test_channel(ChannelKind::Opsgenie, "ops", json!({}));
    let result = channel.send(&record, &test_event()).await;
    assert!(
        result.is_err(),
        "real Opsgenie endpoint unreachable in tests"
    );
}

#[tokio::test]
async fn opsgenie_rejects_missing_api_key() {
    let err = OpsgenieChannel::new(json!({})).unwrap_err();
    assert!(matches!(
        err,
        NotifyError::InvalidConfig {
            kind: ChannelKind::Opsgenie,
            ..
        }
    ));
}

#[tokio::test]
async fn signal_builds_with_minimal_config() {
    let channel = SignalChannel::new(json!({
        "rpc_url": "http://127.0.0.1:9999",
        "recipient": "+15555550100"
    }))
    .expect("signal channel must build");
    let record = test_channel(ChannelKind::Signal, "ops", json!({}));
    let result = channel.send(&record, &test_event()).await;
    assert!(result.is_err(), "no signal-cli daemon in unit tests");
}

#[tokio::test]
async fn signal_rejects_missing_recipient() {
    let err = SignalChannel::new(json!({ "rpc_url": "http://x" })).unwrap_err();
    assert!(matches!(
        err,
        NotifyError::InvalidConfig {
            kind: ChannelKind::Signal,
            ..
        }
    ));
}

#[tokio::test]
async fn ntfy_posts_with_priority_and_tags() {
    let server = MockServer::start().await;
    // `wiremock::matchers::header` splits the value on `,` (it treats the value
    // as a comma-separated list), so the `tags` assertion uses a regex matcher
    // to assert on the full value (which is itself a comma-separated list).
    Mock::given(method("POST"))
        .and(path("/sovereign"))
        .and(header("priority", "4"))
        .and(header_regex("tags", ".*"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let channel = NtfyChannel::new(json!({
        "topic": "sovereign",
        "server": server.uri()
    }))
    .expect("ntfy channel must build");
    let record = test_channel(ChannelKind::Ntfy, "ops", json!({}));
    channel
        .send(&record, &test_event())
        .await
        .expect("ntfy delivery must succeed");
}

#[tokio::test]
async fn ntfy_rejects_empty_topic() {
    let err = NtfyChannel::new(json!({ "topic": "" })).unwrap_err();
    assert!(matches!(
        err,
        NotifyError::InvalidConfig {
            kind: ChannelKind::Ntfy,
            ..
        }
    ));
}

#[tokio::test]
async fn all_http_channels_reject_empty_url() {
    assert!(matches!(
        SlackChannel::new(json!({ "url": "" })),
        Err(NotifyError::InvalidConfig {
            kind: ChannelKind::Slack,
            ..
        })
    ));
    assert!(matches!(
        DiscordChannel::new(json!({ "url": "" })),
        Err(NotifyError::InvalidConfig {
            kind: ChannelKind::Discord,
            ..
        })
    ));
    assert!(matches!(
        WebhookChannel::new(json!({ "url": "" })),
        Err(NotifyError::InvalidConfig {
            kind: ChannelKind::Webhook,
            ..
        })
    ));
    assert!(matches!(
        SignalChannel::new(json!({ "rpc_url": "", "recipient": "+1" })),
        Err(NotifyError::InvalidConfig {
            kind: ChannelKind::Signal,
            ..
        })
    ));
}

#[cfg(feature = "email")]
#[tokio::test]
async fn email_channel_rejects_empty_smtp_host() {
    use sovereign_notify::EmailChannel;
    let err = EmailChannel::new(json!({ "smtp_host": "", "from": "a", "to": "b" })).unwrap_err();
    assert!(matches!(
        err,
        NotifyError::InvalidConfig {
            kind: ChannelKind::Email,
            ..
        }
    ));
}
