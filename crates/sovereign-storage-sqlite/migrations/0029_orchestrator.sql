-- 0029_orchestrator.sql — durable job execution (plan §8).
--
-- Four tables, and they are all *operational* state: none of them is the
-- inventory. `job` is the durable unit of at-least-once work;
-- `schedule` is a trigger that materializes jobs; `event_inbox` dedupes
-- inbound triggers; `event_outbox` holds durable side-effect intents.
-- The inbox and outbox have no writers yet (slices 1-C and 2-B) and are
-- created now for the reason W10 exists: schema belongs to migrations, so
-- a fresh install, a restore and an upgrade all describe the same
-- database.
--
-- Why the constraints are this loud: a job row is the only thing standing
-- between "the daemon was asked to do something" and "it silently
-- forgot". The engine is a tokio task that can be killed at any instant,
-- so every invariant the orchestrator relies on is a CHECK or an index,
-- not a code path that a future refactor can skip.

PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS job (
    -- IDs are the 16 raw uuid bytes, as everywhere else in this schema
    -- (see 0001_init.sql): sqlx binds a `JobId` through its Uuid codec, so
    -- the column has to be the shape that codec writes.
    id BLOB PRIMARY KEY,
    -- Open set: an adapter crate may add a kind without a migration. The
    -- engine's registry decides what can actually run.
    kind TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 64),
    -- Resource key for serialization. Must be `<family>:<id>`, because a
    -- typo here silently disables the per-scope exclusion that stops
    -- deploy racing rollback on one app. `glo:` is the explicit "I
    -- serialize with nothing" namespace for globally idempotent work.
    target_scope TEXT CHECK (
        target_scope IS NULL
        OR (
            length(target_scope) <= 96
            AND substr(target_scope, 1, 4) IN (
                'app:', 'usr:', 'srv:', 'dom:', 'key:', 'job:', 'brd:', 'glo:'
            )
        )
    ),
    -- Duplicate submission guard. NULLs are distinct in a UNIQUE index,
    -- so a genuinely one-shot job leaves this NULL.
    idempotency_key TEXT UNIQUE
        CHECK (idempotency_key IS NULL OR length(idempotency_key) BETWEEN 1 AND 191),
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'running', 'awaiting_approval', 'ambiguous', 'inspecting',
        'failed_retryable', 'failed_permanent', 'needs_operator', 'timed_out',
        'succeeded', 'cancelled', 'closed'
    )),
    -- Attempts *started*. The sweeper increments it when it reclaims an
    -- abandoned lease, so crashing cannot be used to evade the budget.
    attempt INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    max_attempts INTEGER NOT NULL DEFAULT 3 CHECK (max_attempts >= 1),
    -- When the job may next be claimed: backoff and schedule slots share
    -- this one column, so "when may this run" has exactly one answer.
    not_before INTEGER,
    -- Absolute end-to-end limit. `NULL` = no deadline.
    deadline INTEGER,
    -- Lease: which worker owns the row right now, and until when.
    lease_owner TEXT,
    lease_expires_at INTEGER,
    -- Bumped by every acquire. Progress writes CAS on it, which is what
    -- lets a stale worker be *proven* stale without a coordinator.
    fencing_token INTEGER NOT NULL DEFAULT 0 CHECK (fencing_token >= 0),
    -- Set by `job cancel`, honored at a step boundary. A cancel cannot
    -- reach into an external call already in flight.
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    -- {"params":…, "progress":…} — see `NewJob::PARAMS_KEY`.
    checkpoint_json TEXT CHECK (checkpoint_json IS NULL OR json_valid(checkpoint_json)),
    result_json TEXT CHECK (result_json IS NULL OR json_valid(result_json)),
    error_class TEXT CHECK (error_class IS NULL OR error_class IN (
        'retryable', 'permanent', 'ambiguous', 'compensatable', 'needs_operator'
    )),
    -- Operator-facing failure text, already redacted by the writer.
    -- Length-capped because an unbounded error column is a disk-growth
    -- vector with a stack trace in it.
    error TEXT CHECK (error IS NULL OR length(error) <= 2000),
    -- Ties this job's transitions to one audit chain.
    audit_correlation_id TEXT,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,

    -- A lease is the evidence that a worker is alive. A row in any other
    -- state carrying a lease would let a dead worker's identity keep
    -- posing as ownership after the sweeper requeued the job.
    CHECK (
        CASE
            WHEN state IN ('running', 'inspecting')
                THEN lease_owner IS NOT NULL AND lease_expires_at IS NOT NULL
            ELSE lease_owner IS NULL AND lease_expires_at IS NULL
        END
    ),
    -- A retryable failure without a backoff instant is a hot loop: the row
    -- is immediately claimable again, forever. The engine must say when.
    CHECK (state <> 'failed_retryable' OR not_before IS NOT NULL)
);

