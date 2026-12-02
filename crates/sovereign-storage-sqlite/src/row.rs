// Read helpers — one `select_*` per logical query. These return either
// `Option<Entity>` or `Vec<Entity>`. The `from_row` impls live in the
// domain layer (via `sqlx::FromRow`).
//
// Every helper accepts `impl Executor<'_, Database = Sqlite>`. This lets
// the writers pass either `&pool` (for reads outside a transaction) or
// `&mut *tx` (for reads inside an in-progress transaction).

use sqlx::Executor;
use sqlx::Sqlite;

use sovereign_core::domain::{
    App, AppId, AppMetric, Backup, BackupId, Deployment, DeploymentId, Domain, DomainId, JobId, Secret,
    SecretId, Server, ServerId, SshKey, User, UserId,
};
use sovereign_core::error::AppError;

pub(crate) async fn select_app_by_id<'e, E>(exec: E, id: AppId) -> Result<Option<App>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, App>(
        "SELECT id, name, owner, env, git_repo, image_ref, config_yaml, \
         health_path, port, status, created_at, updated_at, version, \
         deploy_mode, source_repo, source_branch, auto_deploy, \
         auto_deploy_window, max_auto_deploys_per_hour, kind \
         FROM app WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_app_by_name<'e, E>(exec: E, name: &str) -> Result<Option<App>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, App>(
        "SELECT id, name, owner, env, git_repo, image_ref, config_yaml, \
         health_path, port, status, created_at, updated_at, version, \
         deploy_mode, source_repo, source_branch, auto_deploy, \
         auto_deploy_window, max_auto_deploys_per_hour, kind \
         FROM app WHERE name = ?",
    )
    .bind(name)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_all_apps<'e, E>(exec: E) -> Result<Vec<App>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, App>(
        "SELECT id, name, owner, env, git_repo, image_ref, config_yaml, \
         health_path, port, status, created_at, updated_at, version, \
         deploy_mode, source_repo, source_branch, auto_deploy, \
         auto_deploy_window, max_auto_deploys_per_hour, kind \
         FROM app WHERE kind = 'primary' ORDER BY created_at ASC, name ASC",
    )
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_apps_by_owner<'e, E>(exec: E, owner: &str) -> Result<Vec<App>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, App>(
        "SELECT id, name, owner, env, git_repo, image_ref, config_yaml, \
         health_path, port, status, created_at, updated_at, version, \
         deploy_mode, source_repo, source_branch, auto_deploy, \
         auto_deploy_window, max_auto_deploys_per_hour, kind \
         FROM app WHERE owner = ? AND kind = 'primary' ORDER BY created_at ASC, name ASC",
    )
    .bind(owner)
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_apps_by_kind<'e, E>(exec: E, kind: sovereign_core::domain::AppKind) -> Result<Vec<App>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, App>(
        "SELECT id, name, owner, env, git_repo, image_ref, config_yaml, \
         health_path, port, status, created_at, updated_at, version, \
         deploy_mode, source_repo, source_branch, auto_deploy, \
         auto_deploy_window, max_auto_deploys_per_hour, kind \
         FROM app WHERE kind = ? ORDER BY created_at ASC, name ASC",
    )
    .bind(kind.as_str())
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_deployment_by_id<'e, E>(
    exec: E,
    id: DeploymentId,
) -> Result<Option<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Deployment>(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_deployment_by_job_id<'e, E>(
    exec: E,
    job_id: JobId,
) -> Result<Option<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Deployment>(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment WHERE job_id = ? \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(job_id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_deployments_by_app<'e, E>(
    exec: E,
    app_id: AppId,
    limit: i64,
) -> Result<Vec<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Deployment>(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment WHERE app_id = ? \
         ORDER BY rowid DESC \
         LIMIT ?",
    )
    .bind(app_id.as_uuid())
    .bind(limit)
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

/// Deployments in any of the given statuses, **all apps**, unordered
/// (the caller sorts). Used by the startup reconciler to sweep
/// non-terminal rows. Dynamic `IN (...)` values are bound parameters,
/// never interpolated SQL.
pub(crate) async fn select_unordered_deployments_by_statuses<'e, E>(
    exec: E,
    statuses: &[&str],
) -> Result<Vec<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    if statuses.is_empty() {
        return Ok(Vec::new());
    }
    // `status` is CHECK-constrained (0001_init.sql), so the values are
    // enum-derived strings; placeholder-per-status keeps the statement
    // a template.
    let placeholders = vec!["?"; statuses.len()].join(", ");
    let sql = format!(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment WHERE status IN ({placeholders})"
    );
    let mut q = sqlx::query_as::<_, Deployment>(&sql);
    for s in statuses {
        q = q.bind(s);
    }
    Ok(q.fetch_all(exec).await?)
}

