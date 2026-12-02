// Preview environments SQLite queries (Phase 15.1).

use sqlx::{Pool, Sqlite};

use sovereign_core::domain::{
    AppId, JobId, PreviewEnvironment, PreviewId, PreviewPolicy, PreviewStatus, Timestamp,
};
use sovereign_core::error::AppError;

pub(crate) async fn get_preview_policy(
    pool: &Pool<Sqlite>,
    app_id: AppId,
) -> Result<Option<PreviewPolicy>, AppError> {
    let row = sqlx::query_as::<_, PreviewPolicy>(
        "SELECT app_id, enabled, domain_suffix, max_live, ttl_hours, with_secrets, updated_at \
         FROM preview_policy WHERE app_id = ?",
    )
    .bind(app_id.as_uuid())
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub(crate) async fn set_preview_policy(
    pool: &Pool<Sqlite>,
    policy: &PreviewPolicy,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO preview_policy (app_id, enabled, domain_suffix, max_live, ttl_hours, with_secrets, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (app_id) DO UPDATE SET \
            enabled = excluded.enabled, \
            domain_suffix = excluded.domain_suffix, \
            max_live = excluded.max_live, \
            ttl_hours = excluded.ttl_hours, \
            with_secrets = excluded.with_secrets, \
            updated_at = excluded.updated_at",
    )
    .bind(policy.app_id.as_uuid())
    .bind(policy.enabled as i64)
    .bind(&policy.domain_suffix)
    .bind(policy.max_live as i64)
    .bind(policy.ttl_hours as i64)
    .bind(policy.with_secrets as i64)
    .bind(policy.updated_at.as_secs())
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn create_preview(
    pool: &Pool<Sqlite>,
    preview: &PreviewEnvironment,
) -> Result<(), AppError> {
    if preview.status.occupies_capacity() && preview.expires_at.is_none() {
        return Err(AppError::validation("an active preview must have a finite expires_at"));
    }

    // One statement makes the cap check and insertion atomic. Concurrent
    // webhook deliveries cannot each observe the same free slot and exceed
    // max_live; a caller must queue teardown and retry after that row moves
    // out of pending/building/live.
    let result = sqlx::query(
        "INSERT INTO preview_environment ( \
            id, base_app_id, shadow_app_id, source, repo, pr_number, \
            branch, commit_sha, built_commit_sha, hostname, status, image_ref, url, job_id, \
            created_at, updated_at, expires_at, failure_json, with_secrets \
         ) \
         SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ? \
         WHERE ( \
            SELECT p.max_live FROM preview_policy p \
             WHERE p.app_id = ? AND p.enabled = 1 \
         ) > ( \
            SELECT COUNT(*) FROM preview_environment e \
             WHERE e.base_app_id = ? AND e.status IN ('pending','building','live','failed') \
         )",
    )
    .bind(preview.id.as_uuid())
    .bind(preview.base_app_id.as_uuid())
    .bind(preview.shadow_app_id.map(|id| id.as_uuid()))
    .bind(preview.source.as_str())
    .bind(preview.repo.as_deref())
    .bind(preview.pr_number.map(|n| n as i64))
    .bind(&preview.branch)
    .bind(preview.commit_sha.as_deref())
    .bind(preview.built_commit_sha.as_deref())
    .bind(&preview.hostname)
    .bind(preview.status.as_str())
    .bind(preview.image_ref.as_deref())
    .bind(preview.url.as_deref())
    .bind(preview.job_id.map(|j| j.as_uuid()))
    .bind(preview.created_at.as_secs())
    .bind(preview.updated_at.as_secs())
    .bind(preview.expires_at.map(|t| t.as_secs()))
    .bind(preview.failure.as_ref().map(serde_json::to_string).transpose()
        .map_err(|e| AppError::internal(format!("serialize preview failure: {e}")))?)
    .bind(preview.with_secrets as i64)
    .bind(preview.base_app_id.as_uuid())
    .bind(preview.base_app_id.as_uuid())
    .execute(pool)
    .await?;

    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_capacity",
            reason: "preview policy is disabled or max_live capacity is exhausted".into(),
        });
    }
    Ok(())
}

