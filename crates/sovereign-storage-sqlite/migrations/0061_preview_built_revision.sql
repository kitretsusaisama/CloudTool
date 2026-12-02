-- 0061_preview_built_revision.sql
-- Desired commit_sha and the immutable revision actually built are distinct:
-- a synchronize event may arrive while an older build is still running.
ALTER TABLE preview_environment ADD COLUMN built_commit_sha TEXT;
