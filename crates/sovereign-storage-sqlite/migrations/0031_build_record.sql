-- Build record for on-host sandboxed OCI builds (Phase 04)
CREATE TABLE IF NOT EXISTS build_record (
    id             BLOB PRIMARY KEY,
    app_id         BLOB NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    job_id         BLOB REFERENCES job(id) ON DELETE SET NULL,
    commit_sha     TEXT NOT NULL,
    repo_url       TEXT NOT NULL,
    subpath        TEXT,
    dockerfile     TEXT NOT NULL,
    engine_kind    TEXT NOT NULL CHECK (engine_kind IN ('docker','podman','nerdctl','buildah')),
    engine_version TEXT NOT NULL,
    rootless       INTEGER NOT NULL CHECK (rootless IN (0,1)),
    network_policy TEXT NOT NULL CHECK (network_policy IN ('none','registry','open')),
    image_digest   TEXT,
    state          TEXT NOT NULL CHECK (state IN ('running','succeeded','failed','cancelled')),
    error          TEXT,
    log_ref        TEXT,
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER
);

CREATE INDEX IF NOT EXISTS idx_build_record_app ON build_record(app_id, started_at DESC);

