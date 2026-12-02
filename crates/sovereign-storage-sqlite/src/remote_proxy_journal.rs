//! Durable, fenced journal for host-side remote proxy operations (P11.28b).
//!
//! The journal stores operation intent and evidence. The rollback snapshot
//! itself remains in the host's private snapshot store; this table pins its
//! opaque UUID and SHA-256 so recovery cannot silently substitute it.

use sha2::{Digest, Sha256};
use sqlx::{Pool, Row, Sqlite};
use uuid::Uuid;

use sovereign_core::{
    domain::Timestamp,
    error::AppError,
    ports::{
        RemoteProxyJournalLease, RemoteProxyJournalPhase, RemoteProxyJournalRecord,
        RemoteProxyReceipt, RemoteProxyReceiptPhase, RemoteProxyTransaction,
    },
};

const MIN_LEASE_SECONDS: u32 = 5;
const MAX_LEASE_SECONDS: u32 = 300;

pub(crate) async fn begin(
    pool: &Pool<Sqlite>,
    transaction: &RemoteProxyTransaction,
) -> Result<RemoteProxyJournalRecord, AppError> {
    transaction.validate()?;
    let request_sha256 = transaction.request_sha256()?;
    let transaction_json = serde_json::to_string(transaction)
        .map_err(|error| AppError::Storage(format!("serialize remote proxy transaction: {error}")))?;
    if transaction_json.len() > 1024 * 1024 {
        return Err(AppError::validation("remote proxy transaction exceeds 1 MiB"));
    }

    let now = Timestamp::now();
    sqlx::query(
        "INSERT INTO remote_proxy_operation(\
            operation_id,server_id,app_id,deployment_id,deployment_fence,engine,host,\
            generation,expected_previous_generation,request_sha256,transaction_json,phase,\
            created_at,updated_at\
         ) VALUES(?,?,?,?,?,?,?,?,?,?,?,'intent',?,?)\
         ON CONFLICT(operation_id) DO NOTHING",
    )
    .bind(transaction.operation_id)
    .bind(transaction.server_id())
    .bind(transaction.app_id())
    .bind(transaction.deployment_id())
    .bind(transaction.deployment_fence)
    .bind(transaction.engine.to_string())
    .bind(transaction.host())
    .bind(transaction.generation as i64)
    .bind(transaction.expected_previous_generation as i64)
    .bind(&request_sha256)
    .bind(&transaction_json)
    .bind(now.as_secs())
    .bind(now.as_secs())
    .execute(pool)
    .await
    .map_err(map_unique_conflict)?;

    let record = get(pool, transaction.operation_id)
        .await?
        .ok_or_else(|| AppError::internal("remote proxy operation disappeared after begin"))?;
    if record.request_sha256 != request_sha256 || record.transaction != *transaction {
        return Err(AppError::Conflict("remote proxy operation identity", record.lease.as_ref().map_or(0, |l| l.fencing_token)));
    }
    Ok(record)
}

