//! App metric windows (auto-optimizer). V1.0.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{AppId, AppMetric};
use sovereign_core::error::AppError;

use crate::row;

pub(crate) async fn append(pool: &Pool<Sqlite>, m: AppMetric) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO app_metric (app_id, window_start, window_end, p50_cpu_pct, p95_cpu_pct, \
         p99_cpu_pct, p50_rss_mib, p95_rss_mib, p99_rss_mib, p99_rps, throttle_count) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(m.app_id.as_uuid())
    .bind(m.window_start.as_secs())
    .bind(m.window_end.as_secs())
    .bind(m.p50_cpu_pct)
    .bind(m.p95_cpu_pct)
    .bind(m.p99_cpu_pct)
    .bind(m.p50_rss_mib)
    .bind(m.p95_rss_mib)
    .bind(m.p99_rss_mib)
    .bind(m.p99_rps)
    .bind(m.throttle_count)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn list(
    pool: &Pool<Sqlite>,
    app: AppId,
    limit: u32,
) -> Result<Vec<AppMetric>, AppError> {
    row::select_app_metrics(pool, app, limit as i64).await
}