/// Most recent `Healthy` deployment for the app, if any. This is
/// "what is currently serving" (F5's `get_current_deployment`).
///
/// Ordered by `rowid` (insertion order), not by `started_at`. The
/// timestamp has one-second resolution, so two deploys inside the
/// same second tie; the old `started_at DESC, id DESC` tiebreak then
/// ordered them by *random UUID*, which could name the older
/// deployment as "current" — the operator would be told they are
/// running v1 when they are running v2, and a rollback would target
/// the wrong version.
pub(crate) async fn select_current_deployment<'e, E>(
    exec: E,
    app_id: AppId,
) -> Result<Option<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Deployment>(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment \
         WHERE app_id = ? AND status = 'healthy' \
         ORDER BY rowid DESC \
         LIMIT 1",
    )
    .bind(app_id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

/// `Healthy` deployments for the app that started strictly before
/// `before_ts`, newest first, capped at `limit`. Used by rollback to
/// find the previous version.
///
/// Ordered by `rowid` for the same reason as
/// [`select_current_deployment`]: the timestamp ties within a second.
pub(crate) async fn select_healthy_before<'e, E>(
    exec: E,
    app_id: AppId,
    before_ts: i64,
    limit: i64,
) -> Result<Vec<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Deployment>(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment \
         WHERE app_id = ? AND status = 'healthy' AND started_at < ? \
         ORDER BY rowid DESC \
         LIMIT ?",
    )
    .bind(app_id.as_uuid())
    .bind(before_ts)
    .bind(limit)
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

/// `Healthy` deployments for the app that were *created* before the
/// deployment `before_id`, newest first, capped at `limit`.
///
/// Ordering is by SQLite's implicit `rowid`, which is monotonic in
/// insertion order for this append-only table. `started_at` cannot
/// be used: it has one-second resolution, so two deploys inside the
/// same second tie, and a `started_at <` predicate would skip the
/// earlier one entirely — the operator gets "no previous healthy
/// deployment" for an app that plainly has one. That is exactly the
/// case when a deploy is retried immediately after a failure.
pub(crate) async fn select_healthy_before_id<'e, E>(
    exec: E,
    app_id: AppId,
    before_id: sovereign_core::domain::DeploymentId,
    limit: i64,
) -> Result<Vec<Deployment>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Deployment>(
        "SELECT id, app_id, image_ref, strategy, status, started_at, finished_at, \
         triggered_by, risk_score, policy_decision, error, target_deployment_id, host_port, version, \
         job_id, failure_json \
         FROM deployment \
         WHERE app_id = ? AND status = 'healthy' \
           AND rowid < (SELECT rowid FROM deployment WHERE id = ?) \
         ORDER BY rowid DESC \
         LIMIT ?",
    )
    .bind(app_id.as_uuid())
    .bind(before_id.as_uuid())
    .bind(limit)
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_domains_by_app<'e, E>(
    exec: E,
    app_id: AppId,
) -> Result<Vec<sovereign_core::domain::Domain>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Domain>(
        "SELECT id, app_id, hostname, tls_status, tls_expires, created_at, \
         verification_token, verified_at, verification_method, \
         route_timeout_secs, rate_limit_rps, rate_limit_burst \
         FROM domain WHERE app_id = ? ORDER BY created_at ASC, hostname ASC",
    )
    .bind(app_id.as_uuid())
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_domain_by_hostname<'e, E>(
    exec: E,
    hostname: &str,
) -> Result<Option<sovereign_core::domain::Domain>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Domain>(
        "SELECT id, app_id, hostname, tls_status, tls_expires, created_at, \
         verification_token, verified_at, verification_method, \
         route_timeout_secs, rate_limit_rps, rate_limit_burst \
         FROM domain WHERE hostname = ?",
    )
    .bind(hostname)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