pub(crate) async fn claim(
    pool: &Pool<Sqlite>,
    operation_id: Uuid,
    owner_id: Uuid,
    lease_seconds: u32,
) -> Result<RemoteProxyJournalRecord, AppError> {
    if operation_id.is_nil() || owner_id.is_nil() {
        return Err(AppError::validation("remote proxy operation and lease owner IDs must be non-nil"));
    }
    if !(MIN_LEASE_SECONDS..=MAX_LEASE_SECONDS).contains(&lease_seconds) {
        return Err(AppError::validation(format!(
            "remote proxy lease must be between {MIN_LEASE_SECONDS} and {MAX_LEASE_SECONDS} seconds"
        )));
    }

    let now = Timestamp::now();
    let expires_at = now.as_secs().checked_add(i64::from(lease_seconds))
        .ok_or_else(|| AppError::validation("remote proxy lease expiry overflow"))?;
    let mut tx = pool.begin().await?;
    let updated = sqlx::query(
        "UPDATE remote_proxy_operation\
            SET lease_fence = lease_fence + CASE\
                    WHEN lease_owner = ? AND lease_expires_at > ? THEN 0 ELSE 1 END,\
                lease_owner = ?, lease_expires_at = ?,\
                updated_at = CASE WHEN updated_at > ? THEN updated_at ELSE ? END\
          WHERE operation_id = ?\
            AND phase IN ('intent','prepared')\
            AND (lease_owner IS NULL OR lease_expires_at <= ? OR lease_owner = ?)",
    )
    .bind(owner_id.as_bytes().as_slice())
    .bind(now.as_secs())
    .bind(owner_id.as_bytes().as_slice())
    .bind(expires_at)
    .bind(now.as_secs())
    .bind(now.as_secs())
    .bind(operation_id.as_bytes().as_slice())
    .bind(now.as_secs())
    .bind(owner_id.as_bytes().as_slice())
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        let current = load(&mut *tx, operation_id).await?;
        let current_fence = current.as_ref().map_or(0, |record| {
            record.lease.as_ref().map_or(0, |lease| lease.fencing_token)
        });
        return Err(AppError::Conflict("remote proxy operation lease", current_fence));
    }
    let record = load(&mut *tx, operation_id).await?
        .ok_or_else(|| AppError::internal("claimed remote proxy operation disappeared"))?;
    tx.commit().await?;
    Ok(record)
}

pub(crate) async fn persist_prepared(
    pool: &Pool<Sqlite>,
    transaction: &RemoteProxyTransaction,
    receipt: &RemoteProxyReceipt,
    snapshot_id: Uuid,
    snapshot_sha256: &str,
    lease: &RemoteProxyJournalLease,
) -> Result<RemoteProxyJournalRecord, AppError> {
    transaction.validate()?;
    receipt.validate_for(transaction)?;
    validate_lease_for_operation(lease, transaction.operation_id)?;
    if snapshot_id.is_nil() {
        return Err(AppError::validation("remote proxy snapshot ID must be non-nil"));
    }
    validate_sha256(snapshot_sha256, "rollback snapshot")?;
    if snapshot_sha256 != receipt.previous_config_sha256 {
        return Err(AppError::validation(
            "rollback snapshot digest does not match the prepared receipt's previous_config_sha256",
        ));
    }

    let current = get(pool, transaction.operation_id).await?
        .ok_or(AppError::NotFound("remote proxy operation"))?;
    if current.request_sha256 != transaction.request_sha256()? || current.transaction != *transaction {
        return Err(AppError::validation("prepared receipt transaction does not match the journal"));
    }
    if current.phase == RemoteProxyJournalPhase::Prepared
        && current.prepared_receipt.as_ref() == Some(receipt)
        && current.snapshot_id == Some(snapshot_id)
        && current.snapshot_sha256.as_deref() == Some(snapshot_sha256)
    {
        return Ok(current);
    }
    if current.phase != RemoteProxyJournalPhase::Intent {
        return Err(AppError::Conflict("remote proxy operation prepare", current.lease.as_ref().map_or(0, |value| value.fencing_token)));
    }

    let now = Timestamp::now();
    if lease.expires_at <= now {
        return Err(AppError::Conflict("remote proxy operation lease", lease.fencing_token));
    }
    let receipt_json = encode_receipt(receipt)?;
    let receipt_sha256 = sha256(receipt_json.as_bytes());
    let mut tx = pool.begin().await?;
    let updated = sqlx::query(
        "UPDATE remote_proxy_operation\
            SET phase='prepared',prepared_receipt_json=?,latest_receipt_json=?,\
                latest_receipt_sha256=?,snapshot_id=?,snapshot_sha256=?,updated_at=?\
          WHERE operation_id=? AND request_sha256=? AND phase='intent'\
            AND lease_owner=? AND lease_fence=? AND lease_expires_at>?",
    )
    .bind(&receipt_json)
    .bind(&receipt_json)
    .bind(receipt_sha256)
    .bind(snapshot_id.as_bytes().as_slice())
    .bind(snapshot_sha256)
    .bind(now.as_secs())
    .bind(transaction.operation_id.as_bytes().as_slice())
    .bind(transaction.request_sha256()?)
    .bind(lease.owner_id.as_bytes().as_slice())
    .bind(lease.fencing_token)
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Conflict("remote proxy operation prepare", lease.fencing_token));
    }
    let record = load(&mut *tx, transaction.operation_id).await?
        .ok_or_else(|| AppError::internal("prepared remote proxy operation disappeared"))?;
    tx.commit().await?;
    Ok(record)
}

