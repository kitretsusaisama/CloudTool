//! Durable generation-bound proxy certificate enrollment and revocation.

use sqlx::{Pool, Row, Sqlite};
use uuid::Uuid;

use sovereign_core::{
    domain::{kind, AuditEvent, ServerId, ServerStatus, Timestamp},
    error::AppError,
    ports::{RemoteProxyPeerCertificateRecord, RemoteProxyPeerCertificateRegistryPort},
};

use crate::{app::append_audit, SqliteState};

fn validate_fingerprint(value: &str) -> Result<(), AppError> {
    if value.len() != 64
        || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(AppError::validation("proxy peer certificate fingerprint must be lowercase SHA-256 hex"));
    }
    Ok(())
}

impl SqliteState {
    /// Enroll one exact proxy client leaf certificate for a Sovereign server
    /// and trust generation. The mutation and audit event commit atomically.
    pub async fn enroll_remote_proxy_peer_certificate(
        &self,
        server_id: ServerId,
        certificate_sha256: &str,
        trust_generation: u64,
        not_before_unix: i64,
        not_after_unix: i64,
        actor: &str,
    ) -> Result<(), AppError> {
        validate_fingerprint(certificate_sha256)?;
        if server_id.is_nil()
            || trust_generation == 0
            || trust_generation > i64::MAX as u64
            || not_before_unix <= 0
            || not_after_unix <= not_before_unix
            || actor.trim().is_empty()
            || actor.len() > 256
            || actor.chars().any(char::is_control)
        {
            return Err(AppError::validation("proxy peer certificate enrollment is invalid"));
        }

        let now = Timestamp::now();
        let mut tx = self.pool().begin().await?;
        let server_status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM server WHERE id=?",
        )
        .bind(server_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(server_status) = server_status else {
            return Err(AppError::not_found("server"));
        };
        if server_status != ServerStatus::Healthy.to_string() {
            return Err(AppError::validation("proxy certificates may only be enrolled for healthy hosts"));
        }

        let inserted = sqlx::query(
            "INSERT INTO remote_proxy_peer_certificate(\
                certificate_sha256,server_id,trust_generation,not_before,not_after,created_at,revoked_at\
             ) VALUES(?,?,?,?,?,?,NULL) ON CONFLICT(certificate_sha256) DO NOTHING",
        )
        .bind(certificate_sha256)
        .bind(server_id.as_uuid())
        .bind(trust_generation as i64)
        .bind(not_before_unix)
        .bind(not_after_unix)
        .bind(now.as_secs())
        .execute(&mut *tx)
        .await?
        .rows_affected() == 1;

        let current = sqlx::query(
            "SELECT server_id,trust_generation,not_before,not_after,revoked_at \
             FROM remote_proxy_peer_certificate WHERE certificate_sha256=?",
        )
        .bind(certificate_sha256)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::internal("proxy peer certificate disappeared after enrollment"))?;
        let stored_server: Uuid = current.try_get("server_id")?;
        let stored_generation: i64 = current.try_get("trust_generation")?;
        let stored_not_before: i64 = current.try_get("not_before")?;
        let stored_not_after: i64 = current.try_get("not_after")?;
        let revoked_at: Option<i64> = current.try_get("revoked_at")?;
        if stored_server != server_id.as_uuid()
            || stored_generation != trust_generation as i64
            || stored_not_before != not_before_unix
            || stored_not_after != not_after_unix
            || revoked_at.is_some()
        {
            return Err(AppError::Conflict("proxy peer certificate enrollment", stored_generation));
        }

