// Domain writers: `add`, `remove`.

use sqlx::{Pool, Row, Sqlite};

use sovereign_core::domain::{kind, AuditEvent, Domain, DomainId, NewDomain, Timestamp, TlsStatus};
use sovereign_core::error::AppError;

use crate::app::append_audit;
use crate::row;

pub(crate) async fn add(
    pool: &Pool<Sqlite>,
    new: NewDomain,
    actor: &str,
) -> Result<Domain, AppError> {
    if new.hostname.trim().is_empty() {
        return Err(AppError::validation("domain hostname must not be empty"));
    }
    let id = DomainId::generate();
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    let token = new.verification_token.unwrap_or_else(|| {
        uuid::Uuid::new_v4().to_string().replace('-', "")
    });

    let result = sqlx::query(
        "INSERT INTO domain (id, app_id, hostname, tls_status, tls_expires, created_at, \
         verification_token, verified_at, verification_method, route_timeout_secs, rate_limit_rps, rate_limit_burst) \
         VALUES (?, ?, ?, ?, NULL, ?, ?, NULL, NULL, ?, ?, ?)",
    )
    .bind(id.as_uuid())
    .bind(new.app_id.as_uuid())
    .bind(&new.hostname)
    .bind(TlsStatus::Provisioning.to_string())
    .bind(now.as_secs())
    .bind(&token)
    .bind(new.route_timeout_secs)
    .bind(new.rate_limit_rps)
    .bind(new.rate_limit_burst)
    .execute(&mut *tx)
    .await;

    if let Err(e) = result {
        if let sqlx::Error::Database(db) = &e {
            if db.message().contains("UNIQUE") {
                return Err(AppError::validation(format!(
                    "domain hostname `{}` already exists",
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
            actor: actor.to_string(),
            kind: kind::DOMAIN_ADD,
            target: Some(format!("domain:{id}")),
            payload: serde_json::json!({
                "hostname": new.hostname,
                "app_id": new.app_id.to_string(),
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_domains_by_app(pool, new.app_id)
        .await?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| AppError::internal("domain vanished after insert"))
}

pub(crate) async fn remove(pool: &Pool<Sqlite>, id: DomainId, actor: &str) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    // Fetch the row first to record the hostname in the audit payload.
    let rows = sqlx::query("SELECT hostname FROM domain WHERE id = ?")
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
    let hostname: Option<String> = rows.map(|r| r.get::<String, _>(0));
    let hostname = hostname.ok_or(AppError::not_found("domain"))?;

    sqlx::query("DELETE FROM domain WHERE id = ?")
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::DOMAIN_REMOVE,
            target: Some(format!("domain:{id}")),
            payload: serde_json::json!({ "hostname": hostname }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    Ok(())
}

pub(crate) async fn verify(
    pool: &Pool<Sqlite>,
    hostname: &str,
    method: &str,
    actor: &str,
) -> Result<Domain, AppError> {
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    let existing = row::select_domain_by_hostname(&mut *tx, hostname)
        .await?
        .ok_or_else(|| AppError::not_found("domain"))?;

    sqlx::query(
        "UPDATE domain SET verified_at = ?, verification_method = ? WHERE id = ?",
    )
    .bind(now.as_secs())
    .bind(method)
    .bind(existing.id.as_uuid())
    .execute(&mut *tx)
    .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::DOMAIN_ADD,
            target: Some(format!("domain:{}", existing.id)),
            payload: serde_json::json!({
                "hostname": hostname,
                "verification_method": method,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_domain_by_hostname(pool, hostname)
        .await?
        .ok_or_else(|| AppError::internal("domain vanished after verify"))
}

pub(crate) async fn update_policy(
    pool: &Pool<Sqlite>,
    hostname: &str,
    timeout_secs: Option<u32>,
    rate_limit_rps: Option<u32>,
    rate_limit_burst: Option<u32>,
    actor: &str,
) -> Result<Domain, AppError> {
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    let existing = row::select_domain_by_hostname(&mut *tx, hostname)
        .await?
        .ok_or_else(|| AppError::not_found("domain"))?;

    sqlx::query(
        "UPDATE domain SET route_timeout_secs = ?, rate_limit_rps = ?, rate_limit_burst = ? WHERE id = ?",
    )
    .bind(timeout_secs)
    .bind(rate_limit_rps)
    .bind(rate_limit_burst)
    .bind(existing.id.as_uuid())
    .execute(&mut *tx)
    .await?;

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::DOMAIN_ADD,
            target: Some(format!("domain:{}", existing.id)),
            payload: serde_json::json!({
                "hostname": hostname,
                "route_timeout_secs": timeout_secs,
                "rate_limit_rps": rate_limit_rps,
                "rate_limit_burst": rate_limit_burst,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_domain_by_hostname(pool, hostname)
        .await?
        .ok_or_else(|| AppError::internal("domain vanished after policy update"))
}


/// Create a preview route whose verification derives from a verified wildcard
/// or suffix domain owned by the base app. No verification token is copied to
/// the child row; the inheritance method is explicit and auditable.
pub(crate) async fn add_preview_inherited(
    pool: &Pool<Sqlite>,
    base_app_id: sovereign_core::domain::AppId,
    shadow_app_id: sovereign_core::domain::AppId,
    hostname: &str,
    domain_suffix: &str,
    actor: &str,
) -> Result<Domain, AppError> {
    let suffix = domain_suffix.trim().trim_matches('.').to_ascii_lowercase();
    if suffix.is_empty() || hostname != hostname.to_ascii_lowercase()
        || !hostname.ends_with(&format!(".{suffix}"))
    {
        return Err(AppError::validation("preview hostname must be a lowercase child of its configured domain suffix"));
    }
    let left = hostname.strip_suffix(&format!(".{suffix}"))
        .ok_or_else(|| AppError::validation("preview hostname is outside the configured domain suffix"))?;
    if left.is_empty() || left.contains('.') || left.len() > 63
        || sovereign_core::domain::preview_hostname(left, &suffix).map(|value| value != hostname).unwrap_or(true)
    {
        return Err(AppError::validation("preview hostname must contain exactly one valid DNS label before the suffix"));
    }

    let wildcard = format!("*.{suffix}");
    let mut tx = pool.begin().await?;
    let parent = match row::select_domain_by_hostname(&mut *tx, &wildcard).await? {
        Some(domain) => domain,
        None => row::select_domain_by_hostname(&mut *tx, &suffix).await?
            .ok_or_else(|| AppError::validation(format!("verified wildcard or suffix domain `{wildcard}` / `{suffix}` is required before enabling previews")))?,
    };
    if parent.app_id != base_app_id {
        return Err(AppError::ConflictMessage {
            resource: "preview_domain_suffix",
            reason: "domain suffix is not owned by the base application".into(),
        });
    }
    if !parent.is_verified() {
        return Err(AppError::validation("preview wildcard/suffix domain has not been verified"));
    }

    let id = DomainId::generate();
    let now = Timestamp::now();
    let inherited_method = if parent.hostname.starts_with("*.") {
        "wildcard-inherited"
    } else {
        "suffix-inherited"
    };
    // Couple route insertion to the preview lifecycle in the same SQL
    // statement. A PR-close transition that wins this race makes the insert
    // affect zero rows; a late builder can never resurrect routing afterward.
    let inserted = sqlx::query(
        "INSERT INTO domain (id, app_id, hostname, tls_status, tls_expires, created_at, \
         verification_token, verified_at, verification_method, route_timeout_secs, rate_limit_rps, rate_limit_burst) \
         SELECT ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ? \
         WHERE EXISTS (SELECT 1 FROM preview_environment p \
           WHERE p.base_app_id = ? AND p.shadow_app_id = ? AND p.hostname = ? \
             AND p.status NOT IN ('destroying', 'destroyed'))",
    )
    .bind(id.as_uuid())
    .bind(shadow_app_id.as_uuid())
    .bind(hostname)
    .bind(parent.tls_status.to_string())
    .bind(parent.tls_expires.map(|t| t.as_secs()))
    .bind(now.as_secs())
    .bind(parent.verified_at.map(|t| t.as_secs()))
    .bind(inherited_method)
    .bind(parent.route_timeout_secs)
    .bind(parent.rate_limit_rps)
    .bind(parent.rate_limit_burst)
    .bind(base_app_id.as_uuid())
    .bind(shadow_app_id.as_uuid())
    .bind(hostname)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview",
            reason: "preview is destroying or destroyed; inherited route was not created".into(),
        });
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::DOMAIN_ADD,
            target: Some(format!("domain:{id}")),
            payload: serde_json::json!({
                "hostname": hostname,
                "app_id": shadow_app_id.to_string(),
                "preview_base_app_id": base_app_id.to_string(),
                "inherited_from": parent.hostname,
                "verification_method": inherited_method,
            }),
            policy_decision: None,
        },
    ).await?;
    tx.commit().await?;
    row::select_domain_by_hostname(pool, hostname).await?
        .ok_or_else(|| AppError::internal("preview domain vanished after inherited insert"))
}
