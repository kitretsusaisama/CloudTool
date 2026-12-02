use sqlx::{Pool, Row, Sqlite};

use sovereign_core::domain::{
    validate_new_saga, validate_new_step_receipt, AdvanceRemoteDeploymentSaga, DeploymentId,
    NewRemoteDeploymentSaga, NewRemoteDeploymentStepReceipt, RemoteDeploymentSaga,
    RemoteDeploymentSagaEvent, RemoteDeploymentStepReceipt, RemoteDeploySpec, Timestamp,
};
use sovereign_core::error::AppError;

pub(crate) async fn create(
    pool: &Pool<Sqlite>,
    new: NewRemoteDeploymentSaga,
) -> Result<RemoteDeploymentSaga, AppError> {
    validate_new_saga(&new).map_err(AppError::validation)?;
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();
    sqlx::query(
        "INSERT INTO remote_deployment_saga (\
            deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,\
            spec_sha256,spec_json,requested_image_ref,container_name,created_at,updated_at\
         ) VALUES (?,?,?,1,?,?,'intent_recorded',?,?,?,?,?,?)",
    )
    .bind(new.deployment_id)
    .bind(new.app_id)
    .bind(new.server_id)
    .bind(new.fencing_token)
    .bind(new.deployment_fence)
    .bind(&new.spec_sha256)
    .bind(&new.spec_json)
    .bind(&new.requested_image_ref)
    .bind(&new.container_name)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| AppError::Storage(format!("create remote deployment saga: {error}")))?;

    sqlx::query(
        "INSERT INTO remote_deployment_saga_event \
         (deployment_id,generation,fencing_token,from_phase,to_phase,evidence_sha256,occurred_at) \
         VALUES (?,1,?,NULL,'intent_recorded',?,?)",
    )
    .bind(new.deployment_id)
    .bind(new.fencing_token)
    .bind(&new.spec_sha256)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    get(pool, new.deployment_id)
        .await?
        .ok_or_else(|| AppError::internal("remote deployment saga disappeared after creation"))
}

