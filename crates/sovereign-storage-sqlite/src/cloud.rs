use sqlx::{Pool, Sqlite, Transaction};
use sovereign_core::domain::{AuditEvent, CloudCredential};
use sovereign_core::error::AppError;

pub(crate) async fn upsert(pool: &Pool<Sqlite>, cred: CloudCredential) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO cloud_credential (id, provider, account, ciphertext, fingerprint, created_at, rotated_at, created_by) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (provider, account) DO UPDATE SET \
            ciphertext = excluded.ciphertext, \
            fingerprint = excluded.fingerprint, \
            rotated_at = excluded.rotated_at"
    )
    .bind(cred.id)
    .bind(&cred.provider)
    .bind(&cred.account)
    .bind(&cred.ciphertext)
    .bind(&cred.fingerprint)
    .bind(cred.created_at)
    .bind(cred.rotated_at)
    .bind(&cred.created_by)
    .execute(pool)
    .await?;

    Ok(())
}

pub(crate) async fn upsert_audited(
    pool: &Pool<Sqlite>,
    cred: CloudCredential,
    event: AuditEvent,
) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO cloud_credential (id, provider, account, ciphertext, fingerprint, created_at, rotated_at, created_by) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (provider, account) DO UPDATE SET \
            ciphertext = excluded.ciphertext, \
            fingerprint = excluded.fingerprint, \
            rotated_at = excluded.rotated_at"
    )
    .bind(cred.id)
    .bind(&cred.provider)
    .bind(&cred.account)
    .bind(&cred.ciphertext)
    .bind(&cred.fingerprint)
    .bind(cred.created_at)
    .bind(cred.rotated_at)
    .bind(&cred.created_by)
    .execute(&mut *tx)
    .await?;
    crate::app::append_audit(&mut tx, event).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn delete_audited(
    pool: &Pool<Sqlite>,
    provider: &str,
    account: &str,
    event: AuditEvent,
) -> Result<bool, AppError> {
    let mut tx: Transaction<'_, Sqlite> = pool.begin().await?;
    let result = sqlx::query(
        "DELETE FROM cloud_credential WHERE provider = ? AND account = ?"
    )
    .bind(provider)
    .bind(account)
    .execute(&mut *tx)
    .await?;
    let deleted = result.rows_affected() > 0;
    if deleted {
        crate::app::append_audit(&mut tx, event).await?;
    }
    tx.commit().await?;
    Ok(deleted)
}

pub(crate) async fn get(
    pool: &Pool<Sqlite>,
    provider: &str,
    account: &str,
) -> Result<Option<CloudCredential>, AppError> {
    let row = sqlx::query_as::<_, CloudCredential>(
        "SELECT id, provider, account, ciphertext, fingerprint, created_at, rotated_at, created_by \
         FROM cloud_credential WHERE provider = ? AND account = ?"
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

pub(crate) async fn list(pool: &Pool<Sqlite>) -> Result<Vec<CloudCredential>, AppError> {
    let rows = sqlx::query_as::<_, CloudCredential>(
        "SELECT id, provider, account, ciphertext, fingerprint, created_at, rotated_at, created_by \
         FROM cloud_credential ORDER BY provider, account"
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

pub(crate) async fn delete(
    pool: &Pool<Sqlite>,
    provider: &str,
    account: &str,
) -> Result<bool, AppError> {
    let res = sqlx::query(
        "DELETE FROM cloud_credential WHERE provider = ? AND account = ?"
    )
    .bind(provider)
    .bind(account)
    .execute(pool)
    .await?;

    Ok(res.rows_affected() > 0)
}

