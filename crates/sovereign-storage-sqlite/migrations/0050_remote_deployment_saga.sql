-- P11.13–P11.20: durable remote deployment saga and immutable step evidence.
-- The specification is secret-free; secret delivery is a separate encrypted
-- channel and must never be written to this table or its event ledger.

CREATE TABLE remote_deployment_saga (
    deployment_id          BLOB PRIMARY KEY REFERENCES deployment(id) ON DELETE RESTRICT,
    app_id                 BLOB NOT NULL REFERENCES app(id) ON DELETE RESTRICT,
    server_id              BLOB NOT NULL REFERENCES server(id) ON DELETE RESTRICT,
    generation             INTEGER NOT NULL CHECK (generation >= 1),
    fencing_token          INTEGER NOT NULL CHECK (fencing_token >= 1),
    phase                  TEXT NOT NULL CHECK (phase IN (
        'intent_recorded','image_resolved','image_pulled','container_created',
        'container_started','health_verified','promotion_prepared','promoted',
        'committed','compensating','compensated','needs_operator'
    )),
    spec_sha256            TEXT NOT NULL CHECK (length(spec_sha256) = 64 AND spec_sha256 NOT GLOB '*[^0-9a-f]*'),
    spec_json              TEXT NOT NULL CHECK (json_valid(spec_json) AND length(spec_json) <= 32768),
    requested_image_ref    TEXT NOT NULL CHECK (length(requested_image_ref) BETWEEN 1 AND 512),
    pinned_image_ref       TEXT,
    container_name         TEXT NOT NULL UNIQUE,
    container_id           TEXT,
    host_port              INTEGER CHECK (host_port IS NULL OR host_port BETWEEN 1 AND 65535),
    health_evidence_json   TEXT CHECK (health_evidence_json IS NULL OR json_valid(health_evidence_json)),
    proxy_generation       INTEGER CHECK (proxy_generation IS NULL OR proxy_generation >= 1),
    failure_reason         TEXT CHECK (failure_reason IS NULL OR (length(failure_reason) BETWEEN 1 AND 96 AND failure_reason NOT GLOB '*[^a-z0-9_.-]*')),
    compensation_evidence_json TEXT CHECK (compensation_evidence_json IS NULL OR json_valid(compensation_evidence_json)),
    created_at             INTEGER NOT NULL,
    updated_at             INTEGER NOT NULL,
    CHECK (updated_at >= created_at)
);

CREATE INDEX idx_remote_deploy_recovery
    ON remote_deployment_saga (phase, updated_at)
    WHERE phase NOT IN ('committed','compensated','needs_operator');
CREATE INDEX idx_remote_deploy_server
    ON remote_deployment_saga (server_id, phase, updated_at);

CREATE TABLE remote_deployment_saga_event (
    event_id           INTEGER PRIMARY KEY AUTOINCREMENT,
    deployment_id      BLOB NOT NULL REFERENCES remote_deployment_saga(deployment_id) ON DELETE RESTRICT,
    generation         INTEGER NOT NULL CHECK (generation >= 1),
    fencing_token      INTEGER NOT NULL CHECK (fencing_token >= 1),
    from_phase         TEXT CHECK (from_phase IS NULL OR from_phase IN (
        'intent_recorded','image_resolved','image_pulled','container_created',
        'container_started','health_verified','promotion_prepared','promoted',
        'committed','compensating','compensated','needs_operator'
    )),
    to_phase           TEXT NOT NULL CHECK (to_phase IN (
        'intent_recorded','image_resolved','image_pulled','container_created',
        'container_started','health_verified','promotion_prepared','promoted',
        'committed','compensating','compensated','needs_operator'
    )),
    evidence_sha256    TEXT CHECK (evidence_sha256 IS NULL OR (length(evidence_sha256) = 64 AND evidence_sha256 NOT GLOB '*[^0-9a-f]*')),
    occurred_at        INTEGER NOT NULL,
    UNIQUE (deployment_id, generation)
);

CREATE TRIGGER remote_deployment_saga_identity_immutable
BEFORE UPDATE OF deployment_id, app_id, server_id, spec_sha256, spec_json,
                 requested_image_ref, container_name, created_at
ON remote_deployment_saga
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga identity/specification is immutable');
END;

CREATE TRIGGER remote_deployment_saga_transition_guard
BEFORE UPDATE ON remote_deployment_saga
WHEN NOT (
    NEW.generation = OLD.generation + 1
    AND NEW.fencing_token >= OLD.fencing_token
    AND NEW.updated_at >= OLD.updated_at
    AND (
        (OLD.phase = 'intent_recorded' AND NEW.phase IN ('image_resolved','compensating','needs_operator')) OR
        (OLD.phase = 'image_resolved' AND NEW.phase IN ('image_pulled','compensating','needs_operator')) OR
        (OLD.phase = 'image_pulled' AND NEW.phase IN ('container_created','compensating','needs_operator')) OR
        (OLD.phase = 'container_created' AND NEW.phase IN ('container_started','compensating','needs_operator')) OR
        (OLD.phase = 'container_started' AND NEW.phase IN ('health_verified','compensating','needs_operator')) OR
        (OLD.phase = 'health_verified' AND NEW.phase IN ('compensating','needs_operator')) OR
        (OLD.phase = 'promotion_prepared' AND NEW.phase IN ('compensating','needs_operator')) OR
        (OLD.phase = 'promoted' AND NEW.phase = 'needs_operator') OR
        (OLD.phase = 'compensating' AND NEW.phase IN ('compensated','needs_operator'))
    )
)
BEGIN
    SELECT RAISE(ABORT, 'invalid remote deployment saga transition, generation, or fence');
