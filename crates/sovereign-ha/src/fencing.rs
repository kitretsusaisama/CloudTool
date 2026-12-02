//! Cluster-wide monotonic fencing tokens. Downstream side-effect systems must
//! persist and reject tokens lower than the highest token they have accepted.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{storage::first_result_rows, HaError, ParameterizedStatement, RqliteConfig, transport::RqliteTransport};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FencingToken {
    pub resource: String,
    pub owner: String,
    pub claim_id: String,
    pub token: i64,
    pub expires_at_unix: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FencedEffectContext {
    pub job_id: String,
    pub attempt_id: String,
    pub server_id: String,
    pub step_id: String,
    pub idempotency_key: String,
    pub fence: FencingToken,
}

/// Expiry decisions are conservative: every HA host must be time-synchronized
/// and leases are considered invalid within this safety margin of expiry.
const CLOCK_SKEW_MARGIN_SECONDS: i64 = 3;

pub struct RqliteFencingStore {
    transport: RqliteTransport,
}

impl RqliteFencingStore {
    pub fn from_env() -> Result<Self, HaError> {
        Ok(Self { transport: RqliteTransport::new(RqliteConfig::data_from_env()?)? })
    }

    /// Install once through an explicit HA schema migration.
    pub async fn install_schema(&self) -> Result<(), HaError> {
        let table = ParameterizedStatement::new(
            "CREATE TABLE IF NOT EXISTS sovereign_ha_fence (resource TEXT PRIMARY KEY NOT NULL, owner TEXT NOT NULL, claim_id TEXT NOT NULL UNIQUE, fencing_token INTEGER NOT NULL CHECK(fencing_token > 0), expires_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
            vec![],
        )?;
        let index = ParameterizedStatement::new(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_sovereign_ha_fence_claim_id ON sovereign_ha_fence(claim_id)",
            vec![],
        )?;
        self.transport.execute_atomic(&[table, index], "install fencing schema").await?;
        Ok(())
    }

    /// Claim or replace an expired lease using a single atomic upsert and
    /// RETURNING. The fencing number increases monotonically and is never
    /// deleted, including on release.
    pub async fn claim(
        &self,
        resource: &str,
        owner: &str,
        claim_id: &str,
        lease_seconds: i64,
    ) -> Result<FencingToken, HaError> {
        validate_label(resource, "resource")?;
        validate_label(owner, "owner")?;
        validate_label(claim_id, "claim ID")?;
        if !(5..=3600).contains(&lease_seconds) {
            return Err(HaError::Configuration("fence lease must be between 5 and 3600 seconds".into()));
        }
        let now = now_unix()?;
        let expires = now.checked_add(lease_seconds).ok_or_else(|| HaError::Configuration("lease expiry overflow".into()))?;
        let takeover_cutoff = now.checked_sub(CLOCK_SKEW_MARGIN_SECONDS)
            .ok_or_else(|| HaError::Configuration("lease cutoff overflow".into()))?;
        let statement = ParameterizedStatement::new(
            "INSERT INTO sovereign_ha_fence(resource, owner, claim_id, fencing_token, expires_at, updated_at) VALUES(?, ?, ?, 1, ?, ?) ON CONFLICT(resource) DO UPDATE SET owner=excluded.owner, claim_id=excluded.claim_id, fencing_token=sovereign_ha_fence.fencing_token + 1, expires_at=excluded.expires_at, updated_at=excluded.updated_at WHERE sovereign_ha_fence.expires_at <= ? AND sovereign_ha_fence.claim_id <> excluded.claim_id RETURNING resource, owner, claim_id, fencing_token, expires_at",
            vec![json!(resource), json!(owner), json!(claim_id), json!(expires), json!(now), json!(takeover_cutoff)],
        )?;
        let result = self.transport.execute_atomic(&[statement], "claim distributed fence").await?;
        token_from_returning(&result)?.ok_or_else(|| HaError::OperationRejected("resource is already fenced by an unexpired lease".into()))
    }

    /// Reconcile a request whose claim response was lost. This is a Strong
    /// read and returns a token only when the unique claim ID is present.
    pub async fn reconcile_claim(&self, resource: &str, claim_id: &str) -> Result<Option<FencingToken>, HaError> {
        validate_label(resource, "resource")?;
        validate_label(claim_id, "claim ID")?;
        let statement = ParameterizedStatement::new(
            "SELECT resource, owner, claim_id, fencing_token, expires_at FROM sovereign_ha_fence WHERE resource = ? AND claim_id = ? LIMIT 1",
            vec![json!(resource), json!(claim_id)],
        )?;
        let response = self.transport.query_strong(&[statement]).await?;
        first_result_rows(&response)?.first().map(parse_token).transpose()
    }

