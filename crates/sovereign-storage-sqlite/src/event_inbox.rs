// SQLite storage adapter implementation for event_inbox.

use sqlx::Row;

use sovereign_core::domain::{InboxEvent, InsertEventOutcome, JobId, Timestamp};
use sovereign_core::error::AppError;

use crate::SqliteState;

impl SqliteState {
    pub(crate) async fn insert_event_impl(
        &self,
        source: &str,
        external_id: &str,
        payload_hash: &str,
        now: Timestamp,
    ) -> Result<InsertEventOutcome, AppError> {
        let inserted = sqlx::query(
            "INSERT INTO event_inbox (source, external_id, payload_hash, job_id, seen_at) \
             VALUES (?1, ?2, ?3, NULL, ?4) \
             ON CONFLICT (source, external_id) DO NOTHING",
        )
        .bind(source)
        .bind(external_id)
        .bind(payload_hash)
        .bind(now.as_secs())
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("insert_event: {e}")))?;

        if inserted.rows_affected() > 0 {
            return Ok(InsertEventOutcome::New);
        }

        // Row already existed: read duplicate info
        let row = sqlx::query(
            "SELECT job_id, seen_at, payload_hash FROM event_inbox WHERE source = ?1 AND external_id = ?2",
        )
        .bind(source)
        .bind(external_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("query duplicate event: {e}")))?;

        match row {
            Some(r) => {
                let job_bytes: Option<Vec<u8>> = r.try_get("job_id").map_err(|e| AppError::Storage(e.to_string()))?;
                let seen_at_secs: i64 = r.try_get("seen_at").map_err(|e| AppError::Storage(e.to_string()))?;
                let payload_hash: String = r.try_get("payload_hash").map_err(|e| AppError::Storage(e.to_string()))?;
                let job_id = job_bytes.and_then(|b| {
                    if b.len() == 16 {
                        let mut arr = [0u8; 16];
                        arr.copy_from_slice(&b);
                        Some(JobId::from(uuid::Uuid::from_bytes(arr)))
                    } else {
                        None
                    }
                });
                Ok(InsertEventOutcome::Duplicate {
                    first_seen_at: Timestamp::from(seen_at_secs),
                    payload_hash,
                    job_id,
                })
            }
            None => Ok(InsertEventOutcome::New),
        }
    }

    pub(crate) async fn attach_job_impl(
        &self,
        source: &str,
        external_id: &str,
        job_id: JobId,
    ) -> Result<bool, AppError> {
        let job_bytes = job_id.as_uuid().as_bytes().to_vec();

        let result = sqlx::query(
            "UPDATE event_inbox \
             SET job_id = ?3 \
             WHERE source = ?1 AND external_id = ?2 AND job_id IS NULL",
        )
        .bind(source)
        .bind(external_id)
        .bind(job_bytes)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("attach_job: {e}")))?;

        Ok(result.rows_affected() > 0)
    }

    pub(crate) async fn count_inbox_since_impl(
        &self,
        source: &str,
        since: Timestamp,
    ) -> Result<u32, AppError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_inbox WHERE source = ?1 AND seen_at >= ?2",
        )
        .bind(source)
        .bind(since.as_secs())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("count_inbox_since: {e}")))?;

        Ok(count.max(0) as u32)
    }

    pub(crate) async fn list_recent_events_impl(
        &self,
        limit: u32,
    ) -> Result<Vec<InboxEvent>, AppError> {
        let rows = sqlx::query(
            "SELECT source, external_id, payload_hash, job_id, seen_at \
             FROM event_inbox \
             ORDER BY seen_at DESC \
             LIMIT ?1",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("list_recent_events: {e}")))?;

        let mut events = Vec::with_capacity(rows.len());
        for r in rows {
            let job_bytes: Option<Vec<u8>> = r.try_get("job_id").map_err(|e| AppError::Storage(e.to_string()))?;
            let seen_at_secs: i64 = r.try_get("seen_at").map_err(|e| AppError::Storage(e.to_string()))?;
            let job_id = job_bytes.and_then(|b| {
                if b.len() == 16 {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(&b);
                    Some(JobId::from(uuid::Uuid::from_bytes(arr)))
                } else {
                    None
                }
            });

            let src: String = r.try_get("source").map_err(|e| AppError::Storage(e.to_string()))?;
            let ext_id: String = r.try_get("external_id").map_err(|e| AppError::Storage(e.to_string()))?;
            let p_hash: String = r.try_get("payload_hash").map_err(|e| AppError::Storage(e.to_string()))?;

            events.push(InboxEvent {
                source: src,
                external_id: ext_id,
                payload_hash: p_hash,
                job_id,
                seen_at: Timestamp::from(seen_at_secs),
            });
        }

        Ok(events)
    }

    pub(crate) async fn prune_inbox_before_impl(
        &self,
        cutoff: Timestamp,
    ) -> Result<u64, AppError> {
        let result = sqlx::query(
            "DELETE FROM event_inbox WHERE seen_at < ?1",
        )
        .bind(cutoff.as_secs())
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("prune_inbox_before: {e}")))?;

        Ok(result.rows_affected())
    }
}
