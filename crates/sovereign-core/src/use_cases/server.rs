//! Server lifecycle use cases (V1.0, F5 of the V1 spec, V1.5 Fleet doc 11).
//!
//! The V0 control plane runs on a single box. The V1 control plane
//! orchestrates apps across many worker boxes (other sovereign
//! instances, bare servers, AWS, Azure, GCP, Hetzner, DigitalOcean,
//! Oracle, Linode). This module owns the use cases that drive the
//! `server` table: enroll, heartbeat, drain, undrain, decommission, remove.

use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::domain::{
    credential_kind, kind, AuditEvent, NewServer, Server, ServerCredential, ServerId, ServerRole,
    ServerStatus, Timestamp,
};
use crate::error::AppError;
use crate::ports::StoragePort;

/// Inputs to `register_server`. The control plane knows the
/// hostname and SSH key fingerprint; the API URL is built from the
/// hostname (`https://<hostname>:8443`). The actor is the operator
/// who issued `sovereign server add` (or `system` for an
/// automated join).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterServerInput {
    pub id: Option<ServerId>,
    pub hostname: String,
    pub role: ServerRole,
    pub cloud_provider: Option<String>,
    pub cloud_region: Option<String>,
    pub cloud_instance_id: Option<String>,
    pub ssh_key_id: Option<String>,
    pub actor: String,
}

/// Register a new server. The row is created in `Provisioning`
/// state; the agent must enrol to flip it to `Healthy`.
#[instrument(skip(store), fields(hostname = %input.hostname))]
pub async fn register_server(
    store: &dyn StoragePort,
    input: RegisterServerInput,
) -> Result<Server, AppError> {
    if input.hostname.trim().is_empty() {
        return Err(AppError::validation("server hostname must not be empty"));
    }
    let api_url = format!("https://{}:8443", input.hostname.trim());
    let new = NewServer {
        id: input.id,
        hostname: input.hostname.trim().to_string(),
        role: input.role,
        api_url,
        cpu_cores: None,
        mem_mb: None,
        disk_gb: None,
        cloud_provider: input.cloud_provider,
        cloud_region: input.cloud_region,
        cloud_instance_id: input.cloud_instance_id,
        ssh_key_id: input.ssh_key_id,
    };
    let server = store.add_server(new).await?;

    // Audit.
    store
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: input.actor.clone(),
            kind: kind::SERVER_ADD,
            target: Some(format!("server:{}", server.id)),
            payload: serde_json::json!({
                "hostname": server.hostname,
                "role": server.role.to_string(),
                "cloud_provider": server.cloud_provider,
            }),
            policy_decision: None,
        })
        .await?;
    Ok(server)
}

/// Mark a server as draining. Deploys in flight are allowed to
/// finish; no new deploys are routed. When the operator is
/// confident, they call `remove_server` to drop the row.
#[instrument(skip(store))]
pub async fn drain_server(
    store: &dyn StoragePort,
    id: ServerId,
    actor: &str,
) -> Result<Server, AppError> {
    let server = store
        .get_server(id)
        .await?
        .ok_or_else(|| AppError::not_found("server"))?;
    let target = match server.status {
        ServerStatus::Healthy | ServerStatus::Unreachable => ServerStatus::Draining,
        ServerStatus::Draining | ServerStatus::Drained => server.status,
        ServerStatus::Removed => return Err(AppError::validation("server already removed")),
        ServerStatus::Provisioning => {
            return Err(AppError::validation(
                "cannot drain a provisioning server; wait for the agent to enrol",
            ));
        }
    };
    store.set_server_status(id, target, actor).await
}

/// Undrain a server: Draining -> Healthy (11.5).
#[instrument(skip(store))]
pub async fn undrain_server(
    store: &dyn StoragePort,
    id: ServerId,
    actor: &str,
) -> Result<Server, AppError> {
    let server = store
        .get_server(id)
        .await?
        .ok_or_else(|| AppError::not_found("server"))?;
    if server.status != ServerStatus::Draining {
        return Err(AppError::validation(format!(
            "cannot undrain server in state `{}`",
            server.status
        )));
    }
    store
        .set_server_status(id, ServerStatus::Healthy, actor)
        .await
}

