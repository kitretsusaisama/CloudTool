// Deployment writers: `begin`, `transition`. The state machine is
// enforced in `transition`; the SQL is a dumb setter. Per
// `docs/architecture.md` §3.3 the transition is the *only* code that
// writes `deployment.status`, and the audit append is in the same
// transaction as the status update.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{
    kind, AuditEvent, Deployment, DeploymentEvent, DeploymentId, DeploymentStatus, FailureReport,
    JobId, NewDeployment, Timestamp,
};
use sovereign_core::error::AppError;

use crate::app::append_audit;
use crate::row;

const DEPLOYMENT_COLUMNS: &str = "id, app_id, image_ref, strategy, status, started_at, \
                                   finished_at, triggered_by, risk_score, policy_decision, \
                                   error, target_deployment_id, host_port, version, \
                                   job_id, failure_json";

pub(crate) async fn begin(
    pool: &Pool<Sqlite>,
    new: NewDeployment,
    actor: &str,
) -> Result<Deployment, AppError> {
    if new.image_ref.trim().is_empty() {
        return Err(AppError::validation(
            "deployment image_ref must not be empty",
        ));
    }
    // Validate triggered_by vocabulary (07.5)
    sovereign_core::domain::TriggeredBy::parse(&new.triggered_by)
        .map_err(|e| AppError::validation(format!("deployment triggered_by: {e}")))?;

    let id = DeploymentId::generate();
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    sqlx::query(&format!(
        "INSERT INTO deployment ({DEPLOYMENT_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?, NULL, NULL, NULL, NULL, 1, ?, NULL)"
    ))
    .bind(id.as_uuid())
    .bind(new.app_id.as_uuid())
    .bind(&new.image_ref)
    .bind(new.strategy.as_str())
    .bind(DeploymentStatus::Pending.to_string())
    .bind(now.as_secs())
    .bind(&new.triggered_by)
    .bind(new.risk_score)
    .bind(new.job_id.map(|j| j.as_uuid()))
    .execute(&mut *tx)
    .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::DEPLOY_START,
            target: Some(format!("deployment:{id}")),
            payload: serde_json::json!({
                "app_id": new.app_id.to_string(),
                "image_ref": new.image_ref,
                "strategy": new.strategy.as_str(),
                "triggered_by": new.triggered_by,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_deployment_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("deployment vanished after insert"))
}

pub(crate) async fn transition(
    pool: &Pool<Sqlite>,
    id: DeploymentId,
    event: DeploymentEvent,
    actor: &str,
) -> Result<Deployment, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    // Load current row inside the transaction so we observe a
    // consistent state for the state-machine check.
    let current = row::select_deployment_by_id(&mut *tx, id).await?;
    let current = current.ok_or(AppError::not_found("deployment"))?;

    if !current.status.can_transition_to(event.to) {
        return Err(AppError::InvalidTransition(
            "deployment",
            current.status.to_string(),
            event.to.to_string(),
        ));
    }

    // Failed deployments need an error message and optional failure_json.
    // All other transitions ignore whatever was passed.
    let (error_value, failure_json): (Option<String>, Option<String>) = if event.to == DeploymentStatus::Failed {
        let err = event.failure.as_ref().map(|f| f.message.clone()).or(event.error.clone());
        let fj = event.failure.as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| AppError::Storage(format!("failed to encode deployment failure report: {error}")))?;
        (err, fj)
    } else {
        (None, None)
    };

    // The terminal-ish states set `finished_at` so the doctor can show
    // deploy duration. The "post-commit" events (Healthy, Failed,
    // RolledBack) all set it.
    let finished_at = if matches!(
        event.to,
        DeploymentStatus::Healthy | DeploymentStatus::Failed | DeploymentStatus::RolledBack
    ) {
        Some(now)
    } else {
        None
    };

    let rows = sqlx::query(
        "UPDATE deployment SET status = ?, finished_at = ?, error = ?, failure_json = ?, \
         version = version + 1 WHERE id = ? AND version = ?",
    )
    .bind(event.to.to_string())
    .bind(finished_at.map(|t| t.as_secs()))
    .bind(error_value.as_deref())
    .bind(failure_json.as_deref())
    .bind(id.as_uuid())
    .bind(current.version)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows == 0 {
        // Should be unreachable since we just read the row, but be safe.
        return Err(AppError::Conflict("deployment", current.version));
    }

    // On Healthy, also bump `app.image_ref` so `app` reflects "the
    // last successfully deployed image." This is the only place
    // `app.image_ref` is mutated from a deployment.
    if event.to == DeploymentStatus::Healthy {
        sqlx::query(
            "UPDATE app SET image_ref = ?, updated_at = ?, version = version + 1 \
                     WHERE id = ?",
        )
        .bind(&current.image_ref)
        .bind(now.as_secs())
        .bind(current.app_id.as_uuid())
        .execute(&mut *tx)
        .await?;
    }

    let audit_kind = if event.to == DeploymentStatus::RolledBack {
        kind::ROLLBACK
    } else {
        kind::DEPLOY_TRANSITION
    };

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: audit_kind,
            target: Some(format!("deployment:{id}")),
            payload: serde_json::json!({
                "from": current.status.to_string(),
                "to": event.to.to_string(),
                "error": event.error,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_deployment_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("deployment vanished after transition"))
}

