//! Per-app metric windows. The runtime port writes 5-minute
//! aggregations (p50/p95/p99 CPU%, RSS, throttle counters) here;
//! the optimize use case reads them to compute the
//! `AppResourceProfile`. Records are append-only and live in the
//! `app_metric` table (migration 0016).

use super::id::AppId;
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, sqlx::FromRow)]
pub struct AppMetric {
    /// SQLite autoincrement rowid; not exposed to operators.
    pub id: Option<i64>,
    pub app_id: AppId,
    /// Window start, unix seconds, 5-minute aligned.
    pub window_start: Timestamp,
    /// Window end, unix seconds, exclusive.
    pub window_end: Timestamp,
    pub p50_cpu_pct: f32,
    pub p95_cpu_pct: f32,
    pub p99_cpu_pct: f32,
    pub p50_rss_mib: i64,
    pub p95_rss_mib: i64,
    pub p99_rss_mib: i64,
    pub p99_rps: f32,
    pub throttle_count: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_metric_p99_gte_p50() {
        // p99 should always be >= p50 for sane data; this is a
        // structural invariant the optimizer relies on.
        let m = AppMetric {
            id: None,
            app_id: AppId::generate(),
            window_start: Timestamp::now(),
            window_end: Timestamp::now(),
            p50_cpu_pct: 10.0,
            p95_cpu_pct: 30.0,
            p99_cpu_pct: 50.0,
            p50_rss_mib: 256,
            p95_rss_mib: 384,
            p99_rss_mib: 512,
            p99_rps: 100.0,
            throttle_count: 0,
        };
        assert!(m.p99_cpu_pct >= m.p50_cpu_pct);
        assert!(m.p99_rss_mib >= m.p50_rss_mib);
    }
}