-- The claim's ORDER BY, pre-sorted and partial, so the index is as small
-- as the queue rather than as large as the history.
CREATE INDEX IF NOT EXISTS idx_job_claimable
    ON job (not_before, created_at, id) WHERE state = 'queued';

-- The per-scope exclusion probe: "does this scope already have a live
-- job?" is answered by an index seek, not a scan, because it is on the
-- claim path.
CREATE INDEX IF NOT EXISTS idx_job_scope_live
    ON job (target_scope, state) WHERE target_scope IS NOT NULL;

-- Post-crash invariant I3 as structure rather than policy: at most one
-- live job per scope, enforced at every write.
CREATE UNIQUE INDEX IF NOT EXISTS uq_job_live_scope
    ON job (target_scope)
    WHERE state IN ('running', 'inspecting') AND target_scope IS NOT NULL;

-- The sweeper's deadline scan.
CREATE INDEX IF NOT EXISTS idx_job_deadline
    ON job (deadline) WHERE deadline IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_job_state ON job (state, updated_at);
CREATE INDEX IF NOT EXISTS idx_job_kind ON job (kind, created_at);

-- ------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS schedule (
    id BLOB PRIMARY KEY,
    -- The job kind this schedule materializes.
    kind TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 64),
    params TEXT CHECK (params IS NULL OR json_valid(params)),
    -- Both shapes are allowed, but an interval needs no cron text and a
    -- cron text without an interval is the only way to have one.
    cron_text TEXT CHECK (cron_text IS NULL OR length(cron_text) BETWEEN 1 AND 64),
    interval_secs INTEGER CHECK (interval_secs IS NULL OR interval_secs >= 1),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    last_run_at INTEGER,
    -- The slot the next job will be stamped with, and the idempotency
    -- input (`schedule:<id>:<slot>`) that makes materialization
    -- restart-safe.
    next_run_at INTEGER,
    -- What to do with slots missed while the daemon was down. Bounded
    -- either way: an unbounded catch-up storm is an outage of its own.
    catchup TEXT NOT NULL DEFAULT 'skip' CHECK (catchup IN ('skip', 'once')),
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    -- A repeating schedule must know when it next fires; a manual-only
    -- schedule (no interval, no cron) must not pretend it does.
    CHECK (
        CASE
            WHEN interval_secs IS NOT NULL THEN next_run_at IS NOT NULL
            WHEN cron_text IS NOT NULL THEN next_run_at IS NOT NULL
            ELSE next_run_at IS NULL
        END
    )
);

-- One schedule per kind: `ensure_schedule` is called on every daemon start,
-- so without this the contract would be "the engine remembers what it
-- created", which a restart disproves.
CREATE UNIQUE INDEX IF NOT EXISTS uq_schedule_interval
    ON schedule (kind) WHERE cron_text IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS uq_schedule_cron
    ON schedule (kind, cron_text) WHERE cron_text IS NOT NULL;

-- Due-scan, partial to the rows that can be due.
CREATE INDEX IF NOT EXISTS idx_schedule_due
    ON schedule (next_run_at) WHERE enabled = 1;

-- ------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS event_inbox (
    source TEXT NOT NULL,
    -- Delivery id, commit sha, message id — whatever the source uses to
    -- name one delivery.
    external_id TEXT NOT NULL,
    -- The payload is NOT stored: `payload_hash` is enough to prove a
    -- replay, and keeping webhook bodies forever would keep their secrets.
    payload_hash TEXT NOT NULL CHECK (length(payload_hash) = 64),
    -- The job this trigger produced, if any. `SET NULL` so retaining
    -- dedupe evidence does not block pruning the job it once enqueued.
    job_id BLOB REFERENCES job(id) ON DELETE SET NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (source, external_id)
);

CREATE INDEX IF NOT EXISTS idx_inbox_seen ON event_inbox (seen_at);

-- ------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS event_outbox (
    id BLOB PRIMARY KEY,
    topic TEXT NOT NULL CHECK (length(topic) BETWEEN 1 AND 96),
    -- Redacted at write time: an outbox row is a copy of something that
    -- leaves the machine.
    payload_json TEXT NOT NULL CHECK (json_valid(payload_json)),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN (
        'pending', 'delivering', 'delivered', 'dead'
    )),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_try_at INTEGER,
    error TEXT CHECK (error IS NULL OR length(error) <= 2000),
    correlation_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (state <> 'delivering' OR next_try_at IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS idx_outbox_due
    ON event_outbox (next_try_at) WHERE state IN ('pending', 'delivering');