/// Set the `host_port` on an existing deployment row.
///
/// The host port is only known *after* the container is created — the
/// runtime picks an ephemeral loopback port so two versions of the
/// same app can be up at once (blue-green). The deploy use case calls
/// this once it has asked the runtime where the container landed, so
/// the proxy, `sovereign logs`, and `sovereign domain add` all read
/// the same number instead of each re-deriving it.
///
/// Idempotent: setting the same port twice is a no-op beyond the
/// version bump.
pub(crate) async fn set_host_port(
    pool: &Pool<Sqlite>,
    id: DeploymentId,
    host_port: u16,
    actor: &str,
) -> Result<Deployment, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let current = row::select_deployment_by_id(&mut *tx, id).await?;
    let current = current.ok_or(AppError::not_found("deployment"))?;

    let updated = sqlx::query(
        "UPDATE deployment SET host_port = ?, version = version + 1 \
         WHERE id = ? AND version = ?",
    )
    .bind(i64::from(host_port))
    .bind(id.as_uuid())
    .bind(current.version)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AppError::Conflict("deployment", current.version));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::DEPLOY_TRANSITION,
            target: Some(format!("deployment:{id}")),
            payload: serde_json::json!({
                "event": "host_port_bound",
                "host_port": host_port,
                "app_id": current.app_id.to_string(),
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_deployment_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("deployment vanished after set_host_port"))
}

/// Set the `target_deployment_id` on an existing deployment row. Used
/// by the F5 rollback use case to mark "this rollback replaced
/// deployment X" without a separate join table. The caller's actor is
/// recorded in the audit trail.
pub(crate) async fn set_rollback_target(
    pool: &Pool<Sqlite>,
    id: DeploymentId,
    target: DeploymentId,
    actor: &str,
) -> Result<Deployment, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let current = row::select_deployment_by_id(&mut *tx, id).await?;
    let current = current.ok_or(AppError::not_found("deployment"))?;

    let updated = sqlx::query(
        "UPDATE deployment SET target_deployment_id = ?, version = version + 1 \
         WHERE id = ? AND version = ?",
    )
    .bind(target.as_uuid())
    .bind(id.as_uuid())
    .bind(current.version)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AppError::Conflict("deployment", current.version));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::ROLLBACK, // re-use the existing rollback kind
            target: Some(format!("deployment:{id}")),
            payload: serde_json::json!({
                "rollback": "set_target",
                "deployment_id": id,
                "target_deployment_id": target,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_deployment_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("deployment vanished after set_rollback_target"))
}

pub(crate) async fn set_job_id(
    pool: &Pool<Sqlite>,
    id: DeploymentId,
    job_id: JobId,
) -> Result<(), AppError> {
    sqlx::query("UPDATE deployment SET job_id = ? WHERE id = ?")
        .bind(job_id.as_uuid())
        .bind(id.as_uuid())
        .execute(pool)
        .await?;
    Ok(())
}

pub(crate) async fn set_failure(
    pool: &Pool<Sqlite>,
    id: DeploymentId,
    failure: &FailureReport,
) -> Result<(), AppError> {
    let json_str = serde_json::to_string(failure)
        .map_err(|e| AppError::Storage(format!("failed to serialize FailureReport: {e}")))?;
    let rows = sqlx::query("UPDATE deployment SET failure_json = ?, error = ? WHERE id = ?")
        .bind(&json_str)
        .bind(&failure.message)
        .bind(id.as_uuid())
        .execute(pool)
        .await?
        .rows_affected();
    if rows == 0 {
        return Err(AppError::not_found("deployment"));
    }
    Ok(())
}
