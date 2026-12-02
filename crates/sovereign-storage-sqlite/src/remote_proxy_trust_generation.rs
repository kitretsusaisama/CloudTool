//! Durable monotonic CA/CRL trust-generation state.

use sqlx::Row;
use sovereign_core::{
    domain::{kind, AuditEvent, ServerId, Timestamp},
    error::AppError,
    ports::{RemoteProxyTrustGenerationPort, RemoteProxyTrustGenerationRecord},
};

use crate::{app::append_audit, SqliteState};

fn validate_actor(actor: &str) -> Result<(), AppError> {
    if actor.trim().is_empty() || actor.len() > 256 || actor.chars().any(char::is_control) {
        return Err(AppError::validation("remote proxy trust-generation actor is invalid"));
    }
    Ok(())
}

fn validate_record(record: &RemoteProxyTrustGenerationRecord) -> Result<(), AppError> {
    record.validate()
}

async fn load_current(
    pool: &sqlx::Pool<sqlx::Sqlite>,
    server_id: ServerId,
) -> Result<Option<RemoteProxyTrustGenerationRecord>, AppError> {
    if server_id.is_nil() {
        return Err(AppError::validation("remote proxy trust server ID must be non-nil"));
    }
    let row = sqlx::query(
        "SELECT trust_generation,bundle_sha256,activated_at_unix \
         FROM remote_proxy_trust_generation WHERE server_id=?",
    )
    .bind(server_id.as_uuid())
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        let generation: i64 = row.try_get("trust_generation")?;
        if generation <= 0 {
            return Err(AppError::Storage("stored remote proxy trust generation is invalid".into()));
        }
        let record = RemoteProxyTrustGenerationRecord {
            server_id,
            generation: generation as u64,
            bundle_sha256: row.try_get("bundle_sha256")?,
            activated_at_unix: row.try_get("activated_at_unix")?,
        };
        record.validate()?;
        Ok(record)
    }).transpose()
}

impl SqliteState {
    /// Return the durable proxy CA/CRL trust generation.
    pub async fn remote_proxy_trust_generation(
        &self,
        server_id: ServerId,
    ) -> Result<Option<RemoteProxyTrustGenerationRecord>, AppError> {
        load_current(self.pool(), server_id).await
    }
}

#[async_trait::async_trait]
impl RemoteProxyTrustGenerationPort for SqliteState {
    async fn current_remote_proxy_trust_generation(
        &self,
        server_id: ServerId,
    ) -> Result<Option<RemoteProxyTrustGenerationRecord>, AppError> {
        load_current(self.pool(), server_id).await
    }

