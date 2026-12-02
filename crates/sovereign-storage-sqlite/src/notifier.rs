//! SQLite-backed notifier channel + delivery log CRUD.
//!
//! The V0 implementation is intentionally thin: 4 methods
//! (create/list/disable + log_delivery) backed by the
//! `notifier_channel` and `notifier_event` tables added in
//! migration 0014.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use sqlx::{Pool, Row, Sqlite};
use uuid::Uuid;

use sovereign_core::error::AppError;
use sovereign_core::ports::notifier::ChannelRecord;

pub(crate) async fn create_channel(
    pool: &Pool<Sqlite>,
    channel: &ChannelRecord,
) -> Result<(), AppError> {
    let config_str = serde_json::to_string(&channel.config)
        .map_err(|e| AppError::validation(format!("config: {e}")))?;
    sqlx::query(
        "INSERT INTO notifier_channel (id, label, kind, config_json, config_secret_ref, enabled, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(channel.id.as_bytes().as_slice())
    .bind(&channel.label)
    .bind(channel.kind.as_str())
    .bind(&config_str)
    .bind(&channel.config_secret_ref)
    .bind(if channel.enabled { 1i64 } else { 0i64 })
    .bind(channel.created_at.as_secs())
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn list_channels(pool: &Pool<Sqlite>) -> Result<Vec<ChannelRecord>, AppError> {
    let rows = sqlx::query(
        "SELECT id, label, kind, config_json, config_secret_ref, enabled, created_at \
         FROM notifier_channel \
         ORDER BY created_at DESC, rowid DESC",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id_bytes: Vec<u8> = row.get("id");
        let label: String = row.get("label");
        let kind: String = row.get("kind");
        let config_str: String = row.get("config_json");
        let config_secret_ref: Option<String> = row.try_get("config_secret_ref").ok().flatten();
        let enabled: i64 = row.get("enabled");
        let created_at: i64 = row.get("created_at");
        let id = Uuid::from_slice(&id_bytes)
            .map_err(|e| AppError::internal(format!("bad channel id bytes: {e}")))?;
        let kind_enum = sovereign_core::ports::notifier::ChannelKind::from_str(&kind)
            .ok_or_else(|| AppError::internal(format!("unknown channel kind: {kind}")))?;
        let config: serde_json::Value = serde_json::from_str(&config_str)
            .map_err(|e| AppError::internal(format!("bad config_json: {e}")))?;
        out.push(ChannelRecord {
            id,
            label,
            kind: kind_enum,
            config,
            config_secret_ref,
            enabled: enabled != 0,
            created_at: sovereign_core::domain::timestamp::Timestamp(created_at),
        });
    }
    Ok(out)
}

pub(crate) async fn disable_channel(pool: &Pool<Sqlite>, id: Uuid) -> Result<(), AppError> {
    let res = sqlx::query("UPDATE notifier_channel SET enabled = 0 WHERE id = ?")
        .bind(id.as_bytes().as_slice())
        .execute(pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::NotFound("notifier_channel"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn log_delivery(
    pool: &Pool<Sqlite>,
    channel_id: Uuid,
    severity: &str,
    title: &str,
    body: &str,
    target: Option<&str>,
    status: &str,
    error_message: Option<&str>,
    latency_ms: i64,
) -> Result<(), AppError> {
    let now = sovereign_core::domain::timestamp::Timestamp::now().as_secs();
    sqlx::query(
        "INSERT INTO notifier_event (channel_id, severity, title, body, target, status, error_message, latency_ms, ts) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(channel_id.as_bytes().as_slice())
    .bind(severity)
    .bind(title)
    .bind(body)
    .bind(target)
    .bind(status)
    .bind(error_message)
    .bind(latency_ms)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}