pub(crate) async fn get_preview(
    pool: &Pool<Sqlite>,
    id: PreviewId,
) -> Result<Option<PreviewEnvironment>, AppError> {
    let row = sqlx::query_as::<_, PreviewEnvironment>(
        "SELECT id, base_app_id, shadow_app_id, source, repo, pr_number, \
                branch, commit_sha, built_commit_sha, hostname, status, image_ref, url, job_id, \
                created_at, updated_at, expires_at, failure_json, with_secrets \
         FROM preview_environment WHERE id = ?",
    )
    .bind(id.as_uuid())
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub(crate) async fn get_preview_by_hostname(
    pool: &Pool<Sqlite>,
    hostname: &str,
) -> Result<Option<PreviewEnvironment>, AppError> {
    let row = sqlx::query_as::<_, PreviewEnvironment>(
        "SELECT id, base_app_id, shadow_app_id, source, repo, pr_number, \
                branch, commit_sha, built_commit_sha, hostname, status, image_ref, url, job_id, \
                created_at, updated_at, expires_at, failure_json, with_secrets \
         FROM preview_environment WHERE hostname = ?",
    )
    .bind(hostname)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub(crate) async fn find_open_preview(
    pool: &Pool<Sqlite>,
    base_app_id: AppId,
    branch: &str,
) -> Result<Option<PreviewEnvironment>, AppError> {
    let row = sqlx::query_as::<_, PreviewEnvironment>(
        "SELECT id, base_app_id, shadow_app_id, source, repo, pr_number, \
                branch, commit_sha, built_commit_sha, hostname, status, image_ref, url, job_id, \
                created_at, updated_at, expires_at, failure_json, with_secrets \
         FROM preview_environment \
         WHERE base_app_id = ? AND branch = ? \
           AND status IN ('pending','building','live','failed','destroying')",
    )
    .bind(base_app_id.as_uuid())
    .bind(branch)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub(crate) async fn list_previews(
    pool: &Pool<Sqlite>,
    base_app_id: AppId,
) -> Result<Vec<PreviewEnvironment>, AppError> {
    let rows = sqlx::query_as::<_, PreviewEnvironment>(
        "SELECT id, base_app_id, shadow_app_id, source, repo, pr_number, \
                branch, commit_sha, built_commit_sha, hostname, status, image_ref, url, job_id, \
                created_at, updated_at, expires_at, failure_json, with_secrets \
         FROM preview_environment \
         WHERE base_app_id = ? \
         ORDER BY created_at DESC",
    )
    .bind(base_app_id.as_uuid())
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub(crate) async fn list_expired_previews(
    pool: &Pool<Sqlite>,
    now: Timestamp,
) -> Result<Vec<PreviewEnvironment>, AppError> {
    let rows = sqlx::query_as::<_, PreviewEnvironment>(
        "SELECT id, base_app_id, shadow_app_id, source, repo, pr_number, \
                branch, commit_sha, built_commit_sha, hostname, status, image_ref, url, job_id, \
                created_at, updated_at, expires_at, failure_json, with_secrets \
         FROM preview_environment \
         WHERE expires_at IS NOT NULL AND expires_at <= ? \
           AND status IN ('pending','building','live','failed') \
         ORDER BY expires_at ASC",
    )
    .bind(now.as_secs())
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_preview_status(
    pool: &Pool<Sqlite>,
    id: PreviewId,
    status: PreviewStatus,
    shadow_app_id: Option<AppId>,
    image_ref: Option<&str>,
    url: Option<&str>,
    job_id: Option<JobId>,
    now: Timestamp,
) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE preview_environment SET \
            status = ?, \
            shadow_app_id = COALESCE(?, shadow_app_id), \
            image_ref = COALESCE(?, image_ref), \
            url = COALESCE(?, url), \
            job_id = COALESCE(?, job_id), \
            failure_json = CASE WHEN ? IN ('pending','building','live') THEN NULL ELSE failure_json END, \
            updated_at = ? \
         WHERE id = ? AND ( \
             status NOT IN ('destroying','destroyed') \
             OR (status = 'destroying' AND ? IN ('destroying','destroyed')) \
             OR (status = 'destroyed' AND ? = 'destroyed') \
         )",
    )
    .bind(status.as_str())
    .bind(shadow_app_id.map(|s| s.as_uuid()))
    .bind(image_ref)
    .bind(url)
    .bind(job_id.map(|j| j.as_uuid()))
    .bind(status.as_str())
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .bind(status.as_str())
    .bind(status.as_str())
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_lifecycle",
            reason: "transition is not allowed from the preview's current lifecycle state".into(),
        });
    }
    Ok(())
}

