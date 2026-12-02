//! SSH key registry + join token writers. V1.0.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{
    kind, AuditEvent, NewSshKey, ServerId, SshKey, SshKeyId, Timestamp,
};
use sovereign_core::error::AppError;

use crate::app::append_audit;
use crate::row;

pub(crate) async fn add(pool: &Pool<Sqlite>, key: NewSshKey) -> Result<SshKey, AppError> {
    if key.label.trim().is_empty() {
        return Err(AppError::validation("ssh key label must not be empty"));
    }
    if key.public_key.trim().is_empty() {
        return Err(AppError::validation("ssh key public_key must not be empty"));
    }
    if key.fingerprint.trim().is_empty() {
        return Err(AppError::validation(
            "ssh key fingerprint must not be empty",
        ));
    }
    let id = SshKeyId::generate();
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO ssh_key (id, label, public_key, fingerprint, private_key, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id.as_uuid())
    .bind(&key.label)
    .bind(&key.public_key)
    .bind(&key.fingerprint)
    .bind(&key.private_key)
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await;
    if let Err(e) = result {
        if let sqlx::Error::Database(db) = &e {
            if db.message().contains("UNIQUE") {
                return Err(AppError::validation(format!(
                    "ssh key with label `{}` or that fingerprint already exists",
                    key.label
                )));
            }
        }
        return Err(AppError::from(e));
    }
    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: "system".to_string(),
            kind: kind::SERVER_ADD,
            target: Some(format!("ssh_key:{id}")),
            payload: serde_json::json!({
                "label": key.label,
                "fingerprint": key.fingerprint,
            }),
            policy_decision: None,
        },
    )
    .await?;
    tx.commit().await?;
    row::select_ssh_key_by_fingerprint(pool, &key.fingerprint)
        .await?
        .ok_or_else(|| AppError::internal("ssh key vanished after insert"))
}

pub(crate) async fn touch(
    pool: &Pool<Sqlite>,
    id: SshKeyId,
    at: Timestamp,
) -> Result<(), AppError> {
    let rows = sqlx::query("UPDATE ssh_key SET last_used_at = ? WHERE id = ?")
        .bind(at.as_secs())
        .bind(id.as_uuid())
        .execute(pool)
        .await?
        .rows_affected();
    if rows == 0 {
        return Err(AppError::not_found("ssh_key"));
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn _ensure_link(_id: ServerId) {}