pub(crate) async fn advance(
    pool: &Pool<Sqlite>,
    update: AdvanceRemoteDeploymentSaga,
) -> Result<RemoteDeploymentSaga, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    // Reserve SQLite's writer and prove the caller still owns the current
    // deployment job lease before any saga phase can advance. A previously
    // acknowledged receipt remains reusable across attempts, but a stale or
    // expired attempt cannot commit the saga transition itself.
    let lease = sqlx::query(
        "UPDATE job SET updated_at=updated_at WHERE id=(SELECT job_id FROM deployment WHERE id=?) \
         AND fencing_token=? AND state IN ('running','inspecting') AND lease_expires_at>?",
    )
    .bind(update.deployment_id)
    .bind(update.fencing_token)
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await?;
    if lease.rows_affected() != 1 {
        return Err(AppError::Conflict("remote deployment job lease", update.fencing_token));
    }

    let current: RemoteDeploymentSaga = sqlx::query_as(
        "SELECT deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,\
         spec_sha256,spec_json,requested_image_ref,pinned_image_ref,container_name,container_id,host_port,\
         health_evidence_json,proxy_generation,failure_reason,compensation_evidence_json,created_at,updated_at \
         FROM remote_deployment_saga WHERE deployment_id=?",
    )
    .bind(update.deployment_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound("remote deployment saga"))?;

    if current.generation != update.expected_generation {
        return Err(AppError::Conflict("remote deployment saga", current.generation));
    }
    if update.fencing_token < current.fencing_token {
        return Err(AppError::Conflict("remote deployment saga fence", current.fencing_token));
    }
    if !current.phase.can_transition_to(update.next_phase) {
        return Err(AppError::InvalidTransition(
            "remote deployment saga",
            current.phase.to_string(),
            update.next_phase.to_string(),
        ));
    }
    if update.host_port.is_some_and(|port| port == 0) {
        return Err(AppError::validation("remote deployment host port must be non-zero"));
    }
    if let Some(ref reason) = update.failure_reason {
        if reason.is_empty() || reason.len() > 96
            || !reason.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.-".contains(&byte))
        {
            return Err(AppError::validation("remote deployment failure reason must be a bounded lowercase reason code"));
        }
    }
    let compensation_json = update.compensation_evidence.as_ref().map(serde_json::to_string)
        .transpose().map_err(|e| AppError::Storage(format!("serialize compensation evidence: {e}")))?;
    if compensation_json.as_ref().is_some_and(|value| value.len() > 16 * 1024) {
        return Err(AppError::validation("remote deployment compensation evidence exceeds 16 KiB"));
    }
    if update.next_phase == sovereign_core::domain::RemoteDeployPhase::Compensated {
        let evidence = update.compensation_evidence.as_ref()
            .ok_or_else(|| AppError::validation("compensated requires observed compensation evidence"))?;
        let object = evidence.as_object()
            .ok_or_else(|| AppError::validation("compensation evidence must be a JSON object"))?;
        if let Some(container_id) = current.container_id.as_deref() {
            const ALLOWED: [&str; 4] = ["container_id", "stopped", "removed", "observed_absent"];
            if object.len() != ALLOWED.len() || object.keys().any(|key| !ALLOWED.contains(&key.as_str()))
                || evidence.get("container_id").and_then(serde_json::Value::as_str) != Some(container_id)
                || evidence.get("stopped").and_then(serde_json::Value::as_bool) != Some(true)
                || evidence.get("removed").and_then(serde_json::Value::as_bool) != Some(true)
                || evidence.get("observed_absent").and_then(serde_json::Value::as_bool) != Some(true)
            {
                return Err(AppError::validation("compensated requires stop, remove, and absence evidence for the exact container"));
            }
        } else if let Some(pinned_image_ref) = current.pinned_image_ref.as_deref() {
            const ALLOWED: [&str; 3] = ["image_ref", "image_retained", "workload_absent"];
            if object.len() != ALLOWED.len() || object.keys().any(|key| !ALLOWED.contains(&key.as_str()))
                || evidence.get("image_ref").and_then(serde_json::Value::as_str) != Some(pinned_image_ref)
                || evidence.get("image_retained").and_then(serde_json::Value::as_bool) != Some(true)
                || evidence.get("workload_absent").and_then(serde_json::Value::as_bool) != Some(true)
            {
                return Err(AppError::validation("compensated after image pull requires exact retained-image and workload-absence evidence"));
            }
        } else if object.len() != 1 || object.get("no_effect").and_then(serde_json::Value::as_bool) != Some(true) {
            return Err(AppError::validation("compensated before image pull requires exact no_effect evidence"));
        }
    }
    let health_json = update.health_evidence.as_ref().map(serde_json::to_string)
        .transpose().map_err(|e| AppError::Storage(format!("serialize health evidence: {e}")))?;
    if health_json.as_ref().is_some_and(|value| value.len() > 16 * 1024) {
        return Err(AppError::validation("remote deployment health evidence exceeds 16 KiB"));
    }
    if matches!(update.next_phase,
        sovereign_core::domain::RemoteDeployPhase::ImageResolved
        | sovereign_core::domain::RemoteDeployPhase::ImagePulled)
    {
        let pinned = update.pinned_image_ref.as_deref().or(current.pinned_image_ref.as_deref())
            .ok_or_else(|| AppError::validation("image resolution/pull requires an immutable sha256 image reference"))?;
        if !is_pinned_image_ref(pinned) {
            return Err(AppError::validation("image resolution/pull requires an immutable sha256 image reference"));
        }
    }
    if update.next_phase == sovereign_core::domain::RemoteDeployPhase::ContainerCreated {
        if update.container_id.as_deref().is_none_or(str::is_empty) || update.host_port.is_none() {
            return Err(AppError::validation("container_created requires container identity and published host port"));
        }
    }
    if matches!(update.next_phase, sovereign_core::domain::RemoteDeployPhase::ContainerStarted
        | sovereign_core::domain::RemoteDeployPhase::HealthVerified
        | sovereign_core::domain::RemoteDeployPhase::PromotionPrepared
        | sovereign_core::domain::RemoteDeployPhase::Promoted
        | sovereign_core::domain::RemoteDeployPhase::Committed)
        && (current.container_id.is_none() || current.host_port.is_none())
    {
        return Err(AppError::validation("deployment phase requires a previously recorded container identity and port"));
    }
    if matches!(update.next_phase, sovereign_core::domain::RemoteDeployPhase::HealthVerified
        | sovereign_core::domain::RemoteDeployPhase::PromotionPrepared
        | sovereign_core::domain::RemoteDeployPhase::Promoted
        | sovereign_core::domain::RemoteDeployPhase::Committed)
    {
        let stored_evidence: Option<serde_json::Value> = current.health_evidence_json.as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| AppError::Storage(format!("stored remote health evidence is corrupt: {error}")))?;
        let evidence = update.health_evidence.as_ref().or(stored_evidence.as_ref())
            .ok_or_else(|| AppError::validation("health_verified and later phases require explicit positive health evidence"))?;
        validate_health_evidence(&current.spec_json, evidence)?;
    }
    if update.next_phase == sovereign_core::domain::RemoteDeployPhase::Promoted
        && update.proxy_generation.or(current.proxy_generation).is_none()
    {
        return Err(AppError::validation("promoted phase requires an atomic proxy generation receipt"));
    }

    // Phase changes that claim an external runtime effect must be justified by
    // the canonical immutable receipt for that exact logical step. This check
    // runs in the same SQLite write transaction as the generation CAS/event.
    // Compensation and operator-hold transitions intentionally do not require
    // a success receipt: they may be the only safe response to an unknown effect.
    let required_kind = match update.next_phase {
        sovereign_core::domain::RemoteDeployPhase::ImageResolved
        | sovereign_core::domain::RemoteDeployPhase::ImagePulled => Some("deploy.image_pull"),
        sovereign_core::domain::RemoteDeployPhase::ContainerCreated => Some("deploy.container_create"),
        sovereign_core::domain::RemoteDeployPhase::ContainerStarted => Some("deploy.container_start"),
        sovereign_core::domain::RemoteDeployPhase::HealthVerified => Some("deploy.health_verify"),
        _ => None,
    };
    if let Some(kind) = required_kind {
        let receipt: Option<RemoteDeploymentStepReceipt> = sqlx::query_as(
            "SELECT app_id,deployment_id,step_key,server_id,deployment_fence,spec_sha256,kind,params_sha256,\
             command_id,job_id,job_fencing_token,result_json,result_sha256,recorded_at \
             FROM remote_deployment_step_receipt WHERE deployment_id=? AND kind=? AND step_key=kind",
        )
        .bind(update.deployment_id)
        .bind(kind)
        .fetch_optional(&mut *tx)
        .await?;
        let receipt = receipt.ok_or_else(|| AppError::validation(
            "runtime phase advancement requires the corresponding acknowledged deployment step receipt",
        ))?;
        validate_phase_receipt(&current, &update, &receipt)?;
    }

    let changed = sqlx::query(
        "UPDATE remote_deployment_saga SET \
            generation=generation+1,fencing_token=?,phase=?,\
            pinned_image_ref=COALESCE(?,pinned_image_ref),\
            container_id=COALESCE(?,container_id),host_port=COALESCE(?,host_port),\
            health_evidence_json=COALESCE(?,health_evidence_json),\
            proxy_generation=COALESCE(?,proxy_generation),\
            failure_reason=COALESCE(?,failure_reason),compensation_evidence_json=COALESCE(?,compensation_evidence_json),updated_at=? \
         WHERE deployment_id=? AND generation=? AND fencing_token<=?",
    )
    .bind(update.fencing_token)
    .bind(update.next_phase)
    .bind(&update.pinned_image_ref)
    .bind(&update.container_id)
    .bind(update.host_port.map(i64::from))
    .bind(&health_json)
    .bind(update.proxy_generation)
    .bind(&update.failure_reason)
    .bind(&compensation_json)
    .bind(now)
    .bind(update.deployment_id)
    .bind(update.expected_generation)
    .bind(update.fencing_token)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(AppError::Conflict("remote deployment saga", current.generation));
    }

    let event_evidence = serde_json::json!({
        "phase": update.next_phase.as_str(),
        "pinned_image_ref": update.pinned_image_ref,
        "container_id": update.container_id,
        "host_port": update.host_port,
        "health_evidence": update.health_evidence,
        "proxy_generation": update.proxy_generation,
        "failure_reason": update.failure_reason,
        "compensation_evidence": update.compensation_evidence,
    });
    use sha2::Digest;
    let evidence_sha256 = hex::encode(sha2::Sha256::digest(event_evidence.to_string().as_bytes()));
    sqlx::query(
        "INSERT INTO remote_deployment_saga_event \
         (deployment_id,generation,fencing_token,from_phase,to_phase,evidence_sha256,occurred_at) \
         VALUES (?,?,?,?,?,?,?)",
    )
    .bind(update.deployment_id)
    .bind(current.generation + 1)
    .bind(update.fencing_token)
    .bind(current.phase)
    .bind(update.next_phase)
    .bind(evidence_sha256)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    get(pool, update.deployment_id)
        .await?
        .ok_or_else(|| AppError::internal("remote deployment saga disappeared after advancement"))
}

