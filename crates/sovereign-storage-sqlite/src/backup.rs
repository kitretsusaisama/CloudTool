// Backup writers: `begin`, `complete`, `verify`, `delete`, `prune`.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{
    kind, AuditEvent, Backup, BackupArtifact, BackupId, BackupSet, BackupSetState, BackupStatus,
    NewBackup, Timestamp,
};
use sovereign_core::error::AppError;

use crate::app::append_audit;
use crate::row;

pub(crate) async fn begin(
    pool: &Pool<Sqlite>,
    new: NewBackup,
    actor: &str,
) -> Result<Backup, AppError> {
    if new.target.trim().is_empty() {
        return Err(AppError::validation("backup target must not be empty"));
    }
    let id = BackupId::generate();
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO backup (id, target, status, size_bytes, location, started_at, \
         finished_at, verified_at, verify_result, error) \
         VALUES (?, ?, ?, NULL, NULL, ?, NULL, NULL, NULL, NULL)",
    )
    .bind(id.as_uuid())
    .bind(&new.target)
    .bind(BackupStatus::Pending.to_string())
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_CREATE,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({ "target": new.target }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_backup_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("backup vanished after insert"))
}

pub(crate) async fn complete(
    pool: &Pool<Sqlite>,
    id: BackupId,
    status: BackupStatus,
    size_bytes: Option<i64>,
    location: Option<String>,
    error: Option<String>,
    actor: &str,
) -> Result<Backup, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let rows = sqlx::query(
        "UPDATE backup SET status = ?, size_bytes = ?, location = ?, finished_at = ?, \
         error = ? WHERE id = ?",
    )
    .bind(status.to_string())
    .bind(size_bytes)
    .bind(location.as_deref())
    .bind(now.as_secs())
    .bind(error.as_deref())
    .bind(id.as_uuid())
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("backup"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_CREATE,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({
                "status": status.to_string(),
                "size_bytes": size_bytes,
                "error": error,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_backup_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("backup vanished after complete"))
}

pub(crate) async fn verify(
    pool: &Pool<Sqlite>,
    id: BackupId,
    verify_result: serde_json::Value,
    actor: &str,
) -> Result<Backup, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let serialized = serde_json::to_string(&verify_result)
        .map_err(|e| AppError::internal(format!("verify_result serialize: {e}")))?;

    let rows = sqlx::query(
        "UPDATE backup SET status = ?, verified_at = ?, verify_result = ? WHERE id = ?",
    )
    .bind(BackupStatus::Verified.to_string())
    .bind(now.as_secs())
    .bind(serialized)
    .bind(id.as_uuid())
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("backup"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_VERIFY,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({ "result": verify_result }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_backup_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("backup vanished after verify"))
}

/// Delete a single backup row. Called by `prune_backups` after the
/// snapshot file has been removed from the sink.
///
/// Audit rows are deliberately NOT deleted: `audit_event` is
/// append-only (triggers in migration 0002 abort UPDATE/DELETE), and
/// the audit trail of a backup's creation/deletion is exactly what a
/// retention policy must preserve. The old code issued a DELETE that
/// the trigger rejected, so any prune that selected a row failed.
pub(crate) async fn delete(pool: &Pool<Sqlite>, id: BackupId, actor: &str) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    // Delete the backup row.
    let rows = sqlx::query("DELETE FROM backup WHERE id = ?")
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?
        .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("backup"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_PRUNE,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({ "action": "delete" }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Delete backups according to a retention policy. `keep_last` keeps
/// the N most recent backups (by started_at). `older_than` deletes
/// backups whose `started_at` is before the given timestamp. At least
/// one of the two must be Some. Returns the IDs of deleted backups.
pub(crate) async fn prune(
    pool: &Pool<Sqlite>,
    keep_last: Option<u32>,
    older_than: Option<Timestamp>,
    actor: &str,
) -> Result<Vec<BackupId>, AppError> {
    if keep_last.is_none() && older_than.is_none() {
        return Err(AppError::validation(
            "prune_backups requires keep_last or older_than",
        ));
    }

    // Fetch all backups (sorted by started_at DESC), then let the core
    // retention policy pick which to delete. Backup counts are small
    // (< 1000), so this is efficient.
    let all_backups = row::select_recent_backups(pool, 10000).await?;
    let candidates: Vec<(BackupId, Timestamp)> =
        all_backups.iter().map(|b| (b.id, b.started_at)).collect();
    let to_delete =
        sovereign_core::use_cases::backup::prune_selection(&candidates, keep_last, older_than);

    if to_delete.is_empty() {
        return Ok(Vec::new());
    }

    // Delete each backup in its own transaction (with audit).
    let mut deleted = Vec::new();
    for id in to_delete {
        delete(pool, id, actor).await?;
        deleted.push(id);
    }
    Ok(deleted)
}

pub(crate) async fn create_backup_set(
    pool: &Pool<Sqlite>,
    set: BackupSet,
    artifacts: Vec<BackupArtifact>,
    actor: &str,
) -> Result<BackupSet, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    sqlx::query(
        "INSERT INTO backup_set (id, scope, app_id, data_epoch, state, manifest_json, created_at, completed_at, verified_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(set.id.as_uuid())
    .bind(set.scope.to_string())
    .bind(set.app_id.map(|a| a.as_uuid()))
    .bind(set.data_epoch)
    .bind(set.state.to_string())
    .bind(&set.manifest_json)
    .bind(set.created_at.as_secs())
    .bind(set.completed_at.map(|t| t.as_secs()))
    .bind(set.verified_at.map(|t| t.as_secs()))
    .execute(&mut *tx)
    .await?;

    for art in &artifacts {
        sqlx::query(
            "INSERT INTO backup_artifact (id, set_id, kind, target, sink_key, sha256, size_bytes, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(art.id.as_uuid())
        .bind(art.set_id.as_uuid())
        .bind(art.kind.to_string())
        .bind(&art.target)
        .bind(&art.sink_key)
        .bind(&art.sha256)
        .bind(art.size_bytes)
        .bind(art.created_at.as_secs())
        .execute(&mut *tx)
        .await?;
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_CREATE,
            target: Some(format!("backup_set:{}", set.id)),
            payload: serde_json::json!({
                "scope": set.scope.to_string(),
                "artifact_count": artifacts.len(),
                "data_epoch": set.data_epoch,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(set)
}

pub(crate) async fn get_backup_set(
    pool: &Pool<Sqlite>,
    id: BackupId,
) -> Result<Option<BackupSet>, AppError> {
    let row = sqlx::query_as::<_, BackupSet>(
        "SELECT id, scope, app_id, data_epoch, state, manifest_json, created_at, completed_at, verified_at \
         FROM backup_set WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub(crate) async fn list_backup_sets(
    pool: &Pool<Sqlite>,
    limit: u32,
) -> Result<Vec<BackupSet>, AppError> {
    let rows = sqlx::query_as::<_, BackupSet>(
        "SELECT id, scope, app_id, data_epoch, state, manifest_json, created_at, completed_at, verified_at \
         FROM backup_set ORDER BY created_at DESC, id DESC LIMIT ?",
    )
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub(crate) async fn list_backup_artifacts(
    pool: &Pool<Sqlite>,
    set_id: BackupId,
) -> Result<Vec<BackupArtifact>, AppError> {
    let rows = sqlx::query_as::<_, BackupArtifact>(
        "SELECT id, set_id, kind, target, sink_key, sha256, size_bytes, created_at \
         FROM backup_artifact WHERE set_id = ? ORDER BY created_at ASC",
    )
    .bind(set_id.as_uuid())
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub(crate) async fn update_backup_set_state(
    pool: &Pool<Sqlite>,
    id: BackupId,
    state: BackupSetState,
    actor: &str,
) -> Result<BackupSet, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let completed_at = if state == BackupSetState::Complete {
        Some(now.as_secs())
    } else {
        None
    };
    let verified_at = if state == BackupSetState::Verified {
        Some(now.as_secs())
    } else {
        None
    };

    let rows = sqlx::query(
        "UPDATE backup_set SET state = ?, \
         completed_at = COALESCE(?, completed_at), \
         verified_at = COALESCE(?, verified_at) \
         WHERE id = ?",
    )
    .bind(state.to_string())
    .bind(completed_at)
    .bind(verified_at)
    .bind(id.as_uuid())
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("backup_set"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_VERIFY,
            target: Some(format!("backup_set:{id}")),
            payload: serde_json::json!({ "state": state.to_string() }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    get_backup_set(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("backup_set vanished after update"))
}

pub(crate) async fn delete_backup_set(
    pool: &Pool<Sqlite>,
    id: BackupId,
    actor: &str,
) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let rows = sqlx::query("DELETE FROM backup_set WHERE id = ?")
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?
        .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("backup_set"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::BACKUP_PRUNE,
            target: Some(format!("backup_set:{id}")),
            payload: serde_json::json!({ "action": "delete" }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(())
}

pub(crate) async fn get_data_epoch(pool: &Pool<Sqlite>) -> Result<i64, AppError> {
    let (epoch,): (i64,) = sqlx::query_as("SELECT epoch FROM data_epoch WHERE id = 1")
        .fetch_one(pool)
        .await?;
    Ok(epoch)
}

pub(crate) async fn increment_data_epoch(pool: &Pool<Sqlite>) -> Result<i64, AppError> {
    let now = Timestamp::now();
    let (epoch,): (i64,) = sqlx::query_as(
        "UPDATE data_epoch SET epoch = epoch + 1, updated_at = ? WHERE id = 1 RETURNING epoch",
    )
    .bind(now.as_secs())
    .fetch_one(pool)
    .await?;
    Ok(epoch)
}
