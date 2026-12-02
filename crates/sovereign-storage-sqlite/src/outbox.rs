use sqlx::{Pool, Row, Sqlite};
use uuid::Uuid;

use sovereign_core::domain::{
    EnqueueOutcome, OutboxId, OutboxMessage, OutboxState, OutboxSubscription, Timestamp,
};
use sovereign_core::error::AppError;

const MAX_PENDING_OUTBOX: u64 = 10_000;
const RESERVED_HEADROOM: u64 = 1_000;

pub(crate) async fn enqueue(
    pool: &Pool<Sqlite>,
    topic: &str,
    payload_json: &str,
    dedupe_key: Option<&str>,
    correlation_id: Option<&str>,
    now: Timestamp,
) -> Result<EnqueueOutcome, AppError> {
    // 1. Check queue growth cap
    let pending_count = count_pending(pool).await?;
    let is_critical = topic.contains("failed")
        || topic.contains("rolled_back")
        || topic.contains("expiring");

    let limit = if is_critical {
        MAX_PENDING_OUTBOX
    } else {
        MAX_PENDING_OUTBOX.saturating_sub(RESERVED_HEADROOM)
    };

    if pending_count >= limit {
        return Ok(EnqueueOutcome::OutboxFull);
    }

    // 2. Check dedupe key first if provided
    if let Some(key) = dedupe_key {
        let existing = sqlx::query(
            "SELECT id FROM event_outbox WHERE dedupe_key = ? AND state IN ('pending', 'delivering')",
        )
        .bind(key)
        .fetch_optional(pool)
        .await?;

        if let Some(row) = existing {
            let id_bytes: Vec<u8> = row.try_get("id")?;
            let uuid = Uuid::from_slice(&id_bytes).map_err(|e| AppError::internal(e.to_string()))?;
            return Ok(EnqueueOutcome::Duplicate(OutboxId(uuid)));
        }
    }

    let id = OutboxId::new();
    let res = sqlx::query(
        "INSERT INTO event_outbox (id, topic, payload_json, state, attempts, next_try_at, correlation_id, dedupe_key, created_at, updated_at) \
         VALUES (?, ?, ?, 'pending', 0, ?, ?, ?, ?, ?)",
    )
    .bind(id.as_uuid().as_bytes().as_slice())
    .bind(topic)
    .bind(payload_json)
    .bind(now.as_secs())
    .bind(correlation_id)
    .bind(dedupe_key)
    .bind(now.as_secs())
    .bind(now.as_secs())
    .execute(pool)
    .await;

    match res {
        Ok(_) => Ok(EnqueueOutcome::Enqueued(id)),
        Err(sqlx::Error::Database(ref db_err)) if db_err.is_unique_violation() => {
            if let Some(key) = dedupe_key {
                let existing = sqlx::query(
                    "SELECT id FROM event_outbox WHERE dedupe_key = ?",
                )
                .bind(key)
                .fetch_optional(pool)
                .await?;
                if let Some(row) = existing {
                    let id_bytes: Vec<u8> = row.try_get("id")?;
                    let uuid = Uuid::from_slice(&id_bytes).map_err(|e| AppError::internal(e.to_string()))?;
                    return Ok(EnqueueOutcome::Duplicate(OutboxId(uuid)));
                }
            }
            Err(res.unwrap_err().into())
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) async fn claim_batch(
    pool: &Pool<Sqlite>,
    now: Timestamp,
    lease_secs: i64,
    limit: u32,
) -> Result<Vec<OutboxMessage>, AppError> {
    let lease_until = now.as_secs() + lease_secs;
    let mut tx = pool.begin().await?;

    // Select candidate IDs
    let rows = sqlx::query(
        "SELECT id, topic, payload_json, state, attempts, next_try_at, error, correlation_id, dedupe_key, created_at, updated_at \
         FROM event_outbox \
         WHERE (state = 'pending' AND (next_try_at IS NULL OR next_try_at <= ?)) \
            OR (state = 'delivering' AND next_try_at <= ?) \
         ORDER BY next_try_at ASC, created_at ASC \
         LIMIT ?",
    )
    .bind(now.as_secs())
    .bind(now.as_secs())
    .bind(limit as i64)
    .fetch_all(&mut *tx)
    .await?;

    let mut messages = Vec::with_capacity(rows.len());

    for r in rows {
        let id_bytes: Vec<u8> = r.try_get("id")?;
        let uuid = Uuid::from_slice(&id_bytes).map_err(|e| AppError::internal(e.to_string()))?;
        let id = OutboxId(uuid);
        let topic: String = r.try_get("topic")?;
        let payload_json: String = r.try_get("payload_json")?;
        let attempts: i64 = r.try_get("attempts")?;
        let error: Option<String> = r.try_get("error")?;
        let correlation_id: Option<String> = r.try_get("correlation_id")?;
        let dedupe_key: Option<String> = r.try_get("dedupe_key")?;
        let created_at: i64 = r.try_get("created_at")?;

        // Update state to delivering with lease expiration
        sqlx::query(
            "UPDATE event_outbox SET state = 'delivering', next_try_at = ?, attempts = attempts + 1, updated_at = ? WHERE id = ?",
        )
        .bind(lease_until)
        .bind(now.as_secs())
        .bind(&id_bytes)
        .execute(&mut *tx)
        .await?;

        messages.push(OutboxMessage {
            id,
            topic,
            payload_json,
            state: OutboxState::Delivering,
            attempts: attempts + 1,
            next_try_at: Some(Timestamp(lease_until)),
            error,
            correlation_id,
            dedupe_key,
            created_at: Timestamp(created_at),
            updated_at: Timestamp(now.as_secs()),
        });
    }

    tx.commit().await?;
    Ok(messages)
}

pub(crate) async fn settle(
    pool: &Pool<Sqlite>,
    id: OutboxId,
    success: bool,
    error: Option<&str>,
    next_try_at: Option<Timestamp>,
    dead: bool,
    now: Timestamp,
) -> Result<bool, AppError> {
    let state = if success {
        "delivered"
    } else if dead {
        "dead"
    } else {
        "pending"
    };

    let res = sqlx::query(
        "UPDATE event_outbox \
         SET state = ?, error = ?, next_try_at = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(state)
    .bind(error)
    .bind(next_try_at.map(|t| t.as_secs()))
    .bind(now.as_secs())
    .bind(id.as_uuid().as_bytes().as_slice())
    .execute(pool)
    .await?;

    Ok(res.rows_affected() > 0)
}

pub(crate) async fn count_pending(pool: &Pool<Sqlite>) -> Result<u64, AppError> {
    let row = sqlx::query("SELECT COUNT(*) as c FROM event_outbox WHERE state IN ('pending', 'delivering')")
        .fetch_one(pool)
        .await?;
    let c: i64 = row.try_get("c")?;
    Ok(c as u64)
}

pub(crate) async fn count_dead(pool: &Pool<Sqlite>) -> Result<u64, AppError> {
    let row = sqlx::query("SELECT COUNT(*) AS c FROM event_outbox WHERE state = 'dead'")
        .fetch_one(pool)
        .await?;
    let count: i64 = row.try_get("c")?;
    if count < 0 {
        return Err(AppError::Storage("dead outbox count was negative".into()));
    }
    Ok(count as u64)
}

pub(crate) async fn prune_delivered(pool: &Pool<Sqlite>, cutoff: Timestamp) -> Result<u64, AppError> {
    let res = sqlx::query("DELETE FROM event_outbox WHERE state = 'delivered' AND updated_at < ?")
        .bind(cutoff.as_secs())
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub(crate) async fn list_subscriptions(
    pool: &Pool<Sqlite>,
    topic: Option<&str>,
) -> Result<Vec<OutboxSubscription>, AppError> {
    let rows = if let Some(t) = topic {
        let query_str = "SELECT id, topic, channel_id, min_severity, enabled, created_at \
                         FROM outbox_subscription WHERE topic = ? AND enabled = 1";
        sqlx::query(query_str).bind(t).fetch_all(pool).await?
    } else {
        let query_str = "SELECT id, topic, channel_id, min_severity, enabled, created_at \
                         FROM outbox_subscription WHERE enabled = 1";
        sqlx::query(query_str).fetch_all(pool).await?
    };

    let mut subs = Vec::with_capacity(rows.len());
    for r in rows {
        let id_bytes: Vec<u8> = r.try_get("id")?;
        let id = Uuid::from_slice(&id_bytes).map_err(|e| AppError::internal(e.to_string()))?;
        let sub_topic: String = r.try_get("topic")?;
        let ch_bytes: Vec<u8> = r.try_get("channel_id")?;
        let channel_id = Uuid::from_slice(&ch_bytes).map_err(|e| AppError::internal(e.to_string()))?;
        let min_severity: String = r.try_get("min_severity")?;
        let enabled: i64 = r.try_get("enabled")?;
        let created_at: i64 = r.try_get("created_at")?;

        subs.push(OutboxSubscription {
            id,
            topic: sub_topic,
            channel_id,
            min_severity,
            enabled: enabled != 0,
            created_at: Timestamp(created_at),
        });
    }
    Ok(subs)
}

pub(crate) async fn add_subscription(
    pool: &Pool<Sqlite>,
    topic: &str,
    channel_id: Uuid,
    min_severity: &str,
    now: Timestamp,
) -> Result<OutboxSubscription, AppError> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO outbox_subscription (id, topic, channel_id, min_severity, enabled, created_at) \
         VALUES (?, ?, ?, ?, 1, ?) \
         ON CONFLICT (topic, channel_id) DO UPDATE SET min_severity = excluded.min_severity, enabled = 1",
    )
    .bind(id.as_bytes().as_slice())
    .bind(topic)
    .bind(channel_id.as_bytes().as_slice())
    .bind(min_severity)
    .bind(now.as_secs())
    .execute(pool)
    .await?;

    Ok(OutboxSubscription {
        id,
        topic: topic.to_string(),
        channel_id,
        min_severity: min_severity.to_string(),
        enabled: true,
        created_at: now,
    })
}

pub(crate) async fn remove_subscription(
    pool: &Pool<Sqlite>,
    topic: &str,
    channel_id: Uuid,
) -> Result<bool, AppError> {
    let res = sqlx::query("DELETE FROM outbox_subscription WHERE topic = ? AND channel_id = ?")
        .bind(topic)
        .bind(channel_id.as_bytes().as_slice())
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