pub(crate) async fn record_step_receipt(
    pool: &Pool<Sqlite>,
    new: NewRemoteDeploymentStepReceipt,
) -> Result<RemoteDeploymentStepReceipt, AppError> {
    let result_json = validate_new_step_receipt(&new).map_err(AppError::validation)?;
    use sha2::Digest;
    let result_sha256 = hex::encode(sha2::Sha256::digest(result_json.as_bytes()));
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    // Reserve SQLite's writer before checking job ownership. A reclaiming
    // worker cannot race this check and make a stale receipt authoritative.
    let lease = sqlx::query(
        "UPDATE job SET updated_at=updated_at WHERE id=? AND fencing_token=? \
         AND state IN ('running','inspecting') AND lease_expires_at>?",
    )
    .bind(new.job_id)
    .bind(new.job_fencing_token)
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await?;
    if lease.rows_affected() != 1 {
        return Err(AppError::Conflict("remote deployment job lease", new.job_fencing_token));
    }

    let saga = sqlx::query(
        "SELECT s.app_id,s.server_id,s.deployment_fence,s.spec_sha256,s.fencing_token,d.job_id \
         FROM remote_deployment_saga s JOIN deployment d ON d.id=s.deployment_id \
         WHERE s.deployment_id=?",
    )
    .bind(new.deployment_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound("remote deployment saga"))?;
    let saga_app: uuid::Uuid = saga.try_get("app_id").map_err(AppError::from)?;
    let saga_server: uuid::Uuid = saga.try_get("server_id").map_err(AppError::from)?;
    let saga_deployment_fence: i64 = saga.try_get("deployment_fence").map_err(AppError::from)?;
    let saga_spec_sha256: String = saga.try_get("spec_sha256").map_err(AppError::from)?;
    let saga_job_fence: i64 = saga.try_get("fencing_token").map_err(AppError::from)?;
    let deployment_job: Option<uuid::Uuid> = saga.try_get("job_id").map_err(AppError::from)?;
    if saga_app != new.app_id.as_uuid()
        || saga_server != new.server_id.as_uuid()
        || saga_deployment_fence != new.deployment_fence
        || saga_spec_sha256 != new.spec_sha256
        || deployment_job != Some(new.job_id.as_uuid())
        || new.job_fencing_token < saga_job_fence
    {
        return Err(AppError::validation("step receipt does not match the current immutable deployment or job identity"));
    }

    // A receipt is only evidence of an accepted agent acknowledgement, never
    // an arbitrary caller assertion. Verify the exact command row and digest
    // while holding the same write transaction as the immutable insert.
    let command = sqlx::query(
        "SELECT server_id,job_id,fencing_token,step_key,kind,params_json,state,result_json \
         FROM agent_command WHERE id=?",
    )
    .bind(new.command_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound("acknowledged deployment command"))?;
    let command_server: uuid::Uuid = command.try_get("server_id").map_err(AppError::from)?;
    let command_job: uuid::Uuid = command.try_get("job_id").map_err(AppError::from)?;
    let command_fence: i64 = command.try_get("fencing_token").map_err(AppError::from)?;
    let command_step_key: String = command.try_get("step_key").map_err(AppError::from)?;
    let command_kind: String = command.try_get("kind").map_err(AppError::from)?;
    let command_params: String = command.try_get("params_json").map_err(AppError::from)?;
    let command_state: String = command.try_get("state").map_err(AppError::from)?;
    let command_result: Option<String> = command.try_get("result_json").map_err(AppError::from)?;
    let params_sha256 = hex::encode(sha2::Sha256::digest(command_params.as_bytes()));
    let command_result_value: Option<serde_json::Value> = command_result.as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| AppError::Storage(format!("acknowledged command result is corrupt: {error}")))?;
    if command_server != new.server_id.as_uuid()
        || command_job != new.job_id.as_uuid()
        || command_fence != new.job_fencing_token
        || command_step_key != new.step_key
        || command_kind != new.kind
        || command_state != "acked"
        || params_sha256 != new.params_sha256
        || command_result_value.as_ref() != Some(&new.result)
    {
        return Err(AppError::validation("step receipt is not backed by the exact acknowledged command and result"));
    }

    sqlx::query(
        "INSERT INTO remote_deployment_step_receipt \
         (deployment_id,app_id,step_key,server_id,deployment_fence,spec_sha256,kind,params_sha256, \
          command_id,job_id,job_fencing_token,result_json,result_sha256,recorded_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(deployment_id,step_key) DO NOTHING",
    )
    .bind(new.deployment_id)
    .bind(new.app_id)
    .bind(&new.step_key)
    .bind(new.server_id)
    .bind(new.deployment_fence)
    .bind(&new.spec_sha256)
    .bind(&new.kind)
    .bind(&new.params_sha256)
    .bind(new.command_id)
    .bind(new.job_id)
    .bind(new.job_fencing_token)
    .bind(&result_json)
    .bind(&result_sha256)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    let receipt: RemoteDeploymentStepReceipt = sqlx::query_as(
        "SELECT app_id,deployment_id,step_key,server_id,deployment_fence,spec_sha256,kind,params_sha256,\
         command_id,job_id,job_fencing_token,result_json,result_sha256,recorded_at \
         FROM remote_deployment_step_receipt WHERE deployment_id=? AND step_key=?",
    )
    .bind(new.deployment_id)
    .bind(&new.step_key)
    .fetch_one(&mut *tx)
    .await?;
    // Exact same logical effect is idempotent across reclaimed job attempts.
    // Any changed spec, parameters, operation kind, or result is a conflict.
    if receipt.app_id != new.app_id
        || receipt.server_id != new.server_id
        || receipt.deployment_fence != new.deployment_fence
        || receipt.spec_sha256 != new.spec_sha256
        || receipt.kind != new.kind
        || receipt.params_sha256 != new.params_sha256
        || receipt.result_json != result_json
        || receipt.result_sha256 != result_sha256
        || receipt.job_id != new.job_id
    {
        return Err(AppError::validation("logical deployment step already has a different immutable receipt"));
    }
    tx.commit().await?;
    Ok(receipt)
}