pub(crate) async fn finish(
    pool: &Pool<Sqlite>,
    transaction: &RemoteProxyTransaction,
    receipt: &RemoteProxyReceipt,
    lease: &RemoteProxyJournalLease,
) -> Result<RemoteProxyJournalRecord, AppError> {
    transaction.validate()?;
    validate_lease_for_operation(lease, transaction.operation_id)?;
    let current = get(pool, transaction.operation_id)
        .await?
        .ok_or(AppError::NotFound("remote proxy operation"))?;
    if current.request_sha256 != transaction.request_sha256()? || current.transaction != *transaction {
        return Err(AppError::validation("remote proxy completion transaction does not match the journal"));
    }
    if matches!(current.phase, RemoteProxyJournalPhase::Committed | RemoteProxyJournalPhase::Restored | RemoteProxyJournalPhase::NeedsOperator)
        && current.latest_receipt.as_ref() == Some(receipt)
    {
        return Ok(current);
    }
    let prepared = current.prepared_receipt.as_ref()
        .ok_or_else(|| AppError::InvalidTransition("remote proxy operation", "intent".into(), "terminal".into()))?;
    receipt.validate_transition_from_prepared(transaction, prepared)?;
    let next_phase = match receipt.phase {
        RemoteProxyReceiptPhase::Committed => "committed",
        RemoteProxyReceiptPhase::Restored => "restored",
        RemoteProxyReceiptPhase::NeedsOperator => "needs_operator",
        RemoteProxyReceiptPhase::Prepared => {
            return Err(AppError::validation("prepared receipt cannot finish a remote proxy operation"));
        }
    };

    let now = Timestamp::now();
    if lease.expires_at <= now {
        return Err(AppError::Conflict("remote proxy operation lease", lease.fencing_token));
    }
    let receipt_json = encode_receipt(receipt)?;
    let receipt_sha256 = sha256(receipt_json.as_bytes());
    let mut tx = pool.begin().await?;
    let updated = sqlx::query(
        "UPDATE remote_proxy_operation\
            SET phase=?,latest_receipt_json=?,latest_receipt_sha256=?,\
                lease_owner=NULL,lease_expires_at=NULL,updated_at=?\
          WHERE operation_id=? AND request_sha256=? AND phase='prepared'\
            AND lease_owner=? AND lease_fence=? AND lease_expires_at>?",
    )
    .bind(next_phase)
    .bind(&receipt_json)
    .bind(receipt_sha256)
    .bind(now.as_secs())
    .bind(transaction.operation_id.as_bytes().as_slice())
    .bind(transaction.request_sha256()?)
    .bind(lease.owner_id.as_bytes().as_slice())
    .bind(lease.fencing_token)
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Conflict("remote proxy operation completion", lease.fencing_token));
    }
    let record = load(&mut *tx, transaction.operation_id).await?
        .ok_or_else(|| AppError::internal("finished remote proxy operation disappeared"))?;
    tx.commit().await?;
    Ok(record)
}

pub(crate) async fn get(
    pool: &Pool<Sqlite>,
    operation_id: Uuid,
) -> Result<Option<RemoteProxyJournalRecord>, AppError> {
    let mut tx = pool.begin().await?;
    let record = load(&mut *tx, operation_id).await?;
    tx.commit().await?;
    Ok(record)
}