        if inserted {
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: actor.to_owned(),
                    kind: kind::PROXY_PEER_CERT_ENROLL,
                    target: Some(format!("proxy-peer-certificate:{certificate_sha256}")),
                    payload: serde_json::json!({
                        "server_id": server_id.to_string(),
                        "certificate_sha256": certificate_sha256,
                        "trust_generation": trust_generation,
                        "not_before_unix": not_before_unix,
                        "not_after_unix": not_after_unix,
                    }),
                    policy_decision: None,
                },
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Revoke an enrolled proxy certificate. Revocation is one-way and
    /// idempotent; the original certificate identity remains immutable.
    pub async fn revoke_remote_proxy_peer_certificate(
        &self,
        certificate_sha256: &str,
        actor: &str,
    ) -> Result<(), AppError> {
        validate_fingerprint(certificate_sha256)?;
        if actor.trim().is_empty() || actor.len() > 256 || actor.chars().any(char::is_control) {
            return Err(AppError::validation("proxy peer certificate revocation actor is invalid"));
        }
        let now = Timestamp::now();
        let mut tx = self.pool().begin().await?;
        let changed = sqlx::query(
            "UPDATE remote_proxy_peer_certificate SET revoked_at=? \
             WHERE certificate_sha256=? AND revoked_at IS NULL AND created_at<=?",
        )
        .bind(now.as_secs())
        .bind(certificate_sha256)
        .bind(now.as_secs())
        .execute(&mut *tx)
        .await?
        .rows_affected() == 1;

        let existing: Option<(Uuid, Option<i64>)> = sqlx::query_as(
            "SELECT server_id,revoked_at FROM remote_proxy_peer_certificate WHERE certificate_sha256=?",
        )
        .bind(certificate_sha256)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((server_id, revoked_at)) = existing else {
            return Err(AppError::not_found("proxy peer certificate"));
        };
        if changed {
            append_audit(
                &mut tx,
                AuditEvent {
                    id: None,
                    ts: now,
                    actor: actor.to_owned(),
                    kind: kind::PROXY_PEER_CERT_REVOKE,
                    target: Some(format!("proxy-peer-certificate:{certificate_sha256}")),
                    payload: serde_json::json!({
                        "server_id": server_id.to_string(),
                        "certificate_sha256": certificate_sha256,
                        "revoked_at_unix": now.as_secs(),
                    }),
                    policy_decision: None,
                },
            )
            .await?;
        } else if revoked_at.is_none() {
            return Err(AppError::Conflict("proxy peer certificate revocation", 0));
        }
        tx.commit().await?;
        Ok(())
    }
}

pub(crate) async fn get(
    pool: &Pool<Sqlite>,
    certificate_sha256: &str,
) -> Result<Option<RemoteProxyPeerCertificateRecord>, AppError> {
    validate_fingerprint(certificate_sha256)?;
    let row = sqlx::query(
        "SELECT peer.server_id,peer.certificate_sha256,peer.trust_generation,peer.not_before,peer.not_after,peer.revoked_at,server.status AS server_status \
         FROM remote_proxy_peer_certificate AS peer JOIN server ON server.id=peer.server_id \
         WHERE peer.certificate_sha256=?",
    )
    .bind(certificate_sha256)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        let server_status: String = row.try_get("server_status")?;
        if server_status != "healthy" {
            return Err(AppError::Unauthenticated("proxy host is not in an activation-eligible state".into()));
        }
        let server_id: Uuid = row.try_get("server_id")?;
        let trust_generation: i64 = row.try_get("trust_generation")?;
        if trust_generation <= 0 {
            return Err(AppError::Storage("stored proxy peer certificate trust generation is invalid".into()));
        }
        Ok(RemoteProxyPeerCertificateRecord {
            server_id: ServerId::from(server_id),
            certificate_sha256: row.try_get("certificate_sha256")?,
            trust_generation: trust_generation as u64,
            not_before_unix: row.try_get("not_before")?,
            not_after_unix: row.try_get("not_after")?,
            revoked_at_unix: row.try_get("revoked_at")?,
        })
    }).transpose()
}