pub(crate) async fn get_step_receipt(
    pool: &Pool<Sqlite>,
    deployment_id: DeploymentId,
    step_key: &str,
) -> Result<Option<RemoteDeploymentStepReceipt>, AppError> {
    sovereign_core::domain::validate_command_step_key(step_key)
        .map_err(AppError::validation)?;
    sqlx::query_as(
        "SELECT app_id,deployment_id,step_key,server_id,deployment_fence,spec_sha256,kind,params_sha256,\
         command_id,job_id,job_fencing_token,result_json,result_sha256,recorded_at \
         FROM remote_deployment_step_receipt WHERE deployment_id=? AND step_key=?",
    )
    .bind(deployment_id)
    .bind(step_key)
    .fetch_optional(pool)
    .await
    .map_err(AppError::from)
}

pub(crate) async fn get(
    pool: &Pool<Sqlite>,
    deployment_id: DeploymentId,
) -> Result<Option<RemoteDeploymentSaga>, AppError> {
    sqlx::query_as("SELECT deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,\
         spec_sha256,spec_json,requested_image_ref,pinned_image_ref,container_name,container_id,host_port,\
         health_evidence_json,proxy_generation,failure_reason,compensation_evidence_json,created_at,updated_at \
         FROM remote_deployment_saga WHERE deployment_id=?")
        .bind(deployment_id)
        .fetch_optional(pool)
        .await
        .map_err(AppError::from)
}