pub(crate) async fn list_recoverable(
    pool: &Pool<Sqlite>,
    limit: u32,
) -> Result<Vec<RemoteProxyJournalRecord>, AppError> {
    let limit = limit.clamp(1, 500) as i64;
    let ids: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT operation_id FROM remote_proxy_operation\
          WHERE phase IN ('intent','prepared')\
          ORDER BY updated_at ASC,operation_id ASC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut records = Vec::with_capacity(ids.len());
    for bytes in ids {
        let operation_id = Uuid::from_slice(&bytes)
            .map_err(|error| AppError::Storage(format!("invalid remote proxy operation UUID: {error}")))?;
        if let Some(record) = get(pool, operation_id).await? {
            records.push(record);
        }
    }
    Ok(records)
}

async fn load<'e, E>(
    executor: E,
    operation_id: Uuid,
) -> Result<Option<RemoteProxyJournalRecord>, AppError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query(
        "SELECT server_id,app_id,deployment_id,deployment_fence,engine,host,\
                generation,expected_previous_generation,transaction_json,request_sha256,phase,\
                prepared_receipt_json,latest_receipt_json,latest_receipt_sha256,\
                snapshot_id,snapshot_sha256,lease_owner,lease_fence,lease_expires_at,created_at,updated_at\
           FROM remote_proxy_operation WHERE operation_id=?",
    )
    .bind(operation_id.as_bytes().as_slice())
    .fetch_optional(executor)
    .await?;
    let Some(row) = row else { return Ok(None) };

    let transaction_json: String = row.try_get("transaction_json")?;
    let transaction: RemoteProxyTransaction = serde_json::from_str(&transaction_json)
        .map_err(|error| AppError::Storage(format!("stored remote proxy transaction is corrupt: {error}")))?;
    transaction.validate().map_err(|error| AppError::Storage(format!("stored remote proxy transaction failed validation: {error}")))?;
    let request_sha256: String = row.try_get("request_sha256")?;
    if transaction.operation_id != operation_id || transaction.request_sha256()? != request_sha256 {
        return Err(AppError::Storage("stored remote proxy transaction identity/digest mismatch".into()));
    }
    let stored_server = Uuid::from_slice(&row.try_get::<Vec<u8>, _>("server_id")?)
        .map_err(|error| AppError::Storage(format!("invalid stored server UUID: {error}")))?;
    let stored_app = Uuid::from_slice(&row.try_get::<Vec<u8>, _>("app_id")?)
        .map_err(|error| AppError::Storage(format!("invalid stored app UUID: {error}")))?;
    let stored_deployment = Uuid::from_slice(&row.try_get::<Vec<u8>, _>("deployment_id")?)
        .map_err(|error| AppError::Storage(format!("invalid stored deployment UUID: {error}")))?;
    let stored_deployment_fence: i64 = row.try_get("deployment_fence")?;
    let stored_engine: String = row.try_get("engine")?;
    let stored_host: String = row.try_get("host")?;
    let stored_generation: i64 = row.try_get("generation")?;
    let stored_previous_generation: i64 = row.try_get("expected_previous_generation")?;
    if stored_server != transaction.server_id().as_uuid()
        || stored_app != transaction.app_id().as_uuid()
        || stored_deployment != transaction.deployment_id().as_uuid()
        || stored_deployment_fence != transaction.deployment_fence
        || stored_engine != transaction.engine.to_string()
        || stored_host != transaction.host()
        || stored_generation != transaction.generation as i64
        || stored_previous_generation != transaction.expected_previous_generation as i64
    {
        return Err(AppError::Storage("remote proxy journal columns differ from the immutable transaction payload".into()));
    }

    let phase = parse_phase(row.try_get::<String, _>("phase")?.as_str())?;
    let prepared_receipt = decode_receipt(row.try_get::<Option<String>, _>("prepared_receipt_json")?)?;
    let latest_receipt_json: Option<String> = row.try_get("latest_receipt_json")?;
    let latest_receipt_sha256: Option<String> = row.try_get("latest_receipt_sha256")?;
    if let Some(json) = latest_receipt_json.as_deref() {
        if latest_receipt_sha256.as_deref() != Some(sha256(json.as_bytes()).as_str()) {
            return Err(AppError::Storage("stored remote proxy receipt digest mismatch".into()));
        }
    } else if latest_receipt_sha256.is_some() {
        return Err(AppError::Storage("remote proxy receipt digest exists without receipt JSON".into()));
    }
    let latest_receipt = decode_receipt(latest_receipt_json)?;
    let snapshot_id = row.try_get::<Option<Vec<u8>>, _>("snapshot_id")?
        .map(|bytes| Uuid::from_slice(&bytes).map_err(|error| AppError::Storage(format!("invalid snapshot UUID: {error}"))))
        .transpose()?;
    let snapshot_sha256: Option<String> = row.try_get("snapshot_sha256")?;

    match phase {
        RemoteProxyJournalPhase::Intent => {
            if prepared_receipt.is_some() || latest_receipt.is_some() || snapshot_id.is_some() || snapshot_sha256.is_some() {
                return Err(AppError::Storage("intent journal row contains prepared state".into()));
            }
        }
        RemoteProxyJournalPhase::Prepared => {
            let prepared = prepared_receipt.as_ref().ok_or_else(|| AppError::Storage("prepared journal row lacks prepared receipt".into()))?;
            let latest = latest_receipt.as_ref().ok_or_else(|| AppError::Storage("prepared journal row lacks latest receipt".into()))?;
            prepared.validate_for(&transaction).map_err(|error| AppError::Storage(format!("stored prepared receipt is invalid: {error}")))?;
            if latest != prepared || snapshot_id.is_none() || snapshot_sha256.as_deref() != Some(prepared.previous_config_sha256.as_str()) {
                return Err(AppError::Storage("prepared journal row does not preserve its prepared snapshot".into()));
            }
        }
        RemoteProxyJournalPhase::Committed | RemoteProxyJournalPhase::Restored | RemoteProxyJournalPhase::NeedsOperator => {
            let prepared = prepared_receipt.as_ref().ok_or_else(|| AppError::Storage("terminal journal row lacks prepared receipt".into()))?;
            let latest = latest_receipt.as_ref().ok_or_else(|| AppError::Storage("terminal journal row lacks terminal receipt".into()))?;
            latest.validate_transition_from_prepared(&transaction, prepared)
                .map_err(|error| AppError::Storage(format!("stored terminal receipt is invalid: {error}")))?;
            if matches!(phase, RemoteProxyJournalPhase::Committed) && latest.phase != RemoteProxyReceiptPhase::Committed
                || matches!(phase, RemoteProxyJournalPhase::Restored) && latest.phase != RemoteProxyReceiptPhase::Restored
                || matches!(phase, RemoteProxyJournalPhase::NeedsOperator) && latest.phase != RemoteProxyReceiptPhase::NeedsOperator
            {
                return Err(AppError::Storage("journal phase/receipt phase mismatch".into()));
            }
            if snapshot_id.is_none() || snapshot_sha256.as_deref() != Some(prepared.previous_config_sha256.as_str()) {
                return Err(AppError::Storage("terminal journal row does not preserve its prepared snapshot".into()));
            }
        }
    }

    let lease_owner = row.try_get::<Option<Vec<u8>>, _>("lease_owner")?
        .map(|bytes| Uuid::from_slice(&bytes).map_err(|error| AppError::Storage(format!("invalid lease owner UUID: {error}"))))
        .transpose()?;
    let lease_expires_at: Option<i64> = row.try_get("lease_expires_at")?;
    let lease_fence: i64 = row.try_get("lease_fence")?;
    let lease = match (lease_owner, lease_expires_at) {
        (Some(owner_id), Some(expires_at)) if !owner_id.is_nil() && lease_fence >= 1 && expires_at > 0 => Some(RemoteProxyJournalLease {
            operation_id,
            owner_id,
            fencing_token: lease_fence,
            expires_at: Timestamp(expires_at),
        }),
        (None, None) => None,
        _ => return Err(AppError::Storage("stored remote proxy lease is incomplete".into())),
    };

    Ok(Some(RemoteProxyJournalRecord {
        transaction,
        request_sha256,
        phase,
        prepared_receipt,
        latest_receipt,
        snapshot_id,
        snapshot_sha256,
        lease,
        created_at: Timestamp(row.try_get("created_at")?),
        updated_at: Timestamp(row.try_get("updated_at")?),
    }))
}

