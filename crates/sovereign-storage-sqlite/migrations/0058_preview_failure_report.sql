-- 0058_preview_failure_report.sql
-- Retain a structured operator-safe failure record on failed previews.
ALTER TABLE preview_environment ADD COLUMN failure_json TEXT
    CHECK (failure_json IS NULL OR json_valid(failure_json));
