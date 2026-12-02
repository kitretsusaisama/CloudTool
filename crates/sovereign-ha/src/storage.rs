//! Operation-level replicated persistence primitives for rqlite.
//!
//! This is deliberately NOT an implementation of Sovereign's broad
//! `StoragePort`. Call sites must move one domain operation at a time and
//! preserve the existing SQLite adapter until parity is proven.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{HaError, ParameterizedStatement, transport::RqliteTransport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOnceOutcome {
    Applied,
    AlreadyApplied,
}

pub struct RqliteOperationStore {
    transport: RqliteTransport,
}

impl RqliteOperationStore {
    pub fn from_env() -> Result<Self, HaError> {
        Ok(Self { transport: RqliteTransport::new(crate::RqliteConfig::data_from_env()?)? })
    }

    /// Install the v2 idempotency receipt table during an explicit schema
    /// migration. The v2 table binds each request ID to a deterministic
    /// operation/payload fingerprint, preventing UUID reuse from swallowing
    /// a different business mutation. This method is not called implicitly.
    pub async fn install_receipt_schema(&self) -> Result<(), HaError> {
        let statement = ParameterizedStatement::new(
            "CREATE TABLE IF NOT EXISTS sovereign_request_receipts_v2 (request_id TEXT PRIMARY KEY NOT NULL, operation TEXT NOT NULL, request_sha256 TEXT NOT NULL CHECK(length(request_sha256) = 64), created_at INTEGER NOT NULL)",
            vec![],
        )?;
        self.transport.execute_atomic(&[statement], "install idempotency receipt schema").await?;
        Ok(())
    }

