-- Migration 0030: git_source
-- Persist the git source model for auto-pull (webhook & poll fallback)

CREATE TABLE IF NOT EXISTS git_source (
    app_id               BLOB PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
    repo_url             TEXT NOT NULL,
    ref                  TEXT NOT NULL DEFAULT 'refs/heads/main',
    key_secret_ref       TEXT,              -- secrets-store key ref, never the plaintext key
    subpath              TEXT,              -- monorepo root, e.g. "services/api"
    auto_pull            INTEGER NOT NULL DEFAULT 0 CHECK (auto_pull IN (0,1)),
    poll_interval_secs   INTEGER,           -- NULL = no poll
    last_observed_commit TEXT,
    last_deployed_commit TEXT,
    force_push_redeploys INTEGER NOT NULL DEFAULT 0 CHECK (force_push_redeploys IN (0,1)),
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_git_source_poll
    ON git_source(app_id) WHERE poll_interval_secs IS NOT NULL;

-- What exact bytes ran. A tag can be repushed; a digest cannot.
ALTER TABLE deployment ADD COLUMN image_digest TEXT;

