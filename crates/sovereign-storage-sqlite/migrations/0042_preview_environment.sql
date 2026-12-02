-- 0042_preview_environment.sql
-- Phase 15: Preview environments — ephemeral branch environments.

-- Shadow apps reuse the app row; `kind` keeps them out of the default list.
ALTER TABLE app ADD COLUMN kind TEXT NOT NULL DEFAULT 'primary'
    CHECK (kind IN ('primary','preview'));

CREATE TABLE IF NOT EXISTS preview_policy (
    app_id          BLOB PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
    enabled         INTEGER NOT NULL DEFAULT 0,
    domain_suffix   TEXT NOT NULL,          -- "previews.example.com"
    max_live        INTEGER NOT NULL DEFAULT 3 CHECK (max_live BETWEEN 1 AND 20),
    ttl_hours       INTEGER NOT NULL DEFAULT 72 CHECK (ttl_hours BETWEEN 1 AND 720),
    with_secrets    INTEGER NOT NULL DEFAULT 0,
    updated_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS preview_environment (
    id              BLOB PRIMARY KEY,
    base_app_id     BLOB NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    shadow_app_id   BLOB REFERENCES app(id) ON DELETE SET NULL,
    source          TEXT NOT NULL CHECK (source IN ('webhook','cli')),
    repo            TEXT,
    pr_number       INTEGER,
    branch          TEXT NOT NULL,
    commit_sha      TEXT,
    hostname        TEXT NOT NULL UNIQUE,
    status          TEXT NOT NULL CHECK (status IN (
                        'pending','building','live','failed','destroying','destroyed'
                    )),
    image_ref       TEXT,
    url             TEXT,
    job_id          BLOB REFERENCES job(id) ON DELETE SET NULL,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    expires_at      INTEGER
);

-- One open preview per branch; destroyed rows do not block a re-open.
CREATE UNIQUE INDEX IF NOT EXISTS uq_preview_open_branch
    ON preview_environment (base_app_id, branch)
    WHERE status IN ('pending','building','live','failed','destroying');

CREATE UNIQUE INDEX IF NOT EXISTS uq_preview_shadow_app
    ON preview_environment (shadow_app_id)
    WHERE shadow_app_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_preview_expiry
    ON preview_environment (expires_at)
    WHERE status IN ('pending','building','live','failed');