END;

CREATE TRIGGER remote_deployment_saga_event_no_update
BEFORE UPDATE ON remote_deployment_saga_event
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga events are append-only');
END;
CREATE TRIGGER remote_deployment_saga_event_no_delete
BEFORE DELETE ON remote_deployment_saga_event
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga events are append-only');
END;

CREATE TRIGGER remote_deployment_saga_phase_evidence_guard
BEFORE UPDATE ON remote_deployment_saga
WHEN
    (NEW.phase = 'image_pulled' AND (
        NEW.pinned_image_ref IS NULL OR instr(NEW.pinned_image_ref, '@sha256:') = 0
        OR length(NEW.pinned_image_ref) != instr(NEW.pinned_image_ref, '@sha256:') + 71
        OR substr(NEW.pinned_image_ref, instr(NEW.pinned_image_ref, '@sha256:') + 8) GLOB '*[^0-9a-f]*'
    ))
    OR (NEW.phase IN ('container_created','container_started','health_verified','promotion_prepared','promoted','committed')
        AND (NEW.container_id IS NULL OR NEW.host_port IS NULL))
    OR (NEW.phase IN ('health_verified','promotion_prepared','promoted','committed')
        AND (NEW.health_evidence_json IS NULL
            OR COALESCE(json_type(NEW.health_evidence_json, '$.ok'), '') != 'true'
            OR COALESCE(json_type(NEW.health_evidence_json, '$.latency_ms'), '') != 'integer'
            OR COALESCE(json_extract(NEW.health_evidence_json, '$.latency_ms'), -1) NOT BETWEEN 0 AND 120000
            OR COALESCE(json_type(NEW.health_evidence_json, '$.health_path'), '') != 'text'
            OR COALESCE(json_extract(NEW.health_evidence_json, '$.health_path'), '') != json_extract(NEW.spec_json, '$.health_path')
            OR COALESCE(json_type(NEW.health_evidence_json, '$.checked_at_unix'), '') != 'integer'
            OR COALESCE(json_extract(NEW.health_evidence_json, '$.checked_at_unix'), 0) <= 0
            OR (SELECT COUNT(*) FROM json_each(NEW.health_evidence_json)) != 4))
    OR (NEW.phase IN ('promoted','committed'))
    OR (NEW.phase = 'compensated' AND (
        NEW.compensation_evidence_json IS NULL OR (
            (NEW.container_id IS NOT NULL AND (
                COALESCE(json_extract(NEW.compensation_evidence_json, '$.container_id'), '') != NEW.container_id OR
                COALESCE(json_type(NEW.compensation_evidence_json, '$.stopped'), '') != 'true' OR
                COALESCE(json_type(NEW.compensation_evidence_json, '$.removed'), '') != 'true' OR
                COALESCE(json_type(NEW.compensation_evidence_json, '$.observed_absent'), '') != 'true' OR
                (SELECT COUNT(*) FROM json_each(NEW.compensation_evidence_json)) != 4
            )) OR
            (NEW.container_id IS NULL AND NEW.pinned_image_ref IS NOT NULL AND (
                COALESCE(json_type(NEW.compensation_evidence_json, '$.image_ref'), '') != 'text' OR
                COALESCE(json_extract(NEW.compensation_evidence_json, '$.image_ref'), '') != NEW.pinned_image_ref OR
                COALESCE(json_type(NEW.compensation_evidence_json, '$.image_retained'), '') != 'true' OR
                COALESCE(json_type(NEW.compensation_evidence_json, '$.workload_absent'), '') != 'true' OR
                (SELECT COUNT(*) FROM json_each(NEW.compensation_evidence_json)) != 3
            )) OR
            (NEW.container_id IS NULL AND NEW.pinned_image_ref IS NULL AND (
                COALESCE(json_type(NEW.compensation_evidence_json, '$.no_effect'), '') != 'true' OR
                (SELECT COUNT(*) FROM json_each(NEW.compensation_evidence_json)) != 1
            ))
        )
    ))
BEGIN
    SELECT RAISE(ABORT, 'remote deployment phase lacks required verified evidence');
END;

CREATE TRIGGER remote_deployment_saga_no_delete
BEFORE DELETE ON remote_deployment_saga
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga is retained for recovery and audit');
END;

CREATE TRIGGER remote_deployment_saga_event_matches_current
BEFORE INSERT ON remote_deployment_saga_event
WHEN NOT EXISTS (
    SELECT 1 FROM remote_deployment_saga s
    WHERE s.deployment_id = NEW.deployment_id
      AND s.generation = NEW.generation
      AND s.fencing_token = NEW.fencing_token
      AND s.phase = NEW.to_phase
)
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga event does not match committed saga generation');
END;

CREATE TRIGGER remote_deployment_saga_spec_secret_guard
BEFORE INSERT ON remote_deployment_saga
WHEN EXISTS (
    SELECT 1 FROM json_tree(NEW.spec_json)
    WHERE key IS NOT NULL AND lower(CAST(key AS TEXT)) IN (
        'env','environment','secrets','secret','password','token','private_key',
        'ciphertext','mounts','mount','binds','bind','volumes','volume','credentials'
    )
)
BEGIN
    SELECT RAISE(ABORT, 'remote deployment specification cannot contain secrets, environment, or mounts');
END;

CREATE TRIGGER remote_deployment_saga_initial_phase_guard
BEFORE INSERT ON remote_deployment_saga
WHEN NEW.phase != 'intent_recorded'
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga must begin at intent_recorded');
END;
