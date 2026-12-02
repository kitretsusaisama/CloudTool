-- P11.25: one durable command identity per job fence AND workflow step.
-- Historical commands remain in the explicit `legacy` step namespace.
-- Rebuild is required because 0039 encoded UNIQUE(job_id, fencing_token).

CREATE TABLE agent_command_step_key_next (
    id             BLOB PRIMARY KEY,
    server_id      BLOB NOT NULL REFERENCES server(id),
    job_id         BLOB NOT NULL,
    fencing_token  INTEGER NOT NULL,
    step_key       TEXT NOT NULL CHECK (
        length(step_key) BETWEEN 1 AND 64
        AND substr(step_key, 1, 1) GLOB '[a-z0-9]'
        AND substr(step_key, -1, 1) GLOB '[a-z0-9]'
        AND step_key NOT GLOB '*[^a-z0-9._-]*'
    ),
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
    delivery_lease_until INTEGER NOT NULL DEFAULT 0,
    delivery_count INTEGER NOT NULL DEFAULT 0 CHECK (delivery_count >= 0),
    UNIQUE (job_id, fencing_token, step_key)
);

INSERT INTO agent_command_step_key_next (
    id, server_id, job_id, fencing_token, step_key, kind, params_json,
    state, created_at, dispatched_at, acked_at, error_class, error,
    result_json, delivery_lease_until, delivery_count
)
SELECT
    id, server_id, job_id, fencing_token, 'legacy', kind, params_json,
    state, created_at, dispatched_at, acked_at, error_class, error,
    result_json, delivery_lease_until, delivery_count
FROM agent_command;

DROP TABLE agent_command;
ALTER TABLE agent_command_step_key_next RENAME TO agent_command;

CREATE INDEX idx_agent_command_pending
    ON agent_command (server_id, state, created_at)
    WHERE state IN ('pending','dispatched');

CREATE INDEX idx_agent_command_delivery_due
    ON agent_command (server_id, state, delivery_lease_until, created_at)
    WHERE state IN ('pending','dispatched');