#[async_trait::async_trait]
impl RemoteProxyPeerCertificateRegistryPort for SqliteState {
    async fn get_remote_proxy_peer_certificate(
        &self,
        certificate_sha256: &str,
    ) -> Result<Option<RemoteProxyPeerCertificateRecord>, AppError> {
        get(self.pool(), certificate_sha256).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{NewServer, ServerRole};
    use sovereign_core::ports::{RemoteProxyPeerCertificateRegistryPort, StoragePort};

    async fn state_with_server(name: &str) -> (SqliteState, ServerId) {
        let state = SqliteState::open_in_memory_named(name).await.unwrap();
        let server = state.add_server(NewServer {
            id: None,
            hostname: format!("{name}.internal"),
            role: ServerRole::Agent,
            api_url: "https://127.0.0.1:9443".into(),
            cpu_cores: None,
            mem_mb: None,
            disk_gb: None,
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        }).await.unwrap();
        state.set_server_status(server.id, ServerStatus::Healthy, "test:operator").await.unwrap();
        (state, server.id)
    }

    #[tokio::test]
    async fn enrollment_is_bound_to_server_fingerprint_and_generation() {
        let (state, server_id) = state_with_server("proxy_peer_registry_enroll").await;
        let fingerprint = "a".repeat(64);
        state.enroll_remote_proxy_peer_certificate(server_id, &fingerprint, 7, 100, 500, "test:operator")
            .await.unwrap();
        let record = state.get_remote_proxy_peer_certificate(&fingerprint).await.unwrap().unwrap();
        assert_eq!(record.server_id, server_id);
        assert_eq!(record.trust_generation, 7);
        assert_eq!(record.expected_spiffe_id(), format!("spiffe://sovereign/proxy/{server_id}"));
        assert!(record.validate_for(&fingerprint, 7, 200).is_ok());
        assert!(record.validate_for(&fingerprint, 8, 200).is_err());
        assert!(record.validate_for(&"b".repeat(64), 7, 200).is_err());
    }

    #[tokio::test]
    async fn revoked_certificate_is_retained_but_never_validated() {
        let (state, server_id) = state_with_server("proxy_peer_registry_revoke").await;
        let fingerprint = "b".repeat(64);
        state.enroll_remote_proxy_peer_certificate(server_id, &fingerprint, 3, 100, i64::MAX, "test:operator")
            .await.unwrap();
        state.revoke_remote_proxy_peer_certificate(&fingerprint, "test:operator").await.unwrap();
        state.revoke_remote_proxy_peer_certificate(&fingerprint, "test:operator").await.unwrap();
        let record = state.get_remote_proxy_peer_certificate(&fingerprint).await.unwrap().unwrap();
        assert!(record.revoked_at_unix.is_some());
        assert!(record.validate_for(&fingerprint, 3, Timestamp::now().as_secs()).is_err());
        assert!(state.enroll_remote_proxy_peer_certificate(server_id, &fingerprint, 3, 100, i64::MAX, "test:operator").await.is_err());
    }

    #[tokio::test]
    async fn enrollment_rejects_non_healthy_server_state() {
        let state = SqliteState::open_in_memory_named("proxy_peer_registry_not_healthy").await.unwrap();
        let server = state.add_server(NewServer {
            id: None,
            hostname: "proxy-peer-provisioning.internal".into(),
            role: ServerRole::Agent,
            api_url: "https://127.0.0.1:9443".into(),
            cpu_cores: None,
            mem_mb: None,
            disk_gb: None,
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        }).await.unwrap();
        assert!(state.enroll_remote_proxy_peer_certificate(
            server.id, &"d".repeat(64), 1, 100, 500, "test:operator"
        ).await.is_err());
    }

    #[tokio::test]
    async fn fingerprint_cannot_be_reassigned_to_another_server() {
        let (state, first) = state_with_server("proxy_peer_registry_first").await;
        let second_server = state.add_server(NewServer {
            id: None,
            hostname: "proxy-peer-second.internal".into(),
            role: ServerRole::Agent,
            api_url: "https://127.0.0.1:9443".into(),
            cpu_cores: None,
            mem_mb: None,
            disk_gb: None,
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
        }).await.unwrap();
        state.set_server_status(second_server.id, ServerStatus::Healthy, "test:operator").await.unwrap();
        let fingerprint = "c".repeat(64);
        state.enroll_remote_proxy_peer_certificate(first, &fingerprint, 1, 100, i64::MAX, "test:operator").await.unwrap();
        assert!(state.enroll_remote_proxy_peer_certificate(second_server.id, &fingerprint, 1, 100, i64::MAX, "test:operator").await.is_err());
    }
}
