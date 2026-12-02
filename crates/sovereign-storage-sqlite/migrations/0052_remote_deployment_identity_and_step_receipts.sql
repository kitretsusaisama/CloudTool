-- P11.25d: separate immutable deployment identity from reclaimable job attempts.
-- The deployment fence is bound to one deployment/specification for its lifetime;
-- the saga fencing_token continues to track the current control-plane job owner.
ALTER TABLE remote_deployment_saga
    ADD COLUMN deployment_fence INTEGER NOT NULL DEFAULT 1
    CHECK (deployment_fence >= 1);

-- Existing schema-v1 specs used the job-attempt fence as their runtime label.
-- Preserve that identity during the migration; assigning the default 1 would
-- make their stored saga envelope disagree with the agent's persisted labels.
-- The original transition guard intentionally rejects every non-transition
-- update, so temporarily replace it for this one-time schema backfill.
DROP TRIGGER remote_deployment_saga_transition_guard;
DROP TRIGGER remote_deployment_saga_phase_evidence_guard;
UPDATE remote_deployment_saga
   SET deployment_fence = fencing_token;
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

CREATE TRIGGER remote_deployment_saga_deployment_fence_immutable
BEFORE UPDATE OF deployment_fence ON remote_deployment_saga
WHEN NEW.deployment_fence != OLD.deployment_fence
BEGIN
    SELECT RAISE(ABORT, 'remote deployment identity fence is immutable');
END;

-- One immutable, acknowledged effect receipt per logical deployment step.
-- command_id/job_fencing_token identify the first accepted acknowledgement;
-- retries may reuse the semantic receipt only when every effect identity matches.
CREATE TABLE remote_deployment_step_receipt (
    deployment_id          BLOB NOT NULL REFERENCES remote_deployment_saga(deployment_id) ON DELETE RESTRICT,
    app_id                 BLOB NOT NULL REFERENCES app(id) ON DELETE RESTRICT,
    step_key               TEXT NOT NULL CHECK (
        length(step_key) BETWEEN 1 AND 64
        AND substr(step_key, 1, 1) GLOB '[a-z0-9]'
        AND substr(step_key, -1, 1) GLOB '[a-z0-9]'
        AND step_key NOT GLOB '*[^a-z0-9._-]*'
    ),
    server_id              BLOB NOT NULL REFERENCES server(id) ON DELETE RESTRICT,
    deployment_fence      INTEGER NOT NULL CHECK (deployment_fence >= 1),
    spec_sha256            TEXT NOT NULL CHECK (length(spec_sha256) = 64 AND spec_sha256 NOT GLOB '*[^0-9a-f]*'),
    kind                   TEXT NOT NULL CHECK (kind IN (
        'deploy.image_pull','deploy.container_create','deploy.container_start','deploy.health_verify'
    )),
    params_sha256          TEXT NOT NULL CHECK (length(params_sha256) = 64 AND params_sha256 NOT GLOB '*[^0-9a-f]*'),
    command_id             BLOB NOT NULL UNIQUE REFERENCES agent_command(id) ON DELETE RESTRICT,
    job_id                 BLOB NOT NULL REFERENCES job(id) ON DELETE RESTRICT,
    job_fencing_token      INTEGER NOT NULL CHECK (job_fencing_token >= 1),
    result_json            TEXT NOT NULL CHECK (json_valid(result_json) AND length(result_json) <= 1048576),
    result_sha256          TEXT NOT NULL CHECK (length(result_sha256) = 64 AND result_sha256 NOT GLOB '*[^0-9a-f]*'),
    recorded_at            INTEGER NOT NULL CHECK (recorded_at > 0),
    PRIMARY KEY (deployment_id, step_key),
    CHECK (json_type(result_json, '$.app_id') = 'text'
        AND json_extract(result_json, '$.app_id') = lower(substr(hex(app_id),1,8)||'-'||substr(hex(app_id),9,4)||'-'||substr(hex(app_id),13,4)||'-'||substr(hex(app_id),17,4)||'-'||substr(hex(app_id),21,12))),
    CHECK (json_type(result_json, '$.deployment_id') = 'text'
        AND json_extract(result_json, '$.deployment_id') = lower(substr(hex(deployment_id),1,8)||'-'||substr(hex(deployment_id),9,4)||'-'||substr(hex(deployment_id),13,4)||'-'||substr(hex(deployment_id),17,4)||'-'||substr(hex(deployment_id),21,12))),
    CHECK (json_type(result_json, '$.server_id') = 'text'
        AND json_extract(result_json, '$.server_id') = lower(substr(hex(server_id),1,8)||'-'||substr(hex(server_id),9,4)||'-'||substr(hex(server_id),13,4)||'-'||substr(hex(server_id),17,4)||'-'||substr(hex(server_id),21,12))),
    CHECK (json_type(result_json, '$.receipt_schema_version') = 'integer'
        AND json_extract(result_json, '$.receipt_schema_version') = 1),
    CHECK (json_type(result_json, '$.step') = 'text'
        AND json_extract(result_json, '$.step') = kind),
    CHECK (json_type(result_json, '$.deployment_fence') = 'integer'
        AND json_extract(result_json, '$.deployment_fence') = deployment_fence),
    CHECK (json_type(result_json, '$.spec_sha256') = 'text'
        AND json_extract(result_json, '$.spec_sha256') = spec_sha256)
);

