// Per-app deploy lease (Apps & Deploy: durable serialization).
//
// One claim per app, held across the whole deploy/rollback lifecycle
// and released on every exit path — see `ports::StoragePort` docs and
// `use_cases::{deploy, rollback, recover}`. The SQL mirrors
// `deployment.rs`: every mutation carries a same-transaction audit
// event; the CAS predicate (not application-level locking) decides
// who wins.

use sqlx::Pool;
use sqlx::Sqlite;

use sovereign_core::domain::{
    kind, AppId, AuditEvent, DeployLease, Deployment, DeploymentStatus, Timestamp,
};
use sovereign_core::error::AppError;

use crate::app::append_audit;

/// Claim the app's lease. CAS on a single `UPDATE`: the claimer wins
/// iff the lease columns are currently NULL. Losers (and winners'
/// callers) get exactly one owner per app.
pub(crate) async fn acquire(pool: &Pool<Sqlite>, app: AppId, holder: &str) -> Result<(), AppError> {
    let now = Timestamp::now();
    let mut tx = pool.begin().await.map_err(AppError::from)?;

    let result = sqlx::query(
        "UPDATE app SET deploy_lease_triggered_by = ?, deploy_lease_at = ?, \
         updated_at = ?, version = version + 1 \
         WHERE id = ? AND deploy_lease_at IS NULL",
    )
    .bind(holder)
    .bind(now.as_secs())
    .bind(now.as_secs())
    .bind(app.as_uuid())
    .execute(&mut *tx)
    .await
    .map_err(AppError::from)?;

    if result.rows_affected() == 0 {
        // Held (or the app vanished). Distinguish so the use-case
        // error names the real problem.
        let exists: Option<(String,)> = sqlx::query_as("SELECT name FROM app WHERE id = ?")
            .bind(app.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .map_err(AppError::from)?;
        tx.rollback().await.map_err(AppError::from)?;
        match exists {
            Some((name,)) => Err(AppError::DeploymentInProgress(name)),
            None => Err(AppError::not_found("app")),
        }
    } else {
        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: holder.to_string(),
                kind: kind::DEPLOY_TRANSITION,
                target: Some(format!("app:{app}")),
                payload: serde_json::json!({
                    "event": "deploy_lease_acquired",
                    "app_id": app.to_string(),
                    "holder": holder,
                }),
                policy_decision: None,
            },
        )
        .await?;
        tx.commit().await.map_err(AppError::from)?;
        Ok(())
    }
}

/// Release the app's lease. Idempotent: releasing a free lease is a
/// no-op (no audit noise for a release that released nothing).
pub(crate) async fn release(
    pool: &Pool<Sqlite>,
    app: AppId,
    reason: &str,
    actor: &str,
) -> Result<(), AppError> {
    let now = Timestamp::now();
    let mut tx = pool.begin().await.map_err(AppError::from)?;

    let result = sqlx::query(
        "UPDATE app SET deploy_lease_triggered_by = NULL, \
         deploy_lease_at = NULL, updated_at = ?, version = version + 1 \
         WHERE id = ? AND deploy_lease_at IS NOT NULL",
    )
    .bind(now.as_secs())
    .bind(app.as_uuid())
    .execute(&mut *tx)
    .await
    .map_err(AppError::from)?;

    if result.rows_affected() > 0 {
        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: now,
                actor: actor.to_string(),
                kind: kind::DEPLOY_TRANSITION,
                target: Some(format!("app:{app}")),
                payload: serde_json::json!({
                    "event": "deploy_lease_released",
                    "app_id": app.to_string(),
                    "reason": reason,
                    "released_by": actor,
                }),
                policy_decision: None,
            },
        )
        .await?;
    }
    tx.commit().await.map_err(AppError::from)?;
    Ok(())
}

/// Every currently-held lease, oldest claim first.
pub(crate) async fn list_held(pool: &Pool<Sqlite>) -> Result<Vec<DeployLease>, AppError> {
    let leases: Vec<(Vec<u8>, String, String, i64)> = sqlx::query_as(
        "SELECT id, name, deploy_lease_triggered_by, deploy_lease_at \
         FROM app WHERE deploy_lease_at IS NOT NULL \
         ORDER BY deploy_lease_at ASC, name ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(AppError::from)?;

    leases
        .into_iter()
        .map(|(id, app_name, holder, since)| {
            let id = AppId::from_bytes(
                TryInto::<[u8; 16]>::try_into(id)
                    .map_err(|_| AppError::Storage("app id is not 16 bytes".into()))?,
            );
            let app_id = id;
            Ok(DeployLease {
                app_id,
                app_name,
                holder,
                started_at: Timestamp::from(since),
            })
        })
        .collect()
}

/// All pre-terminal deployment rows, oldest first. The startup
/// reconciler sweeps these and fails them honestly.
pub(crate) async fn list_incomplete(pool: &Pool<Sqlite>) -> Result<Vec<Deployment>, AppError> {
    // Derived from the enum (not string literals) so a status rename
    // is caught at compile time, not by a sweep that returns nothing.
    let statuses: &[DeploymentStatus] = &[
        DeploymentStatus::Pending,
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
    ];
    let statuses: Vec<String> = statuses.iter().map(|s| s.to_string()).collect();
    let statuses: Vec<&str> = statuses.iter().map(String::as_str).collect();
    let mut rows = crate::row::select_unordered_deployments_by_statuses(pool, &statuses).await?;
    rows.sort_by_key(|d| d.started_at.as_secs());
    Ok(rows)
}
