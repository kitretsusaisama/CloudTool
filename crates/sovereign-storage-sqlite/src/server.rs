// Server writers: `add`, `set_status`, `touch`, `remove`.

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::hosting::{ProxyEngine, TlsMode};
use sovereign_core::domain::{
    kind, AuditEvent, NewServer, Server, ServerCredential, ServerId, ServerStatus, Timestamp,
};
use sovereign_core::error::AppError;

use crate::app::append_audit;
use crate::row;

pub(crate) async fn add(pool: &Pool<Sqlite>, new: NewServer) -> Result<Server, AppError> {
    if new.hostname.trim().is_empty() {
        return Err(AppError::validation("server hostname must not be empty"));
    }
    if new.api_url.trim().is_empty() {
        return Err(AppError::validation("server api_url must not be empty"));
    }

    let id = new.id.unwrap_or_else(ServerId::generate);
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    let result = sqlx::query(
        "INSERT INTO server (id, hostname, role, api_url, status, last_seen, \
         cpu_cores, mem_mb, disk_gb, joined_at, cloud_provider, cloud_region, \
         cloud_instance_id, ssh_key_id) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.as_uuid())
    .bind(&new.hostname)
    .bind(new.role.to_string())
    .bind(&new.api_url)
    .bind(ServerStatus::Provisioning.to_string())
    .bind(now.as_secs())
    .bind(new.cpu_cores)
    .bind(new.mem_mb)
    .bind(new.disk_gb)
    .bind(now.as_secs())
    .bind(new.cloud_provider.as_deref())
    .bind(new.cloud_region.as_deref())
    .bind(new.cloud_instance_id.as_deref())
    .bind(new.ssh_key_id.as_deref())
    .execute(&mut *tx)
    .await;

    if let Err(e) = result {
        if let sqlx::Error::Database(db) = &e {
            if db.message().contains("UNIQUE") {
                return Err(AppError::validation(format!(
                    "server hostname `{}` already exists",
                    new.hostname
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
            target: Some(format!("server:{id}")),
            payload: serde_json::json!({
                "hostname": new.hostname,
                "role": new.role.to_string(),
                "api_url": new.api_url,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_server_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("server vanished after insert"))
}

pub(crate) async fn set_status(
    pool: &Pool<Sqlite>,
    id: ServerId,
    status: ServerStatus,
    actor: &str,
) -> Result<Server, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let rows = sqlx::query("UPDATE server SET status = ?, last_seen = ? WHERE id = ?")
        .bind(status.to_string())
        .bind(now.as_secs())
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?
        .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("server"));
    }

    let audit_kind = if status == ServerStatus::Removed {
        kind::SERVER_REMOVE
    } else {
        kind::SERVER_DRAIN
    };

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: audit_kind,
            target: Some(format!("server:{id}")),
            payload: serde_json::json!({ "status": status.to_string() }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_server_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("server vanished after set_status"))
}

/// The explicit proxy-engine / TLS-ownership change for one server
/// (V0.6 hosting blueprint §9 migration rules). This is a deliberate,
/// operator-visible decision — never something daemon startup performs
/// implicitly. The rules encoded here are the ones the migration
/// workflow builds on:
///
///   * the server must exist and still be in the fleet;
///   * `caddy_native` TLS can only be asked of a Caddy listener;
///   * the change is idempotent — applying the pair that is already
///     current touches nothing (state AND audit), so fleet fan-out
///     retries stay safe;
///   * a real change is audited with from/to so any drift report can
///     show exactly when the swap happened.
pub(crate) async fn set_hosting_mode(
    pool: &Pool<Sqlite>,
    id: ServerId,
    engine: ProxyEngine,
    tls_mode: TlsMode,
    actor: &str,
) -> Result<Server, AppError> {
    let current = row::select_server_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("server"))?;

    if current.status == ServerStatus::Removed {
        return Err(AppError::validation(
            "cannot change the hosting mode of a removed server",
        ));
    }

    if !tls_mode.is_compatible_with(engine) {
        return Err(AppError::validation(format!(
            "TLS mode `{tls_mode}` is only selectable on a Caddy listener; \
             a `{engine}` server must use Sovereign-managed certificates \
             (`sovereign_acme`)"
        )));
    }

    if current.proxy_engine == engine && current.tls_mode == tls_mode {
        return Ok(current);
    }

    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let rows =
        sqlx::query("UPDATE server SET proxy_engine = ?, tls_mode = ?, last_seen = ? WHERE id = ?")
            .bind(engine.to_string())
            .bind(tls_mode.to_string())
            .bind(now.as_secs())
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await?
            .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("server"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::HOSTING_MODE_SET,
            target: Some(format!("server:{id}")),
            payload: serde_json::json!({
                "engine": {
                    "from": current.proxy_engine.to_string(),
                    "to": engine.to_string(),
                },
                "tls_mode": {
                    "from": current.tls_mode.to_string(),
                    "to": tls_mode.to_string(),
                },
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_server_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("server vanished after set_hosting_mode"))
}

pub(crate) async fn touch(
    pool: &Pool<Sqlite>,
    id: ServerId,
    at: Timestamp,
) -> Result<(), AppError> {
    let rows = sqlx::query("UPDATE server SET last_seen = ? WHERE id = ?")
        .bind(at.as_secs())
        .bind(id.as_uuid())
        .execute(pool)
        .await?
        .rows_affected();
    if rows == 0 {
        return Err(AppError::not_found("server"));
    }
    Ok(())
}

pub(crate) async fn remove(pool: &Pool<Sqlite>, id: ServerId, actor: &str) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let rows = sqlx::query("DELETE FROM server WHERE id = ?")
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?
        .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("server"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::SERVER_REMOVE,
            target: Some(format!("server:{id}")),
            payload: serde_json::json!({}),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Update last_heartbeat_at + agent_version for a server.
/// Called by the agent every 10-30 seconds.
/// Also writes status transition Provisioning | Unreachable -> Healthy (11.3).
pub(crate) async fn heartbeat(
    pool: &Pool<Sqlite>,
    id: ServerId,
    at: Timestamp,
    agent_version: Option<&str>,
) -> Result<(), AppError> {
    heartbeat_with_protocol(pool, id, at, agent_version, None).await
}

pub(crate) async fn heartbeat_with_protocol(
    pool: &Pool<Sqlite>,
    id: ServerId,
    at: Timestamp,
    agent_version: Option<&str>,
    protocol_version: Option<u32>,
) -> Result<(), AppError> {
    let rows = sqlx::query(
        "UPDATE server \
         SET last_heartbeat_at = ?, \
             agent_version = COALESCE(?, agent_version), \
             protocol_version = COALESCE(?, protocol_version), \
             last_seen = ?, \
             status = CASE \
                 WHEN status IN ('provisioning', 'unreachable') THEN 'healthy' \
                 ELSE status \
             END \
         WHERE id = ?",
    )
    .bind(at.as_secs())
    .bind(agent_version)
    .bind(protocol_version.map(i64::from))
    .bind(at.as_secs())
    .bind(id.as_uuid())
    .execute(pool)
    .await?
    .rows_affected();

    if rows == 0 {
        return Err(AppError::not_found("server"));
    }
    Ok(())
}

pub(crate) async fn create_credential(
    pool: &Pool<Sqlite>,
    cred: ServerCredential,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO server_credential (id, server_id, kind, secret_hash, created_at, expires_at, consumed_at, revoked_at, last_used_at, agent_version) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(cred.id)
    .bind(cred.server_id.as_uuid())
    .bind(&cred.kind)
    .bind(&cred.secret_hash)
    .bind(cred.created_at.as_secs())
    .bind(cred.expires_at.map(|t| t.as_secs()))
    .bind(cred.consumed_at.map(|t| t.as_secs()))
    .bind(cred.revoked_at.map(|t| t.as_secs()))
    .bind(cred.last_used_at.map(|t| t.as_secs()))
    .bind(cred.agent_version.as_deref())
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn get_credential_by_hash(
    pool: &Pool<Sqlite>,
    secret_hash: &str,
) -> Result<Option<ServerCredential>, AppError> {
    row::select_credential_by_hash(pool, secret_hash).await
}

pub(crate) async fn consume_enroll_credential(
    pool: &Pool<Sqlite>,
    secret_hash: &str,
    at: Timestamp,
) -> Result<Option<ServerCredential>, AppError> {
    let mut tx = pool.begin().await?;
    let rows = sqlx::query(
        "UPDATE server_credential \
         SET consumed_at = ? \
         WHERE secret_hash = ? \
           AND kind = 'enroll' \
           AND consumed_at IS NULL \
           AND revoked_at IS NULL \
           AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(at.as_secs())
    .bind(secret_hash)
    .bind(at.as_secs())
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows == 0 {
        return Ok(None);
    }

    let cred = sqlx::query_as::<_, ServerCredential>(
        "SELECT id, server_id, kind, secret_hash, created_at, expires_at, consumed_at, revoked_at, last_used_at, agent_version \
         FROM server_credential WHERE secret_hash = ?",
    )
    .bind(secret_hash)
    .fetch_optional(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(cred)
}


/// Atomically consumes an enrollment credential, rotates active agent credentials,
/// creates the replacement bearer credential, and transitions the server to Healthy.
/// No one-time token is lost on an intermediate storage failure.
pub(crate) async fn exchange_enroll_credential(
    pool: &Pool<Sqlite>,
    secret_hash: &str,
    agent_credential: ServerCredential,
    at: Timestamp,
    protocol_version: u32,
) -> Result<Option<ServerId>, AppError> {
    use sqlx::Row;

    if agent_credential.kind != sovereign_core::domain::credential_kind::AGENT
        || agent_credential.expires_at.is_some()
        || agent_credential.consumed_at.is_some()
        || agent_credential.revoked_at.is_some()
        || agent_credential.secret_hash.len() != 64
        || protocol_version == 0
    {
        return Err(AppError::validation("invalid agent credential exchange payload"));
    }

    let mut tx = pool.begin().await?;
    let consumed = sqlx::query(
        "UPDATE server_credential SET consumed_at = ? \
         WHERE secret_hash = ? AND kind = 'enroll' \
           AND consumed_at IS NULL AND revoked_at IS NULL \
           AND (expires_at IS NULL OR expires_at > ?) \
           AND EXISTS (SELECT 1 FROM server s \
                       WHERE s.id = server_credential.server_id \
                         AND s.status NOT IN ('draining','drained','removed') AND s.role IN ('agent','canary'))",
    )
    .bind(at.as_secs())
    .bind(secret_hash)
    .bind(at.as_secs())
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if consumed != 1 {
        tx.rollback().await?;
        return Ok(None);
    }

    let row = sqlx::query("SELECT server_id FROM server_credential WHERE secret_hash = ?")
        .bind(secret_hash)
        .fetch_one(&mut *tx)
        .await?;
    let server_uuid: uuid::Uuid = row.try_get("server_id")?;
    let server_id = ServerId::from(server_uuid);
    if agent_credential.server_id != server_id {
        return Err(AppError::validation("agent credential server does not match enroll credential"));
    }

    // Credential rotation and enrollment consumption commit together. A failed
    // insert rolls back both and permits a safe retry with the same enroll token.
    sqlx::query(
        "UPDATE server_credential SET revoked_at = ? \
         WHERE server_id = ? AND kind = 'agent' AND revoked_at IS NULL",
    )
    .bind(at.as_secs())
    .bind(server_id.as_uuid())
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO server_credential (id, server_id, kind, secret_hash, created_at, expires_at, consumed_at, revoked_at, last_used_at, agent_version) \
         VALUES (?, ?, 'agent', ?, ?, NULL, NULL, NULL, ?, ?)",
    )
    .bind(agent_credential.id)
    .bind(server_id.as_uuid())
    .bind(&agent_credential.secret_hash)
    .bind(agent_credential.created_at.as_secs())
    .bind(agent_credential.last_used_at.map(|t| t.as_secs()))
    .bind(agent_credential.agent_version.as_deref())
    .execute(&mut *tx)
    .await?;

    let updated = sqlx::query(
        "UPDATE server SET \
           status = CASE WHEN status IN ('provisioning','unreachable') THEN 'healthy' ELSE status END, \
           agent_version = COALESCE(?, agent_version), \
           protocol_version = ?, last_seen = ? \
         WHERE id = ? AND status NOT IN ('draining','drained','removed') AND role IN ('agent','canary')",
    )
    .bind(agent_credential.agent_version.as_deref())
    .bind(protocol_version as i64)
    .bind(at.as_secs())
    .bind(server_id.as_uuid())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(AppError::validation("server is no longer eligible for enrollment"));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: at,
            actor: "agent_enroll".to_string(),
            kind: kind::SERVER_ADD,
            target: Some(format!("server:{server_id}")),
            payload: serde_json::json!({
                "event": "agent_credential_rotated",
                "agent_version": agent_credential.agent_version,
                "protocol_version": protocol_version,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(Some(server_id))
}

pub(crate) async fn revoke_credentials(
    pool: &Pool<Sqlite>,
    server_id: ServerId,
    kind: Option<&str>,
) -> Result<(), AppError> {
    let now = Timestamp::now();
    sqlx::query(
        "UPDATE server_credential \
         SET revoked_at = ? \
         WHERE server_id = ? \
           AND revoked_at IS NULL \
           AND (? IS NULL OR kind = ?)",
    )
    .bind(now.as_secs())
    .bind(server_id.as_uuid())
    .bind(kind)
    .bind(kind)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn touch_credential(
    pool: &Pool<Sqlite>,
    id: uuid::Uuid,
    at: Timestamp,
) -> Result<(), AppError> {
    sqlx::query("UPDATE server_credential SET last_used_at = ? WHERE id = ?")
        .bind(at.as_secs())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Acquire the per-server agent-process lease. A live different instance owns
/// the slot. Repeating the same instance ID is idempotent; takeover after lease
/// expiry increments the persistent epoch so the previous process is fenced.
pub(crate) async fn claim_agent_instance(
    pool: &Pool<Sqlite>,
    server_id: ServerId,
    instance_id: uuid::Uuid,
    at: Timestamp,
    lease_secs: i64,
) -> Result<Option<i64>, AppError> {
    if instance_id.is_nil() || !(60..=600).contains(&lease_secs) {
        return Err(AppError::validation("agent instance id must be non-nil and lease must be 60..=600 seconds"));
    }
    let mut tx = pool.begin().await?;
    let lease_until = at.as_secs().saturating_add(lease_secs);
    let changed = sqlx::query(
        "UPDATE server SET \
            agent_instance_epoch = CASE WHEN agent_instance_id = ? AND agent_instance_lease_until > ? THEN agent_instance_epoch ELSE agent_instance_epoch + 1 END, \
            agent_instance_id = ?, agent_instance_lease_until = ? \
         WHERE id = ? AND status IN ('healthy','unreachable','draining') \
           AND (agent_instance_id IS NULL OR agent_instance_lease_until <= ? OR agent_instance_id = ?)",
    )
    .bind(instance_id.to_string())
    .bind(at.as_secs())
    .bind(instance_id.to_string())
    .bind(lease_until)
    .bind(server_id.as_uuid())
    .bind(at.as_secs())
    .bind(instance_id.to_string())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        tx.rollback().await?;
        return Ok(None);
    }
    let epoch: i64 = sqlx::query_scalar(
        "SELECT agent_instance_epoch FROM server WHERE id = ? AND agent_instance_id = ? AND agent_instance_lease_until > ?",
    )
    .bind(server_id.as_uuid())
    .bind(instance_id.to_string())
    .bind(at.as_secs())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::internal("agent instance lease vanished during claim"))?;
    tx.commit().await?;
    Ok(Some(epoch))
}

pub(crate) async fn renew_agent_instance(
    pool: &Pool<Sqlite>,
    server_id: ServerId,
    instance_id: uuid::Uuid,
    instance_epoch: i64,
    at: Timestamp,
    lease_secs: i64,
) -> Result<bool, AppError> {
    if instance_id.is_nil() || instance_epoch <= 0 || !(60..=600).contains(&lease_secs) {
        return Err(AppError::validation("invalid agent instance renewal identity or lease"));
    }
    let changed = sqlx::query(
        "UPDATE server SET agent_instance_lease_until = ? \
         WHERE id = ? AND agent_instance_id = ? AND agent_instance_epoch = ? \
           AND agent_instance_lease_until > ? \
           AND status IN ('healthy','unreachable','draining')",
    )
    .bind(at.as_secs().saturating_add(lease_secs))
    .bind(server_id.as_uuid())
    .bind(instance_id.to_string())
    .bind(instance_epoch)
    .bind(at.as_secs())
    .execute(pool)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

pub(crate) async fn verify_agent_instance(
    pool: &Pool<Sqlite>,
    server_id: ServerId,
    instance_id: uuid::Uuid,
    instance_epoch: i64,
    at: Timestamp,
) -> Result<bool, AppError> {
    if instance_id.is_nil() || instance_epoch <= 0 {
        return Ok(false);
    }
    let valid: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM server WHERE id = ? AND agent_instance_id = ? \
           AND agent_instance_epoch = ? AND agent_instance_lease_until > ? \
           AND status IN ('healthy','unreachable','draining'))",
    )
    .bind(server_id.as_uuid())
    .bind(instance_id.to_string())
    .bind(instance_epoch)
    .bind(at.as_secs())
    .fetch_one(pool)
    .await?;
    Ok(valid != 0)
}

pub(crate) async fn release_agent_instance(
    pool: &Pool<Sqlite>,
    server_id: ServerId,
    instance_id: uuid::Uuid,
    instance_epoch: i64,
    _at: Timestamp,
) -> Result<bool, AppError> {
    if instance_id.is_nil() || instance_epoch <= 0 {
        return Ok(false);
    }
    let changed = sqlx::query(
        "UPDATE server SET agent_instance_id = NULL, agent_instance_lease_until = 0 \
         WHERE id = ? AND agent_instance_id = ? AND agent_instance_epoch = ?",
    )
    .bind(server_id.as_uuid())
    .bind(instance_id.to_string())
    .bind(instance_epoch)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(changed == 1)
}