fn encode_receipt(receipt: &RemoteProxyReceipt) -> Result<String, AppError> {
    let json = serde_json::to_string(receipt)
        .map_err(|error| AppError::Storage(format!("serialize remote proxy receipt: {error}")))?;
    if json.len() > 256 * 1024 {
        return Err(AppError::validation("remote proxy receipt exceeds 256 KiB"));
    }
    Ok(json)
}

fn decode_receipt(value: Option<String>) -> Result<Option<RemoteProxyReceipt>, AppError> {
    value.map(|json| serde_json::from_str(&json)
        .map_err(|error| AppError::Storage(format!("stored remote proxy receipt is corrupt: {error}"))))
        .transpose()
}

fn parse_phase(value: &str) -> Result<RemoteProxyJournalPhase, AppError> {
    match value {
        "intent" => Ok(RemoteProxyJournalPhase::Intent),
        "prepared" => Ok(RemoteProxyJournalPhase::Prepared),
        "committed" => Ok(RemoteProxyJournalPhase::Committed),
        "restored" => Ok(RemoteProxyJournalPhase::Restored),
        "needs_operator" => Ok(RemoteProxyJournalPhase::NeedsOperator),
        _ => Err(AppError::Storage(format!("unknown remote proxy journal phase `{value}`"))),
    }
}