CREATE INDEX idx_remote_deployment_step_receipt_command
    ON remote_deployment_step_receipt (command_id);

CREATE TRIGGER remote_deployment_step_receipt_no_update
BEFORE UPDATE ON remote_deployment_step_receipt
BEGIN
    SELECT RAISE(ABORT, 'remote deployment step receipts are immutable');
END;

CREATE TRIGGER remote_deployment_step_receipt_no_delete
BEFORE DELETE ON remote_deployment_step_receipt
BEGIN
    SELECT RAISE(ABORT, 'remote deployment step receipts are retained for audit and recovery');
END;

-- Direct SQL inserts must not bypass the same command/lease proof enforced by
-- the storage transaction: the deployment job and active job fence must match,
-- and the exact command must be acknowledged for this step on this server.
CREATE TRIGGER remote_deployment_step_receipt_command_guard
BEFORE INSERT ON remote_deployment_step_receipt
WHEN NOT EXISTS (
    SELECT 1
      FROM agent_command c
      JOIN job j ON j.id = NEW.job_id
      JOIN deployment d ON d.id = NEW.deployment_id
     WHERE c.id = NEW.command_id
       AND c.server_id = NEW.server_id
       AND c.job_id = NEW.job_id
       AND c.fencing_token = NEW.job_fencing_token
       AND c.step_key = NEW.step_key
       AND c.kind = NEW.kind
       AND c.state = 'acked'
       AND c.result_json IS NOT NULL
       AND j.fencing_token = NEW.job_fencing_token
       AND j.state IN ('running','inspecting')
       AND j.lease_expires_at > CAST(strftime('%s','now') AS INTEGER)
       AND d.job_id = NEW.job_id
)
BEGIN
    SELECT RAISE(ABORT, 'remote deployment step receipt lacks current lease and exact acknowledged command proof');
END;

CREATE TRIGGER remote_deployment_step_receipt_matches_saga
BEFORE INSERT ON remote_deployment_step_receipt
WHEN NOT EXISTS (
    SELECT 1 FROM remote_deployment_saga s
    WHERE s.deployment_id = NEW.deployment_id
      AND s.app_id = NEW.app_id
      AND s.server_id = NEW.server_id
      AND s.deployment_fence = NEW.deployment_fence
      AND NEW.job_fencing_token >= s.fencing_token
      AND s.spec_sha256 = NEW.spec_sha256
)
BEGIN
    SELECT RAISE(ABORT, 'remote deployment step receipt does not match immutable saga identity');
END;
