// Storage tests for the three modules that had no coverage at all:
// the notifier channel registry, the app-metric windows, and the
// SSH-key / join-token registry.
//
// These are the parts of the storage adapter that no other test
// exercised, and they are the reason the adapter sat at 75% line
// coverage — below the 80% the F3 definition of done asks for. The
// CI gate is now enforced, so this file is what keeps it honest.

use sovereign_core::domain::{
    credential_kind, AppId, AppMetric, NewApp, NewSshKey, ServerCredential, SshKeyId, Timestamp,
};
use sovereign_core::ports::notifier::ChannelKind;
use sovereign_core::ports::notifier::ChannelRecord;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

/// A uniquely-named in-memory database, so the tests can run in
/// parallel without contending on a file lock.
///
/// The concrete `SqliteState` is returned (not just the trait object)
/// so a test can reach the pool for a table the `StoragePort` does
/// not expose a reader for.
async fn fresh(tag: &str) -> SqliteState {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("storage-extra-{}-{}-{n}", tag, std::process::id());
    SqliteState::open_in_memory_named(&name)
        .await
        .expect("open in-memory")
}

fn channel(label: &str, kind: ChannelKind, enabled: bool) -> ChannelRecord {
    ChannelRecord {
        id: uuid::Uuid::new_v4(),
        label: label.to_string(),
        kind,
        config: serde_json::json!({"url": "https://example.invalid/hook"}),
        config_secret_ref: None,
        enabled,
        created_at: Timestamp::now(),
    }
}

// ---------------------------------------------------------------------------
// Notifier channels
// ---------------------------------------------------------------------------

/// A channel round-trips through the database with its config
/// intact.
#[tokio::test]
async fn notifier_channel_round_trips() {
    let s = fresh("notifier").await;
    let original = channel("ops-slack", ChannelKind::Slack, true);
    s.create_notifier_channel(&original).await.expect("create");

    let listed = s.list_notifier_channels().await.expect("list");
    assert_eq!(listed.len(), 1);
    let got = &listed[0];
    assert_eq!(got.id, original.id);
    assert_eq!(got.label, "ops-slack");
    assert_eq!(got.kind, ChannelKind::Slack);
    assert!(got.enabled);
    assert_eq!(
        got.config["url"], "https://example.invalid/hook",
        "the channel config must survive the round-trip"
    );
}

/// Disabling a channel is a soft delete: the row stays (so the audit
/// trail of "we turned Slack off" survives) but it is marked disabled.
#[tokio::test]
async fn notifier_channel_disable_is_a_soft_delete() {
    let s = fresh("notifier-disable").await;
    let original = channel("ops-slack", ChannelKind::Slack, true);
    s.create_notifier_channel(&original).await.expect("create");

    s.disable_notifier_channel(original.id)
        .await
        .expect("disable");

    let listed = s.list_notifier_channels().await.expect("list");
    assert_eq!(
        listed.len(),
        1,
        "the row must survive a disable — it is the audit trail"
    );
    assert!(!listed[0].enabled, "the channel must be marked disabled");
}

/// Disabling a channel that does not exist is a `NotFound`, not a
/// silent success — the caller asked to disable something specific.
#[tokio::test]
async fn disabling_an_unknown_channel_is_not_found() {
    let s = fresh("notifier-missing").await;
    let err = s
        .disable_notifier_channel(uuid::Uuid::new_v4())
        .await
        .expect_err("must not succeed");
    assert!(matches!(err, sovereign_core::error::AppError::NotFound(_)));
}

/// Several channels can coexist and are listed newest-first.
#[tokio::test]
async fn notifier_channels_are_listed_newest_first() {
    let s = fresh("notifier-many").await;
    let first = channel("first", ChannelKind::Log, true);
    let second = channel("second", ChannelKind::Webhook, false);
    s.create_notifier_channel(&first).await.expect("create");
    s.create_notifier_channel(&second).await.expect("create");

    let listed = s.list_notifier_channels().await.expect("list");
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed[0].label, "second",
        "the newer channel must come first"
    );
    assert!(!listed[0].enabled, "a disabled channel is still listed");
}

