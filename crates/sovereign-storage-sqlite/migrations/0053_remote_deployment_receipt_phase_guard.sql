-- P11.25f: an acknowledged step receipt is the authority for recording a
-- runtime effect in the saga. API checks give useful errors; this trigger
-- prevents direct SQL callers from advancing the saga with fabricated fields.
-- One canonical logical step of each kind is permitted per deployment. The
-- primary key (deployment_id, step_key) plus the canonical-key trigger below
-- provides this without a risky migration-time deduplication of historical rows.
CREATE TRIGGER remote_deployment_step_receipt_canonical_step_key
BEFORE INSERT ON remote_deployment_step_receipt
WHEN NEW.step_key != NEW.kind
BEGIN
    SELECT RAISE(ABORT, 'remote deployment receipt step key must equal its canonical operation kind');
END;

-- Every phase change is fenced by the deployment's currently leased job.
-- This prevents a former attempt from committing saga state after lease expiry,
-- even when it has a valid receipt from an operation accepted earlier.
CREATE TRIGGER remote_deployment_saga_job_lease_guard
BEFORE UPDATE OF phase ON remote_deployment_saga
WHEN NOT EXISTS (
    SELECT 1
      FROM deployment d
      JOIN job j ON j.id = d.job_id
     WHERE d.id = NEW.deployment_id
       AND j.fencing_token = NEW.fencing_token
       AND j.state IN ('running','inspecting')
       AND j.lease_expires_at > CAST(strftime('%s','now') AS INTEGER)
)
BEGIN
    SELECT RAISE(ABORT, 'remote deployment saga transition requires the current live job lease');
END;

CREATE TRIGGER remote_deployment_saga_receipt_phase_guard
BEFORE UPDATE OF phase ON remote_deployment_saga
WHEN NEW.phase IN ('image_resolved','image_pulled','container_created','container_started','health_verified')
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1
          FROM remote_deployment_step_receipt r
         WHERE r.deployment_id = NEW.deployment_id
           AND r.app_id = NEW.app_id
           AND r.server_id = NEW.server_id
           AND r.deployment_fence = NEW.deployment_fence
           AND r.spec_sha256 = NEW.spec_sha256
           AND r.step_key = r.kind
           AND r.kind = CASE NEW.phase
               WHEN 'image_resolved' THEN 'deploy.image_pull'
               WHEN 'image_pulled' THEN 'deploy.image_pull'
               WHEN 'container_created' THEN 'deploy.container_create'
               WHEN 'container_started' THEN 'deploy.container_start'
               WHEN 'health_verified' THEN 'deploy.health_verify'
           END
           AND (
               (NEW.phase IN ('image_resolved','image_pulled')
                   AND json_type(r.result_json, '$.pinned_image_ref') = 'text'
                   AND json_extract(r.result_json, '$.pinned_image_ref') = NEW.pinned_image_ref
                   AND json_extract(r.result_json, '$.requested_image_ref') = NEW.requested_image_ref
                   AND instr(NEW.pinned_image_ref, '@sha256:') > 0
                   AND length(NEW.pinned_image_ref) = instr(NEW.pinned_image_ref, '@sha256:') + 71
                   AND substr(NEW.pinned_image_ref, instr(NEW.pinned_image_ref, '@sha256:') + 8) NOT GLOB '*[^0-9a-f]*')
               OR
               (NEW.phase = 'container_created'
                   AND json_extract(r.result_json, '$.container_id') = NEW.container_id
                   AND json_extract(r.result_json, '$.container_name') = NEW.container_name
                   AND json_extract(r.result_json, '$.host_port') = NEW.host_port
                   AND json_extract(r.result_json, '$.image_ref') = NEW.pinned_image_ref
                   AND json_extract(r.result_json, '$.state') IN ('created','running'))
               OR
               (NEW.phase = 'container_started'
                   AND json_type(r.result_json, '$.started') = 'true'
                   AND json_extract(r.result_json, '$.container_id') = NEW.container_id
                   AND json_extract(r.result_json, '$.container_name') = NEW.container_name
                   AND json_extract(r.result_json, '$.host_port') = NEW.host_port)
               OR
               (NEW.phase = 'health_verified'
                   AND json_type(r.result_json, '$.healthy') = 'true'
                   AND json_extract(r.result_json, '$.container_id') = NEW.container_id
                   AND json_extract(r.result_json, '$.host_port') = NEW.host_port
                   AND json_extract(r.result_json, '$.health_path') = json_extract(NEW.spec_json, '$.health_path')
                   AND json_extract(r.result_json, '$.latency_ms') = json_extract(NEW.health_evidence_json, '$.latency_ms'))
           )
    ) THEN RAISE(ABORT, 'remote deployment phase requires a matching acknowledged step receipt') END;
END;
