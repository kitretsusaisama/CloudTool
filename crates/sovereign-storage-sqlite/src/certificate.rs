// Certificate inventory: the `CertificateStorePort` implementation
// over the 0026 tables. The state machine is enforced in
// `transition` exactly like `deployment.rs` does — the SQL is a dumb
// setter, the transition is the only writer of `status`, and the
// audit append shares the transaction (architecture §3.3).
//
// Secret material deliberately cannot pass through this module: the
// trait only carries fingerprints and validity metadata (invariant
// 8), and the hostname-set uniqueness guard makes double ownership
// of a *serving* certificate impossible at the schema level
// (invariant 4).

use async_trait::async_trait;
use sqlx::{FromRow, Pool, Sqlite};

use sovereign_core::domain::{
    kind, AuditEvent, Certificate, CertificateId, CertificateStatus, ChallengeMethod, NewCertificate,
    ServerId, Timestamp,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{
    CertificateEvent, CertificateMaterial, CertificateStorePort, OperationStatus,
};

use crate::app::append_audit;
use crate::SqliteState;

const COLUMNS: &str = "id, server_id, hostnames, issuer, challenge, \
     acme_account_ref, dns_provider_ref, fingerprint_sha256, not_before, not_after, \
     status, deployment_target, generation, last_successful_reload, failure_reason, \
     retry_after, alert_dispatched, actor, created_at, updated_at, version";

/// Canonical set key behind the partial unique index: sorted,
/// comma-joined. Two spellings of the same set collide by
/// construction.
fn hostnames_key(hosts: &[String]) -> String {
    let mut sorted: Vec<&str> = hosts.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.join(",")
}

#[derive(FromRow)]
struct CertificateRow {
    id: uuid::Uuid,
    server_id: uuid::Uuid,
    hostnames: String,
    issuer: String,
    challenge: String,
    acme_account_ref: Option<String>,
    dns_provider_ref: Option<String>,
    fingerprint_sha256: Option<String>,
    not_before: Option<i64>,
    not_after: Option<i64>,
    status: CertificateStatus,
    deployment_target: Option<String>,
    generation: i64,
    last_successful_reload: Option<i64>,
    failure_reason: Option<String>,
    retry_after: Option<i64>,
    alert_dispatched: i64,
    actor: String,
    created_at: i64,
    updated_at: i64,
}

impl CertificateRow {
    fn into_domain(self) -> Result<Certificate, AppError> {
        let hostnames: Vec<String> = serde_json::from_str(&self.hostnames)
            .map_err(|e| AppError::internal(format!("certificate hostnames JSON: {e}")))?;
        let challenge = match self.challenge.as_str() {
            "dns-01" => ChallengeMethod::Dns01,
            "http-01" => ChallengeMethod::Http01,
            other => {
                return Err(AppError::internal(format!(
                    "unknown stored challenge `{other}`"
                )))
            }
        };
        Ok(Certificate {
            id: CertificateId::from(self.id),
            server_id: ServerId::from(self.server_id),
            hostnames,
            issuer: self.issuer.clone(),
            issuer_kind: if self.issuer.to_ascii_lowercase().contains("internal") { sovereign_core::domain::IssuerKind::Internal } else { sovereign_core::domain::IssuerKind::Acme },
            challenge,
            acme_account_ref: self.acme_account_ref,
            dns_provider_ref: self.dns_provider_ref,
            fingerprint_sha256: self.fingerprint_sha256,
            not_before: self.not_before,
            not_after: self.not_after,
            status: self.status,
            deployment_target: self.deployment_target,
            generation: self.generation,
            last_successful_reload: self.last_successful_reload,
            failure_reason: self.failure_reason,
            retry_after: self.retry_after,
            alert_dispatched: self.alert_dispatched != 0,
            actor: self.actor,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

async fn select_by_id(
    pool: &Pool<Sqlite>,
    id: CertificateId,
) -> Result<Option<Certificate>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM certificate_assignments WHERE id = ?");
    let row = sqlx::query_as::<_, CertificateRow>(&sql)
        .bind(id.as_uuid())
        .fetch_optional(pool)
        .await?;
    match row {
        None => Ok(None),
        Some(r) => Ok(Some(r.into_domain()?)),
    }
}

pub(crate) async fn add(
    pool: &Pool<Sqlite>,
    new: NewCertificate,
    actor: &str,
) -> Result<Certificate, AppError> {
    if new.hostnames.is_empty() {
        return Err(AppError::validation(
            "certificate must cover at least one hostname",
        ));
    }
    if new.issuer.trim().is_empty() {
        return Err(AppError::validation("certificate issuer must not be empty"));
    }
    let mut hostnames = new.hostnames.clone();
    hostnames.sort();
    let key = hostnames_key(&hostnames);
    let id = CertificateId::generate();
    let now = Timestamp::now().as_secs();

    let mut tx = pool.begin().await?;

    // Invariant 4 pre-check (the unique index is the backstop): one
    // *serving* certificate per hostname set per server.
    let clash: Option<i64> = sqlx::query_scalar(
        "SELECT COUNT(*) FROM certificate_assignments \
         WHERE server_id = ? AND hostnames_key = ? AND status NOT IN ('revoked','expired')",
    )
    .bind(new.server_id.as_uuid())
    .bind(&key)
    .fetch_one(&mut *tx)
    .await?;
    if clash.unwrap_or(0) > 0 {
        return Err(AppError::validation(format!(
            "server {} already has a non-revoked certificate covering [{}]; \
             rotate or revoke it before opening a new assignment",
            new.server_id,
            key
        )));
    }

    sqlx::query(
        "INSERT INTO certificate_assignments (id, server_id, hostnames, hostnames_key, \
             issuer, challenge, acme_account_ref, dns_provider_ref, fingerprint_sha256, \
             not_before, not_after, status, deployment_target, generation, \
             last_successful_reload, failure_reason, retry_after, alert_dispatched, \
             actor, created_at, updated_at, version) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, 'pending', ?, 0, NULL, NULL, NULL, 0, ?, ?, ?, 1)",
    )
    .bind(id.as_uuid())
    .bind(new.server_id.as_uuid())
    .bind(serde_json::to_string(&hostnames).map_err(|e| AppError::internal(e.to_string()))?)
    .bind(&key)
    .bind(&new.issuer)
    .bind(new.challenge.to_string())
    .bind(&new.acme_account_ref)
    .bind(&new.dns_provider_ref)
    .bind(&new.deployment_target)
    .bind(actor)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: kind::CERT_ADD,
            target: Some(format!("certificate:{id}")),
            payload: serde_json::json!({
                "server_id": new.server_id.to_string(),
                "hostnames": hostnames,
                "issuer": new.issuer,
                "challenge": new.challenge.to_string(),
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    select_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("certificate vanished after insert"))
}

pub(crate) async fn transition(
    pool: &Pool<Sqlite>,
    id: CertificateId,
    event: CertificateEvent,
) -> Result<Certificate, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let current = sqlx::query_as::<_, CertificateRow>(
        &format!("SELECT {COLUMNS} FROM certificate_assignments WHERE id = ?"),
    )
    .bind(id.as_uuid())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("certificate"))?;

    if !current.status.can_transition_to(event.to) {
        return Err(AppError::InvalidTransition(
            "certificate",
            current.status.to_string(),
            event.to.to_string(),
        ));
    }

    sqlx::query(
        "UPDATE certificate_assignments \
         SET status = ?, failure_reason = ?, retry_after = ?, alert_dispatched = ?, \
             actor = ?, updated_at = ?, version = version + 1 \
         WHERE id = ?",
    )
    .bind(event.to.to_string())
    // Leaving a failure state clears its reason and stops the retry
    // schedule; entering one records it.
    .bind(match event.to {
        CertificateStatus::RenewalFailed | CertificateStatus::Degraded => event.error.clone(),
        _ => None,
    })
    .bind(match event.to {
        CertificateStatus::RenewalFailed | CertificateStatus::Pending => event.retry_after,
        _ => None,
    })
    // Any new lifecycle position is alert-worthy again.
    .bind(0i64)
    .bind(&event.actor)
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .execute(&mut *tx)
    .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: event.actor.clone(),
            kind: if event.to == CertificateStatus::Revoked {
                kind::CERT_REVOKE
            } else {
                kind::CERT_TRANSITION
            },
            target: Some(format!("certificate:{id}")),
            payload: serde_json::json!({
                "from": current.status.to_string(),
                "to": event.to.to_string(),
                "error": event.error,
                "retry_after": event.retry_after,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    select_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("certificate vanished after transition"))
}

pub(crate) async fn set_material(
    pool: &Pool<Sqlite>,
    id: CertificateId,
    material: &CertificateMaterial,
    actor: &str,
) -> Result<Certificate, AppError> {
    let now = Timestamp::now().as_secs();

    // 1. Validate expiration & validity window
    if material.not_after <= now {
        return Err(AppError::validation(format!(
            "certificate material is expired: not_after {} <= current time {}",
            material.not_after, now
        )));
    }
    if material.not_before > material.not_after {
        return Err(AppError::validation(format!(
            "invalid certificate validity window: not_before {} > not_after {}",
            material.not_before, material.not_after
        )));
    }

    // 2. Validate key match
    if !material.key_matches {
        return Err(AppError::validation(
            "certificate private key does not match public key or CSR",
        ));
    }

    // 3. Validate coverage if existing certificate has hostnames
    if let Some(existing) = select_by_id(pool, id).await? {
        if let Some(ref covered) = material.covered_hostnames {
            for host in &existing.hostnames {
                if !covered.iter().any(|c| c.eq_ignore_ascii_case(host)) {
                    return Err(AppError::validation(format!(
                        "certificate material does not cover required hostname `{host}`",
                    )));
                }
            }
        }
    } else {
        return Err(AppError::not_found("certificate"));
    }

    let changed = sqlx::query(
        "UPDATE certificate_assignments \
         SET fingerprint_sha256 = ?, not_before = ?, not_after = ?, updated_at = ?, \
             actor = ?, version = version + 1 \
         WHERE id = ?",
    )
    .bind(&material.fingerprint_sha256)
    .bind(material.not_before)
    .bind(material.not_after)
    .bind(now)
    .bind(actor)
    .bind(id.as_uuid())
    .execute(pool)
    .await?
    .rows_affected();
    if changed == 0 {
        return Err(AppError::not_found("certificate"));
    }
    select_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("certificate vanished"))
}

pub(crate) async fn record_delivery(
    pool: &Pool<Sqlite>,
    id: CertificateId,
    generation: i64,
    reloaded_at: i64,
    actor: &str,
) -> Result<Certificate, AppError> {
    let now = Timestamp::now().as_secs();
    let changed = sqlx::query(
        "UPDATE certificate_assignments \
         SET generation = ?, last_successful_reload = ?, updated_at = ?, actor = ?, \
             version = version + 1 \
         WHERE id = ? AND generation < ?",
    )
    // A stale delivery report must never rewind the generation.
    .bind(generation)
    .bind(reloaded_at)
    .bind(now)
    .bind(actor)
    .bind(id.as_uuid())
    .bind(generation)
    .execute(pool)
    .await?
    .rows_affected();
    if changed == 0 {
        let existing = select_by_id(pool, id).await?;
        return match existing {
            None => Err(AppError::not_found("certificate")),
            Some(c) if c.generation >= generation => Err(AppError::validation(format!(
                "stale delivery report: generation {generation} <= active {}",
                c.generation
            ))),
            Some(_) => Err(AppError::internal("certificate delivery update lost")),
        };
    }
    select_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("certificate vanished"))
}

pub(crate) async fn begin_operation(
    pool: &Pool<Sqlite>,
    certificate_id: CertificateId,
    kind_str: &str,
) -> Result<i64, AppError> {
    if !matches!(kind_str, "issue" | "renew" | "deploy" | "revoke") {
        return Err(AppError::validation(format!(
            "unknown certificate operation kind `{kind_str}`"
        )));
    }
    let now = Timestamp::now().as_secs();
    let row: (i64,) = sqlx::query_as(
        "INSERT INTO certificate_operations (certificate_id, kind, status, started_at) \
         VALUES (?, ?, 'running', ?) RETURNING id",
    )
    .bind(certificate_id.as_uuid())
    .bind(kind_str)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

pub(crate) async fn finish_operation(
    pool: &Pool<Sqlite>,
    operation_id: i64,
    status: OperationStatus,
    error: Option<&str>,
) -> Result<(), AppError> {
    if status == OperationStatus::Running || status == OperationStatus::Pending {
        return Err(AppError::validation(
            "open an operation with begin, close it with succeeded or failed",
        ));
    }
    let now = Timestamp::now().as_secs();
    let changed = sqlx::query(
        "UPDATE certificate_operations SET status = ?, error = ?, finished_at = ? \
         WHERE id = ? AND status = 'running'",
    )
    .bind(status.as_str())
    .bind(error)
    .bind(now)
    .bind(operation_id)
    .execute(pool)
    .await?
    .rows_affected();
    if changed == 0 {
        return Err(AppError::not_found("certificate operation"));
    }
    Ok(())
}

#[async_trait]
impl CertificateStorePort for SqliteState {
    async fn add_certificate(
        &self,
        new: NewCertificate,
        actor: &str,
    ) -> Result<Certificate, AppError> {
        add(&self.pool, new, actor).await
    }

    async fn get_certificate(
        &self,
        id: CertificateId,
    ) -> Result<Option<Certificate>, AppError> {
        select_by_id(&self.pool, id).await
    }

    async fn list_certificates(
        &self,
        server_id: Option<ServerId>,
    ) -> Result<Vec<Certificate>, AppError> {
        let sql = format!(
            "SELECT {COLUMNS} FROM certificate_assignments \
             WHERE (? IS NULL OR server_id = ?) ORDER BY created_at"
        );
        let rows = sqlx::query_as::<_, CertificateRow>(&sql)
            .bind(server_id.map(|s| s.as_uuid()))
            .bind(server_id.map(|s| s.as_uuid()))
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(CertificateRow::into_domain).collect()
    }

    async fn transition_certificate(
        &self,
        id: CertificateId,
        event: CertificateEvent,
    ) -> Result<Certificate, AppError> {
        transition(&self.pool, id, event).await
    }

    async fn set_certificate_material(
        &self,
        id: CertificateId,
        material: &CertificateMaterial,
        actor: &str,
    ) -> Result<Certificate, AppError> {
        set_material(&self.pool, id, material, actor).await
    }

    async fn record_certificate_delivery(
        &self,
        id: CertificateId,
        generation: i64,
        reloaded_at: i64,
        actor: &str,
    ) -> Result<Certificate, AppError> {
        record_delivery(&self.pool, id, generation, reloaded_at, actor).await
    }

    async fn begin_certificate_operation(
        &self,
        certificate_id: CertificateId,
        kind_str: &str,
    ) -> Result<i64, AppError> {
        begin_operation(&self.pool, certificate_id, kind_str).await
    }

    async fn finish_certificate_operation(
        &self,
        operation_id: i64,
        status: OperationStatus,
        error: Option<&str>,
    ) -> Result<(), AppError> {
        finish_operation(&self.pool, operation_id, status, error).await
    }
}