/// A delivery attempt is logged with its outcome, including the
/// error message and the latency.
#[tokio::test]
async fn notifier_delivery_is_logged() {
    let s = fresh("notifier-log").await;
    let ch = channel("ops-slack", ChannelKind::Slack, true);
    s.create_notifier_channel(&ch).await.expect("create");

    s.log_notifier_delivery(
        ch.id,
        "error",
        "deploy failed: api",
        "the container did not become healthy",
        Some("app:api"),
        "failed",
        Some("timeout after 5s"),
        5001,
    )
    .await
    .expect("log");

    // The `StoragePort` has no reader for `notifier_event`, so the row
    // is checked through the pool.
    let row: (String, String, String, Option<String>, i64) = sqlx::query_as(
        "SELECT severity, title, status, error_message, latency_ms FROM notifier_event \
         WHERE channel_id = ?",
    )
    .bind(ch.id.as_bytes().as_slice())
    .fetch_one(s.pool())
    .await
    .expect("the delivery must be logged");

    assert_eq!(row.0, "error");
    assert_eq!(row.1, "deploy failed: api");
    assert_eq!(row.2, "failed");
    assert_eq!(row.3.as_deref(), Some("timeout after 5s"));
    assert_eq!(row.4, 5001);
}

// ---------------------------------------------------------------------------
// App metrics
// ---------------------------------------------------------------------------

/// A metric window round-trips and is listed newest-first.
#[tokio::test]
async fn app_metric_round_trips_and_is_ordered() {
    let s = fresh("metric").await;
    let app = s
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "system".into(),
                config_yaml: "name: api\n".into(),
                ..Default::default()
            },
            "system",
        )
        .await
        .expect("create app");

    let older = AppMetric {
        id: None,
        app_id: app.id,
        window_start: Timestamp(1_700_000_000),
        window_end: Timestamp(1_700_003_600),
        p50_cpu_pct: 1.0,
        p95_cpu_pct: 2.0,
        p99_cpu_pct: 3.0,
        p50_rss_mib: 100,
        p95_rss_mib: 200,
        p99_rss_mib: 300,
        p99_rps: 10.0,
        throttle_count: 0,
    };
    let newer = AppMetric {
        window_start: Timestamp(1_700_003_600),
        window_end: Timestamp(1_700_007_200),
        p50_cpu_pct: 4.0,
        p95_cpu_pct: 5.0,
        p99_cpu_pct: 6.0,
        p50_rss_mib: 110,
        p95_rss_mib: 210,
        p99_rss_mib: 310,
        p99_rps: 20.0,
        throttle_count: 2,
        ..older.clone()
    };
    s.append_app_metric(older.clone()).await.expect("append");
    s.append_app_metric(newer.clone()).await.expect("append");

    let listed = s.list_app_metrics(app.id, 10).await.expect("list");
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed[0].window_start, newer.window_start,
        "the newer window must come first"
    );
    assert_eq!(listed[0].p99_rps, 20.0);
    assert_eq!(listed[0].throttle_count, 2);
    assert_eq!(listed[1].p50_cpu_pct, older.p50_cpu_pct);
}

/// The metric list honours its limit.
#[tokio::test]
async fn app_metric_list_honours_the_limit() {
    let s = fresh("metric-limit").await;
    let app = s
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "system".into(),
                config_yaml: "name: api\n".into(),
                ..Default::default()
            },
            "system",
        )
        .await
        .expect("create app");
    for i in 0i64..5i64 {
        s.append_app_metric(AppMetric {
            id: None,
            app_id: app.id,
            window_start: Timestamp(1_700_000_000 + i * 3600),
            window_end: Timestamp(1_700_003_600 + i * 3600),
            p50_cpu_pct: 1.0,
            p95_cpu_pct: 2.0,
            p99_cpu_pct: 3.0,
            p50_rss_mib: 100,
            p95_rss_mib: 200,
            p99_rss_mib: 300,
            p99_rps: 10.0,
            throttle_count: 0,
        })
        .await
        .expect("append");
    }
    let listed = s.list_app_metrics(app.id, 2).await.expect("list");
    assert_eq!(listed.len(), 2, "the limit must be honoured");
}

