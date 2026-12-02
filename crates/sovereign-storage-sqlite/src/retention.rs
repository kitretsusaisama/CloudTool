//! Retention for bounded-growth operational tables (W4).
//!
//! `audit_event` is intentionally excluded: migration 0002 installs
//! `RAISE(ABORT)` triggers that make the table append-only, and losing
//! audit evidence is not a retention-policy decision. Capping those
//! tables needs the archive-then-drop design, not a DELETE.
//!
//! Deletes run in batches so a large first sweep (an install that has
//! never pruned) does not hold the write lock for the whole table and
//! starve the daemon's SQLite connections.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{RetentionReport, Timestamp};
use sovereign_core::error::AppError;

/// Rows removed per statement. Small enough that each transaction is
/// milliseconds on a populated database, large enough to make the
/// sweep O(n/500).
const BATCH: i64 = 500;

/// Keep this many newest `update_history` rows regardless of age, so
/// `sovereign update rollback` always has a target.
const UPDATE_HISTORY_FLOOR: i64 = 10;

pub(crate) async fn prune(
    pool: &Pool<Sqlite>,
    older_than: Timestamp,
) -> Result<RetentionReport, AppError> {
    let cutoff = older_than.as_secs();
    let update_cutoff = chrono::DateTime::from_timestamp(cutoff, 0)
        .ok_or_else(|| AppError::validation("retention cutoff is not a valid timestamp"))?
        .to_rfc3339();

    let app_metric = delete_batches(
        pool,
        "DELETE FROM app_metric WHERE id IN \
         (SELECT id FROM app_metric WHERE window_end < ? LIMIT ?)",
        cutoff,
    )
    .await?;
    let notifier_event = delete_batches(
        pool,
        "DELETE FROM notifier_event WHERE id IN \
         (SELECT id FROM notifier_event WHERE ts < ? LIMIT ?)",
        cutoff,
    )
    .await?;
    let join_token = delete_batches(
        pool,
        "DELETE FROM join_token WHERE token IN \
         (SELECT token FROM join_token WHERE expires_at < ? LIMIT ?)",
        cutoff,
    )
    .await?;
    let certificate_operations = delete_batches(
        pool,
        "DELETE FROM certificate_operations WHERE id IN \
         (SELECT id FROM certificate_operations \
          WHERE finished_at IS NOT NULL AND finished_at < ? LIMIT ?)",
        cutoff,
    )
    .await?;
    let login_failure = delete_batches(
        pool,
        "DELETE FROM login_failure WHERE id IN \
         (SELECT id FROM login_failure WHERE ts < ? LIMIT ?)",
        cutoff,
    )
    .await?;

    // Only *terminal* job rows. `ambiguous`, `timed_out` and `inspecting`
    // are inspection entry points, `needs_operator` and
    // `awaiting_approval` are waiting for a human, and `queued`,
    // `running`, `failed_retryable` are live work — deleting any of those
    // would erase the engine's own memory, which is the one thing the
    // orchestrator model does not allow.
    let orchestrator_job = delete_batches(
        pool,
        "DELETE FROM job WHERE id IN \
         (SELECT id FROM job WHERE updated_at < ? \
            AND state IN ('succeeded', 'failed_permanent', 'cancelled', 'closed') \
          LIMIT ?)",
        cutoff,
    )
    .await?;

    let event_inbox = delete_batches(
        pool,
        "DELETE FROM event_inbox WHERE (source, external_id) IN \
         (SELECT source, external_id FROM event_inbox WHERE seen_at < ? LIMIT ?)",
        cutoff,
    )
    .await?;

    // `applied_at` is an RFC3339 UTC string; both it and the cutoff
    // are produced by `chrono::Utc::now().to_rfc3339()`, so lexical
    // ordering is chronological ordering.
    let mut removed = 0u64;
    loop {
        let n = sqlx::query(
            "DELETE FROM update_history WHERE sha256 IN \
             (SELECT sha256 FROM update_history \
              WHERE applied_at < ? \
                AND sha256 NOT IN \
                    (SELECT sha256 FROM update_history \
                     ORDER BY applied_at DESC LIMIT ?) \
              LIMIT ?)",
        )
        .bind(&update_cutoff)
        .bind(UPDATE_HISTORY_FLOOR)
        .bind(BATCH)
        .execute(pool)
        .await
        .map_err(|e| AppError::Storage(format!("prune_operational(update_history): {e}")))?
        .rows_affected();
        removed += n;
        if n < BATCH as u64 {
            break;
        }
    }
    let update_history = removed;

    Ok(RetentionReport {
        app_metric,
        notifier_event,
        join_token,
        certificate_operations,
        update_history,
        login_failure,
        orchestrator_job,
        event_inbox,
    })
}

async fn delete_batches(
    pool: &Pool<Sqlite>,
    sql: &str,
    cutoff: i64,
) -> Result<u64, AppError> {
    let mut removed = 0u64;
    loop {
        let n = sqlx::query(sql)
            .bind(cutoff)
            .bind(BATCH)
            .execute(pool)
            .await
            .map_err(|e| AppError::Storage(format!("prune_operational: {e}")))?
            .rows_affected();
        removed += n;
        if n < BATCH as u64 {
            break;
        }
    }
    Ok(removed)
}