fn validate_phase_receipt(
    saga: &RemoteDeploymentSaga,
    update: &AdvanceRemoteDeploymentSaga,
    receipt: &RemoteDeploymentStepReceipt,
) -> Result<(), AppError> {
    let kind = match update.next_phase {
        sovereign_core::domain::RemoteDeployPhase::ImageResolved
        | sovereign_core::domain::RemoteDeployPhase::ImagePulled => "deploy.image_pull",
        sovereign_core::domain::RemoteDeployPhase::ContainerCreated => "deploy.container_create",
        sovereign_core::domain::RemoteDeployPhase::ContainerStarted => "deploy.container_start",
        sovereign_core::domain::RemoteDeployPhase::HealthVerified => "deploy.health_verify",
        _ => return Ok(()),
    };
    if receipt.deployment_id != saga.deployment_id
        || receipt.app_id != saga.app_id
        || receipt.server_id != saga.server_id
        || receipt.deployment_fence != saga.deployment_fence
        || receipt.spec_sha256 != saga.spec_sha256
        || receipt.kind != kind
        || receipt.step_key != kind
    {
        return Err(AppError::validation("deployment step receipt does not match the exact saga identity and canonical step"));
    }
    let result: serde_json::Value = serde_json::from_str(&receipt.result_json)
        .map_err(|_| AppError::Storage("stored deployment step receipt result is corrupt".to_string()))?;
    let app_id = saga.app_id.to_string();
    let deployment_id = saga.deployment_id.to_string();
    let server_id = saga.server_id.to_string();
    let common_matches = result.get("receipt_schema_version").and_then(serde_json::Value::as_u64) == Some(1)
        && result.get("step").and_then(serde_json::Value::as_str) == Some(kind)
        && result.get("app_id").and_then(serde_json::Value::as_str) == Some(app_id.as_str())
        && result.get("deployment_id").and_then(serde_json::Value::as_str) == Some(deployment_id.as_str())
        && result.get("server_id").and_then(serde_json::Value::as_str) == Some(server_id.as_str())
        && result.get("deployment_fence").and_then(serde_json::Value::as_i64) == Some(saga.deployment_fence)
        && result.get("spec_sha256").and_then(serde_json::Value::as_str) == Some(saga.spec_sha256.as_str());
    if !common_matches {
        return Err(AppError::validation("deployment step receipt result does not match its immutable saga identity"));
    }

    use sovereign_core::domain::RemoteDeployPhase;
    match update.next_phase {
        RemoteDeployPhase::ImageResolved | RemoteDeployPhase::ImagePulled => {
            let pinned = result.get("pinned_image_ref").and_then(serde_json::Value::as_str)
                .ok_or_else(|| AppError::validation("image-pull receipt is missing its pinned image reference"))?;
            if result.get("requested_image_ref").and_then(serde_json::Value::as_str) != Some(saga.requested_image_ref.as_str())
                || !is_pinned_image_ref(pinned)
                || update.pinned_image_ref.as_deref().or(saga.pinned_image_ref.as_deref()) != Some(pinned)
            {
                return Err(AppError::validation("image-pull receipt does not prove the exact requested repository and pinned digest"));
            }
        }
        RemoteDeployPhase::ContainerCreated => {
            let container_id = result.get("container_id").and_then(serde_json::Value::as_str);
            let host_port = result.get("host_port").and_then(serde_json::Value::as_u64);
            if container_id.is_none_or(str::is_empty)
                || update.container_id.as_deref() != container_id
                || host_port.is_none_or(|port| port == 0 || port > u16::MAX as u64)
                || update.host_port.map(u64::from) != host_port
                || result.get("container_name").and_then(serde_json::Value::as_str) != Some(saga.container_name.as_str())
                || result.get("image_ref").and_then(serde_json::Value::as_str) != saga.pinned_image_ref.as_deref()
                || !matches!(result.get("state").and_then(serde_json::Value::as_str), Some("created" | "running"))
            {
                return Err(AppError::validation("container-create receipt does not prove the exact owned container identity and loopback port"));
            }
        }
        RemoteDeployPhase::ContainerStarted => {
            if result.get("started").and_then(serde_json::Value::as_bool) != Some(true)
                || result.get("container_id").and_then(serde_json::Value::as_str) != saga.container_id.as_deref()
                || result.get("host_port").and_then(serde_json::Value::as_u64) != saga.host_port.map(u64::from)
                || result.get("container_name").and_then(serde_json::Value::as_str) != Some(saga.container_name.as_str())
            {
                return Err(AppError::validation("container-start receipt does not prove the exact recorded runtime identity"));
            }
        }
        RemoteDeployPhase::HealthVerified => {
            let evidence = update.health_evidence.as_ref()
                .ok_or_else(|| AppError::validation("health-verified phase requires health evidence derived from its worker receipt"))?;
            let spec: RemoteDeploySpec = serde_json::from_str(&saga.spec_json)
                .map_err(|_| AppError::Storage("stored remote deployment spec is corrupt".to_string()))?;
            if result.get("healthy").and_then(serde_json::Value::as_bool) != Some(true)
                || result.get("container_id").and_then(serde_json::Value::as_str) != saga.container_id.as_deref()
                || result.get("host_port").and_then(serde_json::Value::as_u64) != saga.host_port.map(u64::from)
                || result.get("health_path").and_then(serde_json::Value::as_str) != Some(spec.health_path.as_str())
                || result.get("latency_ms").and_then(serde_json::Value::as_u64) != evidence.get("latency_ms").and_then(serde_json::Value::as_u64)
                || evidence.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
                || evidence.get("health_path").and_then(serde_json::Value::as_str) != Some(spec.health_path.as_str())
            {
                return Err(AppError::validation("health evidence does not match the exact successful worker health receipt"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_health_evidence(spec_json: &str, evidence: &serde_json::Value) -> Result<(), AppError> {
    let spec: RemoteDeploySpec = serde_json::from_str(spec_json)
        .map_err(|_| AppError::Storage("stored remote deployment spec is corrupt".to_string()))?;
    let object = evidence.as_object()
        .ok_or_else(|| AppError::validation("health evidence must be a JSON object"))?;
    const ALLOWED: [&str; 4] = ["ok", "latency_ms", "health_path", "checked_at_unix"];
    if object.len() != ALLOWED.len() || object.keys().any(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(AppError::validation("health evidence contains unknown or missing fields"));
    }
    if evidence.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
        || evidence.get("latency_ms").and_then(serde_json::Value::as_u64).is_none_or(|value| value > 120_000)
        || evidence.get("health_path").and_then(serde_json::Value::as_str) != Some(spec.health_path.as_str())
        || evidence.get("checked_at_unix").and_then(serde_json::Value::as_i64).is_none_or(|value| value <= 0)
    {
        return Err(AppError::validation("health evidence does not prove a bounded successful probe of the declared path"));
    }
    Ok(())
}

fn is_pinned_image_ref(value: &str) -> bool {
    let Some((repository, digest)) = value.rsplit_once("@sha256:") else { return false };
    !repository.is_empty() && digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) async fn list_events(
    pool: &Pool<Sqlite>,
    deployment_id: DeploymentId,
    limit: u32,
) -> Result<Vec<RemoteDeploymentSagaEvent>, AppError> {
    let limit = limit.clamp(1, 500) as i64;
    sqlx::query_as(
        "SELECT * FROM remote_deployment_saga_event WHERE deployment_id=? ORDER BY generation ASC LIMIT ?",
    )
    .bind(deployment_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(AppError::from)
}

pub(crate) async fn list_recoverable(
    pool: &Pool<Sqlite>,
    limit: u32,
) -> Result<Vec<RemoteDeploymentSaga>, AppError> {
    let limit = limit.clamp(1, 500) as i64;
    sqlx::query_as(
        "SELECT deployment_id,app_id,server_id,generation,fencing_token,deployment_fence,phase,\
         spec_sha256,spec_json,requested_image_ref,pinned_image_ref,container_name,container_id,host_port,\
         health_evidence_json,proxy_generation,failure_reason,compensation_evidence_json,created_at,updated_at \
         FROM remote_deployment_saga \
         WHERE phase NOT IN ('committed','compensated','needs_operator') \
         ORDER BY updated_at ASC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(AppError::from)
}