pub(crate) async fn set_preview_failure(
    pool: &Pool<Sqlite>,
    id: PreviewId,
    failure: &sovereign_core::domain::FailureReport,
    now: Timestamp,
) -> Result<(), AppError> {
    let serialized = serde_json::to_string(failure)
        .map_err(|e| AppError::internal(format!("serialize preview failure: {e}")))?;
    let result = sqlx::query(
        "UPDATE preview_environment SET status = 'failed', failure_json = ?, updated_at = ? \
         WHERE id = ? AND status NOT IN ('destroying','destroyed')",
    )
    .bind(serialized)
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_lifecycle",
            reason: "teardown already owns this preview; failure cannot revive it".into(),
        });
    }
    Ok(())
}

pub(crate) async fn set_preview_build(
    pool: &Pool<Sqlite>,
    id: PreviewId,
    requested_commit: Option<&str>,
    built_commit: &str,
    image_ref: &str,
    now: Timestamp,
) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE preview_environment SET \
            commit_sha = ?, built_commit_sha = ?, image_ref = ?, status = 'building', \
            failure_json = NULL, updated_at = ? \
         WHERE id = ? AND commit_sha IS ? AND status NOT IN ('destroying','destroyed')",
    )
    .bind(built_commit)
    .bind(built_commit)
    .bind(image_ref)
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .bind(requested_commit)
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_revision",
            reason: "desired commit changed while the image was building; retry against the latest commit".into(),
        });
    }
    Ok(())
}

pub(crate) async fn mark_preview_live(
    pool: &Pool<Sqlite>,
    id: PreviewId,
    expected_commit: Option<&str>,
    shadow_app_id: AppId,
    image_ref: &str,
    url: &str,
    job_id: Option<JobId>,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE preview_environment SET \
            status = 'live', shadow_app_id = ?, image_ref = ?, url = ?, \
            job_id = COALESCE(?, job_id), expires_at = ?, failure_json = NULL, updated_at = ? \
         WHERE id = ? AND commit_sha IS ? AND built_commit_sha IS ? \
           AND status NOT IN ('destroying','destroyed')",
    )
    .bind(shadow_app_id.as_uuid())
    .bind(image_ref)
    .bind(url)
    .bind(job_id.map(|value| value.as_uuid()))
    .bind(expires_at.as_secs())
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .bind(expected_commit)
    .bind(expected_commit)
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_revision",
            reason: "desired revision changed or preview teardown won before live publication".into(),
        });
    }
    Ok(())
}

pub(crate) async fn update_preview_revision(
    pool: &Pool<Sqlite>,
    id: PreviewId,
    commit_sha: &str,
    expires_at: Timestamp,
    now: Timestamp,
) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE preview_environment SET commit_sha = ?, expires_at = ?, status = 'pending', \
            failure_json = NULL, updated_at = ? \
         WHERE id = ? AND status NOT IN ('destroying','destroyed')
           AND EXISTS (
                SELECT 1 FROM preview_policy p
                 WHERE p.app_id = preview_environment.base_app_id AND p.enabled = 1
           )
           AND (status IN ('pending','building','live','failed') OR (
                SELECT p.max_live FROM preview_policy p
                 WHERE p.app_id = preview_environment.base_app_id AND p.enabled = 1
           ) > (
                SELECT COUNT(*) FROM preview_environment e
                 WHERE e.base_app_id = preview_environment.base_app_id
                   AND e.status IN ('pending','building','live','failed')
           ))",
    )
    .bind(commit_sha)
    .bind(expires_at.as_secs())
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_lifecycle",
            reason: "preview teardown started, policy is disabled, or capacity prevents a new revision".into(),
        });
    }
    Ok(())
}

pub(crate) async fn update_preview_commit(
    pool: &Pool<Sqlite>,
    id: PreviewId,
    commit_sha: Option<&str>,
    expires_at: Option<Timestamp>,
    now: Timestamp,
) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE preview_environment SET \
            commit_sha = COALESCE(?, commit_sha), \
            expires_at = COALESCE(?, expires_at), \
            updated_at = ? \
         WHERE id = ? AND status NOT IN ('destroying','destroyed')",
    )
    .bind(commit_sha)
    .bind(expires_at.map(|t| t.as_secs()))
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(AppError::ConflictMessage {
            resource: "preview_lifecycle",
            reason: "preview is missing or teardown already owns its lifecycle".into(),
        });
    }
    Ok(())
}

