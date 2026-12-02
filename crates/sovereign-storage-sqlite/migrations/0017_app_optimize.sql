-- 0017_app_optimize.sql
-- V1.0: per-app opt-in for the auto-optimizer. Operators flip
-- `optimize: true` in app.yaml to enable; default is off.
ALTER TABLE app ADD COLUMN optimize_enabled INTEGER NOT NULL DEFAULT 0;