    async fn initialize_or_confirm_remote_proxy_trust_generation(
        &self,
        record: &RemoteProxyTrustGenerationRecord,
        actor: &str,
    ) -> Result<RemoteProxyTrustGenerationRecord, AppError> {
        validate_record(record)?;
        validate_actor(actor)?;
        let mut tx = self.pool().begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO remote_proxy_trust_generation(\
                server_id,trust_generation,bundle_sha256,activated_at_unix\
             ) VALUES(?,?,?,?) ON CONFLICT(server_id) DO NOTHING",
        )
        .bind(record.server_id.as_uuid())
        .bind(record.generation as i64)
        .bind(&record.bundle_sha256)
        .bind(record.activated_at_unix)
        .execute(&mut *tx)
        .await?
        .rows_affected() == 1;
        let row = sqlx::query(
            "SELECT trust_generation,bundle_sha256,activated_at_unix \
             FROM remote_proxy_trust_generation WHERE server_id=?",
        )
        .bind(record.server_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        let stored = RemoteProxyTrustGenerationRecord {
            server_id: record.server_id,
            generation: row.try_get::<i64, _>("trust_generation")? as u64,
            bundle_sha256: row.try_get("bundle_sha256")?,
            activated_at_unix: row.try_get("activated_at_unix")?,
        };
        stored.validate()?;
        if stored.generation != record.generation || stored.bundle_sha256 != record.bundle_sha256 {
            return Err(AppError::Conflict("remote proxy startup trust generation", stored.generation));
        }
        if inserted {
            let now = Timestamp::now();
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: actor.to_owned(),
                    kind: kind::PROXY_TRUST_BOOTSTRAP,
                    target: Some(format!("remote-proxy-trust-generation:{}", record.server_id)),
                    payload: serde_json::json!({
                        "trust_generation": stored.generation,
                        "bundle_sha256": stored.bundle_sha256,
                        "activated_at_unix": stored.activated_at_unix,
                    }),
                    policy_decision: None,
                },
            ).await?;
        }
        tx.commit().await?;
        Ok(stored)
    }

    async fn advance_remote_proxy_trust_generation(
        &self,
        expected_generation: u64,
        record: &RemoteProxyTrustGenerationRecord,
        actor: &str,
    ) -> Result<RemoteProxyTrustGenerationRecord, AppError> {
        validate_record(record)?;
        validate_actor(actor)?;
        if expected_generation == 0 || expected_generation >= record.generation {
            return Err(AppError::validation("remote proxy trust-generation CAS must advance to a higher generation"));
        }
        let mut tx = self.pool().begin().await?;
        let current = sqlx::query(
            "SELECT trust_generation,bundle_sha256,activated_at_unix \
             FROM remote_proxy_trust_generation WHERE server_id=?",
        )
        .bind(record.server_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(AppError::NotFound("remote proxy trust generation"))?;
        let current_generation: i64 = current.try_get("trust_generation")?;
        let current_digest: String = current.try_get("bundle_sha256")?;
        let current_activated: i64 = current.try_get("activated_at_unix")?;
        if current_generation == record.generation as i64 && current_digest == record.bundle_sha256 {
            let existing = RemoteProxyTrustGenerationRecord {
                server_id: record.server_id,
                generation: current_generation as u64,
                bundle_sha256: current_digest,
                activated_at_unix: current_activated,
            };
            tx.commit().await?;
            return Ok(existing);
        }
        if current_generation != expected_generation as i64 || record.activated_at_unix < current_activated {
            return Err(AppError::Conflict("remote proxy trust-generation CAS", current_generation as u64));
        }
        let changed = sqlx::query(
            "UPDATE remote_proxy_trust_generation \
             SET trust_generation=?,bundle_sha256=?,activated_at_unix=? \
             WHERE server_id=? AND trust_generation=?",
        )
        .bind(record.generation as i64)
        .bind(&record.bundle_sha256)
        .bind(record.activated_at_unix)
        .bind(record.server_id.as_uuid())
        .bind(expected_generation as i64)
        .execute(&mut *tx)
        .await?
        .rows_affected() == 1;
        if !changed {
            return Err(AppError::Conflict("remote proxy trust-generation CAS", current_generation as u64));
        }
        append_audit(
            &mut tx,
            AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: actor.to_owned(),
                kind: kind::PROXY_TRUST_ADVANCE,
                target: Some(format!("remote-proxy-trust-generation:{}", record.server_id)),
                payload: serde_json::json!({
                    "previous_generation": expected_generation,
                    "trust_generation": record.generation,
                    "bundle_sha256": record.bundle_sha256,
                    "activated_at_unix": record.activated_at_unix,
                }),
                policy_decision: None,
            },
        ).await?;
        tx.commit().await?;
        Ok(record.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqliteState;

    fn record(server_id: ServerId, generation: u64, digest_byte: char, activated_at_unix: i64) -> RemoteProxyTrustGenerationRecord {
        RemoteProxyTrustGenerationRecord {
            server_id,
            generation,
            bundle_sha256: digest_byte.to_string().repeat(64),
            activated_at_unix,
        }
    }

    #[tokio::test]
    async fn trust_generation_bootstrap_is_exact_and_advance_is_monotonic() {
        let state = SqliteState::open_in_memory().await.unwrap();
        let server_id = ServerId::generate();
        let other_server_id = ServerId::generate();
        for id in [server_id, other_server_id] {
            sqlx::query("INSERT INTO server(id,hostname,role,api_url,status,last_seen,joined_at) VALUES(?,?,?,?,?,?,?)")
                .bind(id.as_uuid().as_bytes().to_vec())
                .bind(format!("trust-test-{id}"))
                .bind("agent")
                .bind("https://127.0.0.1")
                .bind("healthy")
                .bind(100_i64)
                .bind(100_i64)
                .execute(state.pool()).await.unwrap();
        }
        let first = record(server_id, 4, 'a', 100);
        assert_eq!(state.initialize_or_confirm_remote_proxy_trust_generation(&first, "test:operator").await.unwrap(), first);
        assert_eq!(state.initialize_or_confirm_remote_proxy_trust_generation(&first, "test:operator").await.unwrap(), first);
        assert!(state.initialize_or_confirm_remote_proxy_trust_generation(&record(server_id, 3, 'b', 100), "test:operator").await.is_err());
        let second = record(server_id, 5, 'b', 101);
        assert_eq!(state.advance_remote_proxy_trust_generation(4, &second, "test:operator").await.unwrap(), second);
        assert_eq!(state.advance_remote_proxy_trust_generation(4, &second, "test:operator").await.unwrap(), second);
        assert!(state.advance_remote_proxy_trust_generation(4, &record(server_id, 6, 'c', 102), "test:operator").await.is_err());
        assert_eq!(state.remote_proxy_trust_generation(server_id).await.unwrap().unwrap(), second);
        let independent = record(other_server_id, 2, 'd', 99);
        state.initialize_or_confirm_remote_proxy_trust_generation(&independent, "test:operator").await.unwrap();
        assert_eq!(state.remote_proxy_trust_generation(other_server_id).await.unwrap().unwrap(), independent);
        assert_eq!(state.remote_proxy_trust_generation(server_id).await.unwrap().unwrap(), second);
    }
}