fn validate_lease_for_operation(lease: &RemoteProxyJournalLease, operation_id: Uuid) -> Result<(), AppError> {
    if lease.operation_id != operation_id || lease.owner_id.is_nil() || lease.fencing_token < 1 {
        return Err(AppError::validation("remote proxy journal lease identity or fence is invalid"));
    }
    Ok(())
}

fn validate_sha256(value: &str, label: &str) -> Result<(), AppError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(AppError::validation(format!("{label} digest must be lowercase SHA-256 hex")));
    }
    Ok(())
}

fn sha256(value: &[u8]) -> String {
    hex::encode(Sha256::digest(value))
}

fn map_unique_conflict(error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(ref database_error) = error {
        if database_error.message().contains("UNIQUE") {
            return AppError::Conflict("remote proxy hostname operation", 0);
        }
    }
    AppError::from(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The schema-level tests are run by scripts/verify-runtime-p11-28b.py,
    // which executes migration 0054 with Python's SQLite engine. These tests
    // guard the lease bounds without requiring a proxy daemon.
    #[test]
    fn lease_window_is_bounded() {
        assert!(MIN_LEASE_SECONDS < MAX_LEASE_SECONDS);
        assert_eq!(MIN_LEASE_SECONDS, 5);
        assert_eq!(MAX_LEASE_SECONDS, 300);
    }

    #[test]
    fn phase_parser_rejects_unknown_state() {
        assert!(parse_phase("mystery").is_err());
        assert_eq!(parse_phase("intent").unwrap(), RemoteProxyJournalPhase::Intent);
    }

    #[test]
    fn snapshot_digest_requires_lowercase_sha256() {
        assert!(validate_sha256(&"a".repeat(64), "snapshot").is_ok());
        assert!(validate_sha256(&"A".repeat(64), "snapshot").is_err());
        assert!(validate_sha256(&"z".repeat(64), "snapshot").is_err());
    }
}
