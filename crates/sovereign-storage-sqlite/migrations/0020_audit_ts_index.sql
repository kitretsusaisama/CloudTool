-- 0020_audit_ts_index.sql — V1.1 audit log query performance.
-- Without an index on `ts`, `sovereign audit --since ... --until ...` does a
-- full table scan. The audit log grows unbounded; at 1000 events/day the
-- full scan is O(n) and noticeable after a few months of operation.
-- This migration is append-only; the table is already created in 0002.

CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_event(ts);