/// An app with no metrics lists nothing.
#[tokio::test]
async fn app_metric_list_is_empty_for_an_app_with_no_windows() {
    let s = fresh("metric-empty").await;
    let app = s
        .create_app(
            NewApp {
                name: "api".into(),
                owner: "system".into(),
                config_yaml: "name: api\n".into(),
                ..Default::default()
            },
            "system",
        )
        .await
        .expect("create app");
    let listed = s.list_app_metrics(app.id, 10).await.expect("list");
    assert!(listed.is_empty());
}

// ---------------------------------------------------------------------------
// SSH keys and join tokens
// ---------------------------------------------------------------------------

/// An SSH key round-trips through the registry.
#[tokio::test]
async fn ssh_key_round_trips() {
    let s = fresh("ssh").await;
    let new = NewSshKey {
        label: "ops-laptop".into(),
        public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample ops@laptop".into(),
        fingerprint: "SHA256:abcdefghijklmnopqrstuvwxyz0123456789".into(),
        private_key: b"-----BEGIN OPENSSH PRIVATE KEY-----\n...".to_vec(),
    };
    let added = s.add_ssh_key(new.clone()).await.expect("add");

    assert_eq!(added.label, "ops-laptop");
    assert_eq!(added.fingerprint, new.fingerprint);
    assert!(
        added.last_used_at.is_none(),
        "a new key has never been used"
    );

    let got = s
        .get_ssh_key_by_fingerprint(&new.fingerprint)
        .await
        .expect("get")
        .expect("the key must be found");
    assert_eq!(got.id, added.id);
    assert_eq!(got.public_key, new.public_key);
}

/// An SSH key with a blank label, public key, or fingerprint is
/// rejected — all three are required to identify a key.
#[tokio::test]
async fn ssh_key_validates_its_fields() {
    let s = fresh("ssh-validate").await;
    let base = NewSshKey {
        label: "ops-laptop".into(),
        public_key: "ssh-ed25519 AAAA".into(),
        fingerprint: "SHA256:abc".into(),
        private_key: Vec::new(),
    };

    let mut blank_label = base.clone();
    blank_label.label = "   ".into();
    let err = s.add_ssh_key(blank_label).await.expect_err("blank label");
    assert!(err.to_string().contains("label"), "{err}");

    let mut blank_public = base.clone();
    blank_public.public_key = "".into();
    let err = s
        .add_ssh_key(blank_public)
        .await
        .expect_err("blank public key");
    assert!(err.to_string().contains("public_key"), "{err}");

    let mut blank_fingerprint = base.clone();
    blank_fingerprint.fingerprint = "".into();
    let err = s
        .add_ssh_key(blank_fingerprint)
        .await
        .expect_err("blank fingerprint");
    assert!(err.to_string().contains("fingerprint"), "{err}");
}

/// The same fingerprint cannot be registered twice.
#[tokio::test]
async fn ssh_key_fingerprint_is_unique() {
    let s = fresh("ssh-dup").await;
    let new = NewSshKey {
        label: "ops-laptop".into(),
        public_key: "ssh-ed25519 AAAA".into(),
        fingerprint: "SHA256:dupe".into(),
        private_key: Vec::new(),
    };
    s.add_ssh_key(new.clone()).await.expect("add");
    let err = s
        .add_ssh_key(new)
        .await
        .expect_err("the second add must fail");
    assert!(
        err.to_string().contains("already exists"),
        "the error must explain the conflict: {err}"
    );
}

/// `touch` records the last use of a key.
#[tokio::test]
async fn ssh_key_touch_records_the_last_use() {
    let s = fresh("ssh-touch").await;
    let added = s
        .add_ssh_key(NewSshKey {
            label: "ops-laptop".into(),
            public_key: "ssh-ed25519 AAAA".into(),
            fingerprint: "SHA256:touch".into(),
            private_key: Vec::new(),
        })
        .await
        .expect("add");

    let at = Timestamp(1_700_000_000);
    s.touch_ssh_key(added.id, at).await.expect("touch");

    let got = s
        .get_ssh_key_by_fingerprint(&added.fingerprint)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(got.last_used_at, Some(at));
}

