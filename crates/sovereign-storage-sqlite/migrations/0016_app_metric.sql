-- 0016_app_metric.sql
-- V1.0: per-app metric windows for the auto-optimizer. The
-- runtime port writes 5-minute aggregations (p50/p95/p99
-- CPU%, RSS, throttle counters) here; the optimize use case
-- reads them to compute the AppResourceProfile.
CREATE TABLE app_metric (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    app_id        BLOB NOT NULL REFERENCES app(id),
    window_start  INTEGER NOT NULL,        -- unix seconds, 5-min aligned
    window_end    INTEGER NOT NULL,
    p50_cpu_pct   REAL NOT NULL,           -- 0-100
    p95_cpu_pct   REAL NOT NULL,
    p99_cpu_pct   REAL NOT NULL,
    p50_rss_mib   INTEGER NOT NULL,
    p95_rss_mib   INTEGER NOT NULL,
    p99_rss_mib   INTEGER NOT NULL,
    p99_rps       REAL NOT NULL DEFAULT 0, -- requests per second
    throttle_count INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_app_metric_app_window ON app_metric(app_id, window_start DESC);