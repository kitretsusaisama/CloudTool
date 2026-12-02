-- 0041_failure_report.sql
-- Phase 14.1: link deployment to its orchestrator job and store structured failure reports.

ALTER TABLE deployment ADD COLUMN job_id BLOB REFERENCES job(id) ON DELETE SET NULL;
ALTER TABLE deployment ADD COLUMN failure_json TEXT
    CHECK (failure_json IS NULL OR json_valid(failure_json));
CREATE INDEX IF NOT EXISTS idx_deployment_job ON deployment(job_id);