/// Touching a key that does not exist is a `NotFound`.
#[tokio::test]
async fn touching_an_unknown_ssh_key_is_not_found() {
    let s = fresh("ssh-touch-missing").await;
    let err = s
        .touch_ssh_key(SshKeyId::generate(), Timestamp::now())
        .await
        .expect_err("must not succeed");
    assert!(matches!(err, sovereign_core::error::AppError::NotFound(_)));
}

/// A server credential is created, found, and consumed.
#[tokio::test]
async fn server_credential_is_created_found_and_consumed_once() {
    let s = fresh("cred").await;
    let server = s
        .add_server(sovereign_core::domain::NewServer {
            id: None,
            hostname: "node-1.example.com".into(),
            role: sovereign_core::domain::ServerRole::Agent,
            api_url: "https://node-1.example.com:8443".into(),
            cpu_cores: None,
            mem_mb: None,
            disk_gb: None,
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        })
        .await
        .expect("create server");

    let cred = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id: server.id,
        kind: credential_kind::ENROLL.to_string(),
        secret_hash: "a".repeat(64),
        created_at: Timestamp(1_700_000_000),
        expires_at: Some(Timestamp(1_700_003_600)),
        consumed_at: None,
        revoked_at: None,
        last_used_at: None,
        agent_version: None,
    };
    s.create_credential(cred.clone())
        .await
        .expect("create credential");

    let found = s
        .get_credential_by_hash(&cred.secret_hash)
        .await
        .expect("get")
        .expect("the credential must be found");
    assert_eq!(found.server_id, server.id);
    assert_eq!(found.consumed_at, None);

    let consumed = s
        .consume_enroll_credential(&cred.secret_hash, Timestamp(1_700_000_100))
        .await
        .expect("consume")
        .expect("should consume");
    assert_eq!(consumed.consumed_at, Some(Timestamp(1_700_000_100)));

    let again = s
        .consume_enroll_credential(&cred.secret_hash, Timestamp(1_700_000_200))
        .await
        .expect("consume again");
    assert!(again.is_none(), "already consumed credential cannot be consumed again");
}

/// An unknown credential is not found.
#[tokio::test]
async fn an_unknown_credential_is_not_found() {
    let s = fresh("cred-missing").await;
    let got = s.get_credential_by_hash(&"0".repeat(64)).await.expect("get");
    assert!(got.is_none());
}

/// Consuming an unknown credential returns None.
#[tokio::test]
async fn consuming_an_unknown_credential_returns_none() {
    let s = fresh("cred-consume-missing").await;
    let got = s.consume_enroll_credential(&"0".repeat(64), Timestamp::now())
        .await
        .expect("consume must not fail");
    assert!(got.is_none());
}

/// A metric for an unknown app is rejected by the foreign key — the
/// storage layer must not silently accept an orphan window.
#[tokio::test]
async fn app_metric_for_an_unknown_app_is_rejected() {
    let s = fresh("metric-orphan").await;
    let err = s
        .append_app_metric(AppMetric {
            id: None,
            app_id: AppId::generate(),
            window_start: Timestamp(1_700_000_000),
            window_end: Timestamp(1_700_003_600),
            p50_cpu_pct: 1.0,
            p95_cpu_pct: 2.0,
            p99_cpu_pct: 3.0,
            p50_rss_mib: 100,
            p95_rss_mib: 200,
            p99_rss_mib: 300,
            p99_rps: 10.0,
            throttle_count: 0,
        })
        .await
        .expect_err("an orphan metric must be rejected");
    assert!(
        err.to_string().to_lowercase().contains("foreign key")
            || err.to_string().to_lowercase().contains("constraint"),
        "the error must name the constraint: {err}"
    );
}
