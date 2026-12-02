-- 0039_fleet_credential.sql
-- Fleet credentials, server protocol version, remote job targets, and agent commands.

CREATE TABLE IF NOT EXISTS server_credential (
    id            BLOB PRIMARY KEY,
    server_id     BLOB NOT NULL REFERENCES server(id) ON DELETE CASCADE,
    kind          TEXT NOT NULL CHECK (kind IN ('enroll','agent')),
    secret_hash   TEXT NOT NULL CHECK (length(secret_hash) = 64),
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER,               -- enroll credentials only
    consumed_at   INTEGER,               -- enroll: single use
    revoked_at    INTEGER,
    last_used_at  INTEGER,
    agent_version TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_server_credential_hash
    ON server_credential (secret_hash);
CREATE INDEX IF NOT EXISTS idx_server_credential_server
    ON server_credential (server_id, kind) WHERE revoked_at IS NULL;

-- `join_token` is dead after this migration. Revoke every unconsumed row so
-- a token printed by an older binary cannot enroll anything.
UPDATE join_token
   SET consumed_at = CAST(strftime('%s','now') AS INTEGER)
 WHERE consumed_at IS NULL;

-- The protocol the agent speaks. `Server` is read through `FromRow`, so the
-- field needs a column, not a side table lookup on every read.
ALTER TABLE server ADD COLUMN protocol_version INTEGER NOT NULL DEFAULT 1;

-- Remote job affinity and agent command table.
ALTER TABLE job ADD COLUMN target_server BLOB REFERENCES server(id);

CREATE TABLE IF NOT EXISTS agent_command (
    id             BLOB PRIMARY KEY,
    server_id      BLOB NOT NULL REFERENCES server(id),
    job_id         BLOB NOT NULL,
    fencing_token  INTEGER NOT NULL,
    kind           TEXT NOT NULL,
    params_json    TEXT NOT NULL CHECK (json_valid(params_json)),
    state          TEXT NOT NULL CHECK (state IN
                     ('pending','dispatched','acked','failed','expired')),
    created_at     INTEGER NOT NULL,
    dispatched_at  INTEGER,
    acked_at       INTEGER,
    error_class    TEXT CHECK (error_class IS NULL OR error_class IN
                     ('retryable','permanent','ambiguous','needs_operator')),
    error          TEXT CHECK (error IS NULL OR length(error) <= 2000),
    result_json    TEXT CHECK (result_json IS NULL OR json_valid(result_json)),
    UNIQUE (job_id, fencing_token)
);

CREATE INDEX IF NOT EXISTS idx_agent_command_pending
    ON agent_command (server_id, state, created_at)
    WHERE state IN ('pending','dispatched');