/// Mark a server as removed. The row stays for audit purposes.
/// Reachable from `Drained` or `Unreachable`. From `Healthy` you
/// must drain first.
#[instrument(skip(store))]
pub async fn remove_server(
    store: &dyn StoragePort,
    id: ServerId,
    actor: &str,
) -> Result<(), AppError> {
    let server = store
        .get_server(id)
        .await?
        .ok_or_else(|| AppError::not_found("server"))?;
    if server.status == ServerStatus::Removed {
        return Ok(());
    }
    store.remove_server(id, actor).await
}

/// Decommission a server (11.5): revoke credentials -> remove server.
#[instrument(skip(store))]
pub async fn decommission_server(
    store: &dyn StoragePort,
    id: ServerId,
    actor: &str,
) -> Result<(), AppError> {
    let server = store
        .get_server(id)
        .await?
        .ok_or_else(|| AppError::not_found("server"))?;
    if server.status != ServerStatus::Drained && server.status != ServerStatus::Unreachable {
        return Err(AppError::validation(
            "cannot remove a server that is not drained or unreachable; drain it first",
        ));
    }
    store.revoke_credentials(id, None).await?;
    store.remove_server(id, actor).await
}

/// Update the heartbeat for a server. Called by the agent on a
/// timer. A missing heartbeat is what flips the row to
/// `Unreachable` in the watcher.
#[instrument(skip(store))]
pub async fn heartbeat(
    store: &dyn StoragePort,
    id: ServerId,
    agent_version: Option<&str>,
) -> Result<(), AppError> {
    store
        .update_server_heartbeat(id, Timestamp::now(), agent_version)
        .await
}

/// Issue a one-time enroll credential for a server (11.1).
/// Returns `(raw_secret, credential)`.
/// The secret itself is returned once and never stored.
#[instrument(skip(store))]
pub async fn issue_enroll_credential(
    store: &dyn StoragePort,
    server_id: ServerId,
    ttl_secs: i64,
) -> Result<(String, ServerCredential), AppError> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use rand::RngCore;

    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let raw_secret = URL_SAFE_NO_PAD.encode(bytes);
    let secret_hash = hash_secret(&raw_secret);

    let now = Timestamp::now();
    let expires = Timestamp(now.0 + ttl_secs);
    let cred = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id,
        kind: credential_kind::ENROLL.to_string(),
        secret_hash,
        created_at: now,
        expires_at: Some(expires),
        consumed_at: None,
        revoked_at: None,
        last_used_at: None,
        agent_version: None,
    };
    store.create_credential(cred.clone()).await?;
    Ok((raw_secret, cred))
}