    pub async fn renew(&self, token: &FencingToken, lease_seconds: i64) -> Result<FencingToken, HaError> {
        if !(5..=3600).contains(&lease_seconds) {
            return Err(HaError::Configuration("fence lease must be between 5 and 3600 seconds".into()));
        }
        let now = now_unix()?;
        let expires = now.checked_add(lease_seconds).ok_or_else(|| HaError::Configuration("lease expiry overflow".into()))?;
        let still_valid_after = now.checked_add(CLOCK_SKEW_MARGIN_SECONDS)
            .ok_or_else(|| HaError::Configuration("lease validation cutoff overflow".into()))?;
        let statement = ParameterizedStatement::new(
            "UPDATE sovereign_ha_fence SET expires_at=?, updated_at=? WHERE resource=? AND owner=? AND claim_id=? AND fencing_token=? AND expires_at>? RETURNING resource, owner, claim_id, fencing_token, expires_at",
            vec![json!(expires), json!(now), json!(token.resource), json!(token.owner), json!(token.claim_id), json!(token.token), json!(still_valid_after)],
        )?;
        let result = self.transport.execute_atomic(&[statement], "renew distributed fence").await?;
        token_from_returning(&result)?.ok_or_else(|| HaError::OperationRejected("fencing lease expired or token has been superseded".into()))
    }

    pub async fn validate(&self, token: &FencingToken) -> Result<bool, HaError> {
        let now = now_unix()?;
        let valid_after = now.checked_add(CLOCK_SKEW_MARGIN_SECONDS)
            .ok_or_else(|| HaError::Configuration("lease validation cutoff overflow".into()))?;
        let statement = ParameterizedStatement::new(
            "SELECT 1 AS valid FROM sovereign_ha_fence WHERE resource=? AND owner=? AND claim_id=? AND fencing_token=? AND expires_at>? LIMIT 1",
            vec![json!(token.resource), json!(token.owner), json!(token.claim_id), json!(token.token), json!(valid_after)],
        )?;
        let response = self.transport.query_strong(&[statement]).await?;
        Ok(!first_result_rows(&response)?.is_empty())
    }

    /// Expire a lease without deleting its monotonically increasing token.
    pub async fn release(&self, token: &FencingToken) -> Result<bool, HaError> {
        let now = now_unix()?;
        let expires = now.checked_sub(CLOCK_SKEW_MARGIN_SECONDS)
            .ok_or_else(|| HaError::Configuration("lease release cutoff overflow".into()))?;
        let statement = ParameterizedStatement::new(
            "UPDATE sovereign_ha_fence SET expires_at=?, updated_at=? WHERE resource=? AND owner=? AND claim_id=? AND fencing_token=? RETURNING resource",
            vec![json!(expires), json!(now), json!(token.resource), json!(token.owner), json!(token.claim_id), json!(token.token)],
        )?;
        let result = self.transport.execute_atomic(&[statement], "release distributed fence").await?;
        Ok(!first_result_rows(&result)?.is_empty())
    }
}

fn token_from_returning(value: &Value) -> Result<Option<FencingToken>, HaError> {
    first_result_rows(value)?.first().map(parse_token).transpose()
}

fn parse_token(row: &Value) -> Result<FencingToken, HaError> {
    Ok(FencingToken {
        resource: row.get("resource").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?.to_owned(),
        owner: row.get("owner").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?.to_owned(),
        claim_id: row.get("claim_id").and_then(Value::as_str).ok_or(HaError::InvalidResponse)?.to_owned(),
        token: row.get("fencing_token").and_then(Value::as_i64).filter(|value| *value > 0).ok_or(HaError::InvalidResponse)?,
        expires_at_unix: row.get("expires_at").and_then(Value::as_i64).ok_or(HaError::InvalidResponse)?,
    })
}

fn validate_label(value: &str, label: &str) -> Result<(), HaError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(HaError::Configuration(format!("{label} must be 1..=256 printable bytes")));
    }
    Ok(())
}

fn now_unix() -> Result<i64, HaError> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|_| HaError::Configuration("system clock is before Unix epoch".into()))?.as_secs();
    i64::try_from(seconds).map_err(|_| HaError::Configuration("system timestamp overflow".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_safety_margin_is_nonzero_and_bounded() {
        assert!((1..=10).contains(&CLOCK_SKEW_MARGIN_SECONDS));
    }

    #[test]
    fn fencing_context_carries_target_identity_and_idempotency() {
        let context = FencedEffectContext {
            job_id: "job-1".into(),
            attempt_id: "attempt-2".into(),
            server_id: "server-3".into(),
            step_id: "deploy".into(),
            idempotency_key: "deploy:server-3:attempt-2".into(),
            fence: FencingToken { resource: "server-3".into(), owner: "daemon-a".into(), claim_id: "claim-4".into(), token: 8, expires_at_unix: 100 },
        };
        assert_eq!(context.server_id, context.fence.resource);
        assert!(context.fence.token > 0);
        assert!(!context.idempotency_key.is_empty());
    }
}