#[allow(dead_code)]
pub(crate) async fn select_domain_by_id<'e, E>(
    exec: E,
    id: DomainId,
) -> Result<Option<sovereign_core::domain::Domain>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Domain>(
        "SELECT id, app_id, hostname, tls_status, tls_expires, created_at, \
         verification_token, verified_at, verification_method, \
         route_timeout_secs, rate_limit_rps, rate_limit_burst \
         FROM domain WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_secret_by_id<'e, E>(
    exec: E,
    id: SecretId,
) -> Result<Option<Secret>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Secret>(
        "SELECT id, app_id, key, ciphertext, status, created_at, rotated_at, version \
         FROM secret WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_secrets_by_app<'e, E>(
    exec: E,
    app_id: AppId,
) -> Result<Vec<Secret>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Secret>(
        "SELECT id, app_id, key, ciphertext, status, created_at, rotated_at, version \
         FROM secret WHERE app_id = ? ORDER BY key ASC",
    )
    .bind(app_id.as_uuid())
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_server_by_id<'e, E>(
    exec: E,
    id: ServerId,
) -> Result<Option<Server>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Server>(
        "SELECT id, hostname, role, api_url, status, last_seen, cpu_cores, mem_mb, disk_gb, joined_at, cloud_provider, cloud_region, cloud_instance_id, ssh_key_id, last_heartbeat_at, agent_version, proxy_engine, tls_mode, protocol_version FROM server WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_all_servers<'e, E>(exec: E) -> Result<Vec<Server>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Server>(
        "SELECT id, hostname, role, api_url, status, last_seen, cpu_cores, mem_mb, disk_gb, joined_at, cloud_provider, cloud_region, cloud_instance_id, ssh_key_id, last_heartbeat_at, agent_version, proxy_engine, tls_mode, protocol_version FROM server ORDER BY joined_at ASC, hostname ASC",
    )
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_backup_by_id<'e, E>(
    exec: E,
    id: BackupId,
) -> Result<Option<Backup>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Backup>(
        "SELECT id, target, status, size_bytes, location, started_at, \
         finished_at, verified_at, verify_result, error \
         FROM backup WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_recent_backups<'e, E>(
    exec: E,
    limit: i64,
) -> Result<Vec<Backup>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, Backup>(
        "SELECT id, target, status, size_bytes, location, started_at, \
         finished_at, verified_at, verify_result, error \
         FROM backup ORDER BY started_at DESC, id DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

pub(crate) async fn select_user_by_id<'e, E>(exec: E, id: UserId) -> Result<Option<User>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, User>(
        "SELECT id, email, role, created_at, last_seen FROM user WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_user_by_email<'e, E>(
    exec: E,
    email: &str,
) -> Result<Option<User>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, User>(
        "SELECT id, email, role, created_at, last_seen FROM user WHERE email = ?",
    )
    .bind(email)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_all_users<'e, E>(exec: E) -> Result<Vec<User>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, User>(
        "SELECT id, email, role, created_at, last_seen FROM user ORDER BY email ASC",
    )
    .fetch_all(exec)
    .await?;
    Ok(rows)
}

/// S3.7: look up a user by their bound OIDC subject
/// (`<provider>:<subject>`). Backed by the unique partial index from
/// migration 0023.
pub(crate) async fn select_user_by_oidc_subject<'e, E>(
    exec: E,
    subject: &str,
) -> Result<Option<User>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, User>(
        "SELECT id, email, role, created_at, last_seen FROM user WHERE oidc_subject = ?",
    )
    .bind(subject)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_ssh_key_by_fingerprint<'e, E>(
    exec: E,
    fingerprint: &str,
) -> Result<Option<SshKey>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, SshKey>(
        "SELECT id, label, public_key, fingerprint, private_key, created_at, last_used_at FROM ssh_key WHERE fingerprint = ?",
    )
    .bind(fingerprint)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_ssh_key_by_label<'e, E>(
    exec: E,
    label: &str,
) -> Result<Option<SshKey>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, SshKey>(
        "SELECT id, label, public_key, fingerprint, private_key, created_at, last_used_at FROM ssh_key WHERE label = ?",
    )
    .bind(label)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_credential_by_hash<'e, E>(
    exec: E,
    secret_hash: &str,
) -> Result<Option<sovereign_core::domain::ServerCredential>, AppError>
where
    E: Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, sovereign_core::domain::ServerCredential>(
        "SELECT id, server_id, kind, secret_hash, created_at, expires_at, consumed_at, revoked_at, last_used_at, agent_version \
         FROM server_credential WHERE secret_hash = ? AND revoked_at IS NULL",
    )
    .bind(secret_hash)
    .fetch_optional(exec)
    .await?;
    Ok(row)
}

pub(crate) async fn select_app_metrics<'e, E>(
    exec: E,
    app_id: AppId,
    limit: i64,
) -> Result<Vec<AppMetric>, AppError>
where
    E: Executor<'e, Database = Sqlite> + Copy,
{
    let rows = sqlx::query_as::<_, AppMetric>(
        "SELECT id, app_id, window_start, window_end, p50_cpu_pct, p95_cpu_pct, p99_cpu_pct, p50_rss_mib, p95_rss_mib, p99_rss_mib, p99_rps, throttle_count FROM app_metric WHERE app_id = ? ORDER BY window_start DESC LIMIT ?",
    )
    .bind(app_id.as_uuid())
    .bind(limit)
    .fetch_all(exec)
    .await?;
    Ok(rows)
}
