-- P11.28b: durable, fenced remote proxy operation journal.
-- This is host-operation metadata, not a proxy configuration store. The
-- rollback snapshot itself is stored by the host adapter in its private
-- snapshot area; this table binds its opaque UUID and digest to the operation.

CREATE TABLE remote_proxy_operation (
    operation_id                BLOB PRIMARY KEY NOT NULL CHECK (length(operation_id) = 16),
    server_id                   BLOB NOT NULL CHECK (length(server_id) = 16),
    app_id                      BLOB NOT NULL CHECK (length(app_id) = 16),
    deployment_id               BLOB NOT NULL CHECK (length(deployment_id) = 16),
    deployment_fence            INTEGER NOT NULL CHECK (deployment_fence >= 1),
    engine                      TEXT NOT NULL CHECK (engine IN ('caddy','nginx')),
    host                        TEXT NOT NULL CHECK (
        length(host) BETWEEN 3 AND 253
        AND host = lower(host)
        AND host NOT GLOB '*[^a-z0-9.-]*'
        AND host NOT LIKE '.%'
        AND host NOT LIKE '%.'
        AND host NOT LIKE '%..%'
        AND host NOT LIKE '%.-%'
        AND host NOT LIKE '%-.'
    ),
    generation                  INTEGER NOT NULL CHECK (generation >= 1),
    expected_previous_generation INTEGER NOT NULL CHECK (expected_previous_generation >= 0),
    request_sha256              TEXT NOT NULL CHECK (
        length(request_sha256) = 64 AND request_sha256 NOT GLOB '*[^0-9a-f]*'
    ),
    transaction_json            TEXT NOT NULL CHECK (
        json_valid(transaction_json) AND length(transaction_json) BETWEEN 2 AND 1048576
    ),
    phase                       TEXT NOT NULL CHECK (
        phase IN ('intent','prepared','committed','restored','needs_operator')
    ),
    prepared_receipt_json        TEXT CHECK (
        prepared_receipt_json IS NULL OR
        (json_valid(prepared_receipt_json) AND length(prepared_receipt_json) BETWEEN 2 AND 262144)
    ),
    latest_receipt_json          TEXT CHECK (
        latest_receipt_json IS NULL OR
        (json_valid(latest_receipt_json) AND length(latest_receipt_json) BETWEEN 2 AND 262144)
    ),
    latest_receipt_sha256        TEXT CHECK (
        latest_receipt_sha256 IS NULL OR
        (length(latest_receipt_sha256) = 64 AND latest_receipt_sha256 NOT GLOB '*[^0-9a-f]*')
    ),
    snapshot_id                  BLOB CHECK (snapshot_id IS NULL OR length(snapshot_id) = 16),
    snapshot_sha256              TEXT CHECK (
        snapshot_sha256 IS NULL OR
        (length(snapshot_sha256) = 64 AND snapshot_sha256 NOT GLOB '*[^0-9a-f]*')
    ),
    lease_owner                  BLOB CHECK (lease_owner IS NULL OR length(lease_owner) = 16),
    lease_fence                  INTEGER NOT NULL DEFAULT 0 CHECK (lease_fence >= 0),
    lease_expires_at             INTEGER,
    created_at                   INTEGER NOT NULL CHECK (created_at > 0),
    updated_at                   INTEGER NOT NULL CHECK (updated_at >= created_at),
    CHECK (generation > expected_previous_generation),
    CHECK ((lease_owner IS NULL) = (lease_expires_at IS NULL)),
    CHECK (lease_owner IS NULL OR lease_fence >= 1),
    CHECK (phase != 'prepared' OR lease_owner IS NOT NULL),
    CHECK (phase NOT IN ('committed','restored','needs_operator') OR lease_owner IS NULL),
    CHECK (
        (phase = 'intent'
            AND prepared_receipt_json IS NULL
            AND latest_receipt_json IS NULL
            AND latest_receipt_sha256 IS NULL
            AND snapshot_id IS NULL
            AND snapshot_sha256 IS NULL)
        OR
        (phase IN ('prepared','committed','restored','needs_operator')
            AND prepared_receipt_json IS NOT NULL
            AND latest_receipt_json IS NOT NULL
            AND latest_receipt_sha256 IS NOT NULL
            AND snapshot_id IS NOT NULL
            AND snapshot_sha256 IS NOT NULL)
    ),
    UNIQUE (server_id, host, generation)
);