/// Issue or recover a provisioning enrollment credential from a caller-supplied
/// high-entropy secret. The secret is never stored; only its hash is persisted.
/// Repeating the same request returns the existing active credential instead of
/// revoking it and minting a different token after a job retry.
#[instrument(skip(store, raw_secret))]
pub async fn issue_recoverable_enroll_credential(
    store: &dyn StoragePort,
    server_id: ServerId,
    raw_secret: &str,
    ttl_secs: i64,
) -> Result<(String, ServerCredential), AppError> {
    if raw_secret.len() < 32 || !raw_secret.is_ascii() {
        return Err(AppError::validation("provisioning enrollment secret must be high-entropy ASCII"));
    }
    if ttl_secs <= 0 {
        return Err(AppError::validation("enrollment credential TTL must be positive"));
    }
    let secret_hash = hash_secret(raw_secret);
    let now = Timestamp::now();
    if let Some(existing) = store.get_credential_by_hash(&secret_hash).await? {
        if existing.server_id != server_id || existing.kind != credential_kind::ENROLL {
            return Err(AppError::internal("derived enrollment secret collides with a different credential identity"));
        }
        if existing.consumed_at.is_some() || existing.revoked_at.is_some() {
            return Err(AppError::validation("the recoverable enrollment credential has already been consumed or revoked; create a new server identity to provision again"));
        }
        if existing.expires_at.is_some_and(|expires| expires <= now) {
            return Err(AppError::validation("the recoverable enrollment credential has expired; create a new server identity to provision again"));
        }
        return Ok((raw_secret.to_string(), existing));
    }

    let credential = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id,
        kind: credential_kind::ENROLL.to_string(),
        secret_hash: secret_hash.clone(),
        created_at: now,
        expires_at: Some(Timestamp(now.0 + ttl_secs)),
        consumed_at: None,
        revoked_at: None,
        last_used_at: None,
        agent_version: None,
    };
    match store.create_credential(credential.clone()).await {
        Ok(()) => Ok((raw_secret.to_string(), credential)),
        Err(insert_error) => {
            // A concurrent retry may have inserted the exact same deterministic
            // token between the read and insert. Re-read and adopt only that row.
            match store.get_credential_by_hash(&secret_hash).await? {
                Some(existing)
                    if existing.server_id == server_id
                        && existing.kind == credential_kind::ENROLL
                        && existing.consumed_at.is_none()
                        && existing.revoked_at.is_none()
                        && existing.expires_at.is_none_or(|expires| expires > now) =>
                {
                    Ok((raw_secret.to_string(), existing))
                }
                _ => Err(insert_error),
            }
        }
    }
}

/// Hash a raw secret using SHA-256 hex string.
pub fn hash_secret(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(secret.trim().as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::use_cases::test_store::StubStore;

    #[tokio::test]
    async fn register_server_appends_audit() {
        let store = StubStore::new();
        let r = register_server(
            &store,
            RegisterServerInput {
                id: None,
                hostname: "agent-1.example.com".to_string(),
                role: ServerRole::Agent,
                cloud_provider: Some("hetzner".to_string()),
                cloud_region: Some("fsn1".to_string()),
                cloud_instance_id: Some("12345".to_string()),
                ssh_key_id: Some("key-id".to_string()),
                actor: "alice".to_string(),
            },
        )
        .await
        .unwrap();
        assert_eq!(r.status, ServerStatus::Provisioning);
        let audits = store.audits.lock().unwrap();
        assert_eq!(audits.len(), 1);
        assert!(audits[0].contains("alice"));
    }

    #[tokio::test]
    async fn register_rejects_empty_hostname() {
        let store = StubStore::new();
        let r = register_server(
            &store,
            RegisterServerInput {
                id: None,
                hostname: "  ".to_string(),
                role: ServerRole::Agent,
                cloud_provider: None,
                cloud_region: None,
                cloud_instance_id: None,
                ssh_key_id: None,
                actor: "alice".to_string(),
            },
        )
        .await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn issue_enroll_credential_marks_unique_and_hashes() {
        let store = StubStore::new();
        let (s1, c1) = issue_enroll_credential(&store, ServerId::generate(), 60)
            .await
            .unwrap();
        let (s2, c2) = issue_enroll_credential(&store, ServerId::generate(), 60)
            .await
            .unwrap();
        assert_ne!(s1, s2);
        assert_ne!(c1.secret_hash, c2.secret_hash);
        assert_eq!(c1.secret_hash, hash_secret(&s1));
        assert_eq!(c1.secret_hash.len(), 64);
        assert_eq!(c1.kind, credential_kind::ENROLL);
    }

    #[tokio::test]
    async fn recoverable_enrollment_credential_is_stable_across_retries() {
        let store = StubStore::new();
        let server_id = ServerId::generate();
        let token = "deterministic-provisioning-token-000000000000";
        let (first_token, first) = issue_recoverable_enroll_credential(
            &store, server_id, token, 3600,
        ).await.unwrap();
        let (second_token, second) = issue_recoverable_enroll_credential(
            &store, server_id, token, 3600,
        ).await.unwrap();
        assert_eq!(first_token, second_token);
        assert_eq!(first.id, second.id);
        assert_eq!(first.secret_hash, second.secret_hash);
    }
}
