//! Durable login throttle (B8).
//!
//! The per-IP limiter in the daemon is process-local, so a restart
//! resets it. `login_failure` rows (migration 0028) are the durable
//! ledger: one row per failed password attempt. Lockout is *derived*
//! from the rows rather than stored, so the ledger cannot disagree
//! with a separate lock row; a successful login or an administrative
//! unlock simply deletes the account's rows.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{kind, AuditEvent, LoginThrottleState, Timestamp};
use sovereign_core::error::AppError;

use crate::app::append_audit;

pub(crate) async fn state(
    pool: &Pool<Sqlite>,
    email: &str,
    ip: &str,
    ip_since: Timestamp,
    account_since: Timestamp,
) -> Result<LoginThrottleState, AppError> {
    let (ip_failures,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM login_failure WHERE ip = ? AND ts >= ?")
            .bind(ip)
            .bind(ip_since.as_secs())
            .fetch_one(pool)
            .await?;
    let (account_failures, last): (i64, Option<i64>) =
        sqlx::query_as("SELECT COUNT(*), MAX(ts) FROM login_failure WHERE email = ? AND ts >= ?")
            .bind(email)
            .bind(account_since.as_secs())
            .fetch_one(pool)
            .await?;
    Ok(LoginThrottleState {
        ip_failures: u32::try_from(ip_failures).unwrap_or(u32::MAX),
        account_failures: u32::try_from(account_failures).unwrap_or(u32::MAX),
        last_account_failure: last.map(Timestamp),
    })
}

pub(crate) async fn record(
    pool: &Pool<Sqlite>,
    email: &str,
    ip: &str,
    at: Timestamp,
    since: Timestamp,
) -> Result<u32, AppError> {
    // One transaction so the count the caller uses to decide lockout
    // includes the row that this attempt just wrote.
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO login_failure (email, ip, ts) VALUES (?, ?, ?)")
        .bind(email)
        .bind(ip)
        .bind(at.as_secs())
        .execute(&mut *tx)
        .await?;
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM login_failure WHERE email = ? AND ts >= ?")
            .bind(email)
            .bind(since.as_secs())
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

pub(crate) async fn clear(
    pool: &Pool<Sqlite>,
    email: &str,
    actor: Option<&str>,
) -> Result<u64, AppError> {
    match actor {
        None => {
            let n = sqlx::query("DELETE FROM login_failure WHERE email = ?")
                .bind(email)
                .execute(pool)
                .await?
                .rows_affected();
            Ok(n)
        }
        Some(actor) => {
            // An administrative unlock is a security-relevant event:
            // delete and audit in the same transaction, exactly like
            // disable/enable.
            let mut tx = pool.begin().await?;
            let n = sqlx::query("DELETE FROM login_failure WHERE email = ?")
                .bind(email)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: Timestamp::now(),
                    actor: actor.to_string(),
                    kind: kind::USER_LOGIN,
                    target: Some(format!("email:{email}")),
                    payload: serde_json::json!({
                        "event": "unlock",
                        "cleared_failures": n,
                    }),
                    policy_decision: None,
                },
            )
            .await?;
            tx.commit().await?;
            Ok(n)
        }
    }
}