    /// Apply a code-authored business batch exactly once. The receipt insert is
    /// the first statement in the same Raft transaction as the mutation batch.
    /// A repeated ID with a different operation or payload is rejected. IDs
    /// and timestamps are supplied by the application, not by SQLite/rqlite.
    pub async fn apply_once(
        &self,
        request_id: Uuid,
        operation: &str,
        created_at_unix: i64,
        statements: &[ParameterizedStatement],
    ) -> Result<ApplyOnceOutcome, HaError> {
        validate_operation(operation)?;
        if created_at_unix <= 0 || statements.is_empty() || statements.len() > 127 {
            return Err(HaError::Configuration("idempotent mutation requires a positive timestamp and 1..=127 business statements".into()));
        }
        for statement in statements { statement.validate_for_mutation()?; }
        let request_sha256 = fingerprint(operation, statements)?;
        if let Some((existing_operation, existing_sha256)) = self.lookup_receipt(request_id).await? {
            return match_receipt(&existing_operation, &existing_sha256, operation, &request_sha256)?
                .then_some(ApplyOnceOutcome::AlreadyApplied)
                .ok_or_else(|| HaError::OperationRejected("request ID is already bound to a different operation or payload".into()));
        }

        let mut batch = Vec::with_capacity(statements.len() + 1);
        batch.push(ParameterizedStatement::new(
            "INSERT INTO sovereign_request_receipts_v2(request_id, operation, request_sha256, created_at) VALUES(?, ?, ?, ?)",
            vec![json!(request_id.to_string()), json!(operation), json!(request_sha256), json!(created_at_unix)],
        )?);
        batch.extend_from_slice(statements);
        match self.transport.execute_atomic(&batch, "idempotent domain mutation").await {
            Ok(_) => Ok(ApplyOnceOutcome::Applied),
            Err(HaError::OperationRejected(_)) => {
                // A concurrent duplicate request may have won. Verify both
                // operation and payload; a conflicting reuse is not success.
                if let Some((existing_operation, existing_sha256)) = self.lookup_receipt(request_id).await? {
                    if match_receipt(&existing_operation, &existing_sha256, operation, &request_sha256)? {
                        Ok(ApplyOnceOutcome::AlreadyApplied)
                    } else {
                        Err(HaError::OperationRejected("request ID raced with a different operation or payload".into()))
                    }
                } else {
                    Err(HaError::OperationRejected("atomic domain mutation was rejected; no matching receipt exists".into()))
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Resolve an uncertain transaction response without resending the write.
    /// `true` means the exact operation/payload receipt is committed; `false`
    /// means no receipt is visible. Reusing the ID for different work fails.
    pub async fn reconcile_apply_once(
        &self,
        request_id: Uuid,
        operation: &str,
        statements: &[ParameterizedStatement],
    ) -> Result<bool, HaError> {
        validate_operation(operation)?;
        if statements.is_empty() || statements.len() > 127 {
            return Err(HaError::Configuration("reconciliation requires 1..=127 business statements".into()));
        }
        for statement in statements { statement.validate_for_mutation()?; }
        let expected_sha256 = fingerprint(operation, statements)?;
        match self.lookup_receipt(request_id).await? {
            None => Ok(false),
            Some((existing_operation, existing_sha256)) => {
                if match_receipt(&existing_operation, &existing_sha256, operation, &expected_sha256)? {
                    Ok(true)
                } else {
                    Err(HaError::OperationRejected("request ID is committed for a different operation or payload".into()))
                }
            }
        }
    }

    async fn lookup_receipt(&self, request_id: Uuid) -> Result<Option<(String, String)>, HaError> {
        let statement = ParameterizedStatement::new(
            "SELECT operation, request_sha256 FROM sovereign_request_receipts_v2 WHERE request_id = ? LIMIT 1",
            vec![json!(request_id.to_string())],
        )?;
        let response = self.transport.query_strong(&[statement]).await?;
        let Some(row) = first_result_rows(&response)?.first() else { return Ok(None); };
        let operation = row.get("operation").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?.to_owned();
        let request_sha256 = row.get("request_sha256").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?.to_owned();
        if request_sha256.len() != 64 || !request_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(HaError::InvalidResponse);
        }
        Ok(Some((operation, request_sha256)))
    }
}

fn fingerprint(operation: &str, statements: &[ParameterizedStatement]) -> Result<String, HaError> {
    let material = json!({
        "schema": "sovereign-ha-request-fingerprint/1",
        "operation": operation,
        "statements": statements.iter().map(ParameterizedStatement::to_rqlite_json).collect::<Vec<_>>(),
    });
    let encoded = serde_json::to_vec(&material).map_err(|error| HaError::Configuration(format!("request fingerprint serialization failed: {error}")))?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

fn match_receipt(
    existing_operation: &str,
    existing_sha256: &str,
    expected_operation: &str,
    expected_sha256: &str,
) -> Result<bool, HaError> {
    if existing_operation.trim().is_empty() || existing_sha256.len() != 64
        || !existing_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HaError::InvalidResponse);
    }
    Ok(existing_operation == expected_operation && existing_sha256.eq_ignore_ascii_case(expected_sha256))
}

pub(crate) fn first_result_rows(value: &Value) -> Result<&[Value], HaError> {
    let results = value.get("results").and_then(Value::as_array).ok_or(HaError::InvalidResponse)?;
    let first = results.first().ok_or(HaError::InvalidResponse)?;
    first.get("rows").and_then(Value::as_array).map(Vec::as_slice).ok_or(HaError::InvalidResponse)
}

fn validate_operation(value: &str) -> Result<(), HaError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(HaError::Configuration("operation name must be 1..=256 printable bytes".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_fingerprint_binds_operation_and_payload() {
        let first = ParameterizedStatement::new("UPDATE account SET balance = balance - ? WHERE id = ?", vec![json!(10), json!(7)]).unwrap();
        let same = ParameterizedStatement::new("UPDATE account SET balance = balance - ? WHERE id = ?", vec![json!(10), json!(7)]).unwrap();
        let different_amount = ParameterizedStatement::new("UPDATE account SET balance = balance - ? WHERE id = ?", vec![json!(11), json!(7)]).unwrap();
        let first_hash = fingerprint("account.debit", &[first.clone()]).unwrap();
        assert_eq!(first_hash, fingerprint("account.debit", &[same]).unwrap());
        assert_ne!(first_hash, fingerprint("account.debit", &[different_amount]).unwrap());
        assert_ne!(first_hash, fingerprint("account.credit", &[first]).unwrap());
    }

    #[test]
    fn receipt_replay_must_match_both_operation_and_payload() {
        assert!(match_receipt("account.debit", &"a".repeat(64), "account.debit", &"A".repeat(64)).unwrap());
        assert!(!match_receipt("account.debit", &"a".repeat(64), "account.credit", &"a".repeat(64)).unwrap());
        assert!(!match_receipt("account.debit", &"a".repeat(64), "account.debit", &"b".repeat(64)).unwrap());
        assert!(match_receipt("account.debit", "bad", "account.debit", "bad").is_err());
    }
}