-- One unresolved operation may own a given public hostname at a time. A
-- NeedsOperator row deliberately blocks subsequent mutation until reviewed.
CREATE UNIQUE INDEX uq_remote_proxy_one_open_host_operation
    ON remote_proxy_operation(server_id, host)
    WHERE phase IN ('intent','prepared','needs_operator');

CREATE UNIQUE INDEX uq_remote_proxy_snapshot_reference
    ON remote_proxy_operation(snapshot_id)
    WHERE snapshot_id IS NOT NULL;

CREATE INDEX idx_remote_proxy_recovery
    ON remote_proxy_operation(phase, updated_at, server_id, host);

CREATE INDEX idx_remote_proxy_operation_deployment
    ON remote_proxy_operation(deployment_id, generation);

CREATE TABLE remote_proxy_operation_event (
    event_id          INTEGER PRIMARY KEY AUTOINCREMENT,
    operation_id      BLOB NOT NULL REFERENCES remote_proxy_operation(operation_id) ON DELETE RESTRICT,
    event_kind        TEXT NOT NULL CHECK (event_kind IN (
        'intent_recorded','lease_claimed','lease_released','prepared','committed','restored','needs_operator'
    )),
    from_phase        TEXT CHECK (from_phase IS NULL OR from_phase IN ('intent','prepared','committed','restored','needs_operator')),
    to_phase          TEXT NOT NULL CHECK (to_phase IN ('intent','prepared','committed','restored','needs_operator')),
    lease_fence       INTEGER NOT NULL CHECK (lease_fence >= 0),
    evidence_sha256   TEXT NOT NULL CHECK (length(evidence_sha256) = 64 AND evidence_sha256 NOT GLOB '*[^0-9a-f]*'),
    occurred_at       INTEGER NOT NULL CHECK (occurred_at > 0),
    UNIQUE (operation_id, event_id)
);

CREATE TRIGGER remote_proxy_operation_identity_immutable
BEFORE UPDATE OF operation_id,server_id,app_id,deployment_id,deployment_fence,engine,host,
                 generation,expected_previous_generation,request_sha256,transaction_json,created_at
ON remote_proxy_operation
BEGIN
    SELECT RAISE(ABORT, 'remote proxy operation identity is immutable');
END;

CREATE TRIGGER remote_proxy_operation_transition_guard
BEFORE UPDATE ON remote_proxy_operation
WHEN NOT (
    NEW.phase = OLD.phase
    OR (OLD.phase = 'intent' AND NEW.phase = 'prepared')
    OR (OLD.phase = 'prepared' AND NEW.phase IN ('committed','restored','needs_operator'))
)
BEGIN
    SELECT RAISE(ABORT, 'invalid remote proxy operation phase transition');
END;

CREATE TRIGGER remote_proxy_operation_snapshot_immutable
BEFORE UPDATE ON remote_proxy_operation
WHEN (OLD.snapshot_id IS NOT NULL AND (
        NEW.snapshot_id IS NOT OLD.snapshot_id OR NEW.snapshot_sha256 IS NOT OLD.snapshot_sha256
     ))
  OR (OLD.prepared_receipt_json IS NOT NULL AND NEW.prepared_receipt_json IS NOT OLD.prepared_receipt_json)
BEGIN
    SELECT RAISE(ABORT, 'remote proxy prepared receipt and rollback snapshot are immutable');
END;

