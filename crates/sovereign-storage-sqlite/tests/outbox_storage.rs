use sovereign_core::domain::{EnqueueOutcome, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

async fn test_store() -> SqliteState {
    SqliteState::open_in_memory().await.unwrap()
}

#[tokio::test]
async fn test_outbox_enqueue_dedupe_and_claim() {
    let store = test_store().await;
    let now = Timestamp::now();

    // 1. Enqueue message
    let topic = "deploy.succeeded";
    let payload = r#"{"app":"web","version":"v1"}"#;
    let dedupe = Some("dedupe-deploy-1");

    let outcome = store
        .enqueue_outbox(topic, payload, dedupe, Some("corr-1"), now)
        .await
        .unwrap();

    let id = match outcome {
        EnqueueOutcome::Enqueued(id) => id,
        _ => panic!("expected Enqueued"),
    };

    // 2. Duplicate enqueue with same dedupe_key returns Duplicate
    let outcome2 = store
        .enqueue_outbox(topic, payload, dedupe, Some("corr-2"), now)
        .await
        .unwrap();

    match outcome2 {
        EnqueueOutcome::Duplicate(dup_id) => assert_eq!(dup_id, id),
        _ => panic!("expected Duplicate"),
    }

    // 3. Claim batch
    let batch = store.claim_outbox_batch(now, 30, 10).await.unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, id);
    assert_eq!(batch[0].attempts, 1);

    // 4. Settle success
    let settled = store
        .settle_outbox(id, true, None, None, false, now)
        .await
        .unwrap();
    assert!(settled);

    // 5. Prune delivered
    let pruned = store
        .prune_delivered_outbox(now + Timestamp(10))
        .await
        .unwrap();
    assert_eq!(pruned, 1);
}

#[tokio::test]
async fn test_outbox_subscriptions() {
    let store = test_store().await;
    let now = Timestamp::now();
    let channel_id = uuid::Uuid::new_v4();

    // Add subscription
    let sub = store
        .add_outbox_subscription("deploy.*", channel_id, "info", now)
        .await
        .unwrap();
    assert_eq!(sub.topic, "deploy.*");
    assert_eq!(sub.channel_id, channel_id);

    // List subscriptions
    let list = store.list_outbox_subscriptions(Some("deploy.*")).await.unwrap();
    assert_eq!(list.len(), 1);

    // Remove subscription
    let removed = store
        .remove_outbox_subscription("deploy.*", channel_id)
        .await
        .unwrap();
    assert!(removed);

    let list_after = store.list_outbox_subscriptions(Some("deploy.*")).await.unwrap();
    assert!(list_after.is_empty());
}
