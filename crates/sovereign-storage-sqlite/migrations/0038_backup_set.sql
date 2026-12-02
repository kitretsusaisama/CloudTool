-- 0038_backup_set.sql: Backup Sets, Artifacts, and Data Epoch Guard.
-- See docs/plans/features/10-backup-restore.md §2 (Phase 10.1).

CREATE TABLE IF NOT EXISTS backup_set (
    id             BLOB PRIMARY KEY,
    scope          TEXT NOT NULL CHECK (scope IN ('state','app','dr')),
    app_id         BLOB REFERENCES app(id) ON DELETE SET NULL,
    data_epoch     INTEGER NOT NULL,          -- the epoch this set was taken at
    state          TEXT NOT NULL CHECK (state IN ('creating','complete','verified','failed')),
    manifest_json  TEXT NOT NULL CHECK (json_valid(manifest_json)),
    created_at     INTEGER NOT NULL,
    completed_at   INTEGER,
    verified_at    INTEGER
);

CREATE TABLE IF NOT EXISTS backup_artifact (
    id          BLOB PRIMARY KEY,
    set_id      BLOB NOT NULL REFERENCES backup_set(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL CHECK (kind IN ('sqlite','pg_dump','volume','config','sov')),
    target      TEXT NOT NULL,        -- e.g. "app:api", "postgres:api", "volume:api-data"
    sink_key    TEXT NOT NULL,        -- location inside the sink
    sha256      TEXT NOT NULL CHECK (length(sha256) = 64),
    size_bytes  INTEGER NOT NULL,
    created_at  INTEGER NOT NULL,
    UNIQUE(set_id, kind, target)
);

-- The epoch guard's counter. Singleton, like proxy_route_state.
CREATE TABLE IF NOT EXISTS data_epoch (
    id     INTEGER PRIMARY KEY CHECK (id = 1),
    epoch  INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
INSERT OR IGNORE INTO data_epoch (id, epoch, updated_at) VALUES (1, 0, 0);