CREATE TRIGGER remote_proxy_operation_lease_fence_guard
BEFORE UPDATE ON remote_proxy_operation
WHEN NEW.lease_fence < OLD.lease_fence
  OR (NEW.lease_owner IS NOT OLD.lease_owner AND NEW.lease_owner IS NOT NULL AND NEW.lease_fence <= OLD.lease_fence)
  OR (NEW.lease_owner IS NULL AND NEW.lease_expires_at IS NOT NULL)
  OR (NEW.lease_owner IS NOT NULL AND (NEW.lease_expires_at IS NULL OR NEW.lease_expires_at <= 0))
BEGIN
    SELECT RAISE(ABORT, 'remote proxy operation lease fence is invalid or regressed');
END;

CREATE TRIGGER remote_proxy_operation_updated_at_guard
BEFORE UPDATE ON remote_proxy_operation
WHEN NEW.updated_at < OLD.updated_at
BEGIN
    SELECT RAISE(ABORT, 'remote proxy operation updated_at cannot regress');
END;

CREATE TRIGGER remote_proxy_operation_event_no_update
BEFORE UPDATE ON remote_proxy_operation_event
BEGIN
    SELECT RAISE(ABORT, 'remote proxy operation events are append-only');
END;

CREATE TRIGGER remote_proxy_operation_event_no_delete
BEFORE DELETE ON remote_proxy_operation_event
BEGIN
    SELECT RAISE(ABORT, 'remote proxy operation events are retained for audit and recovery');
END;

CREATE TRIGGER remote_proxy_operation_event_insert
AFTER INSERT ON remote_proxy_operation
BEGIN
    INSERT INTO remote_proxy_operation_event(
        operation_id,event_kind,from_phase,to_phase,lease_fence,evidence_sha256,occurred_at
    ) VALUES (
        NEW.operation_id,'intent_recorded',NULL,'intent',NEW.lease_fence,NEW.request_sha256,NEW.created_at
    );
END;

CREATE TRIGGER remote_proxy_operation_event_transition
AFTER UPDATE OF phase ON remote_proxy_operation
WHEN NEW.phase != OLD.phase
BEGIN
    INSERT INTO remote_proxy_operation_event(
        operation_id,event_kind,from_phase,to_phase,lease_fence,evidence_sha256,occurred_at
    ) VALUES (
        NEW.operation_id,NEW.phase,OLD.phase,NEW.phase,NEW.lease_fence,NEW.latest_receipt_sha256,NEW.updated_at
    );
END;

CREATE TRIGGER remote_proxy_operation_receipt_update_guard
BEFORE UPDATE ON remote_proxy_operation
WHEN NEW.phase = OLD.phase
 AND (
    NEW.latest_receipt_json IS NOT OLD.latest_receipt_json
    OR NEW.latest_receipt_sha256 IS NOT OLD.latest_receipt_sha256
 )
BEGIN
    SELECT RAISE(ABORT, 'remote proxy receipt may change only with a phase transition');
END;

CREATE TRIGGER remote_proxy_operation_terminal_lease_guard
BEFORE UPDATE ON remote_proxy_operation
WHEN OLD.phase IN ('committed','restored','needs_operator')
 AND (
    NEW.lease_owner IS NOT NULL
    OR NEW.lease_fence != OLD.lease_fence
    OR NEW.lease_expires_at IS NOT NULL
 )
BEGIN
    SELECT RAISE(ABORT, 'terminal remote proxy operation cannot be leased again');
END;


CREATE TRIGGER remote_proxy_operation_lease_event
AFTER UPDATE OF lease_owner,lease_expires_at,lease_fence ON remote_proxy_operation
WHEN NEW.lease_owner IS NOT OLD.lease_owner
  OR NEW.lease_expires_at IS NOT OLD.lease_expires_at
  OR NEW.lease_fence != OLD.lease_fence
BEGIN
    INSERT INTO remote_proxy_operation_event(
        operation_id,event_kind,from_phase,to_phase,lease_fence,evidence_sha256,occurred_at
    ) VALUES (
        NEW.operation_id,
        CASE WHEN NEW.lease_owner IS NULL THEN 'lease_released' ELSE 'lease_claimed' END,
        OLD.phase,NEW.phase,NEW.lease_fence,NEW.request_sha256,NEW.updated_at
    );
END;
