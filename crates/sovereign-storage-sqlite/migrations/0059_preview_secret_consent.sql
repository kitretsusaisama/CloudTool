-- 0059_preview_secret_consent.sql
-- Persist explicit per-preview consent; create flags must never mutate app policy.
ALTER TABLE preview_environment ADD COLUMN with_secrets INTEGER NOT NULL DEFAULT 0 CHECK (with_secrets IN (0, 1));
