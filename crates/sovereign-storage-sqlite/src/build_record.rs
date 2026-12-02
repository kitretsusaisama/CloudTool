use sqlx::Row;
use sovereign_core::domain::{AppId, BuildId, BuildRecord, BuildState, NewBuildRecord, Timestamp};
use sovereign_core::error::AppError;
use sovereign_core::ports::build::{BuildEngineKind, BuildNetwork, ImageDigest};
use crate::SqliteState;

impl SqliteState {
    pub(crate) async fn insert_build_record_impl(
        &self,
        record: NewBuildRecord,
    ) -> Result<BuildRecord, AppError> {
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;

        sqlx::query(
            "INSERT INTO build_record (
                id, app_id, job_id, commit_sha, repo_url, subpath, dockerfile,
                engine_kind, engine_version, rootless, network_policy,
                state, started_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?)",
        )
        .bind(record.id.as_uuid())
        .bind(record.app_id.as_uuid())
        .bind(record.job_id.map(|j| j.as_uuid()))
        .bind(&record.commit_sha)
        .bind(&record.repo_url)
        .bind(&record.subpath)
        .bind(&record.dockerfile)
        .bind(record.engine_kind.as_str())
        .bind(&record.engine_version)
        .bind(if record.rootless { 1 } else { 0 })
        .bind(record.network_policy.as_str())
        .bind(record.started_at.as_secs())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("insert_build_record: {e}")))?;

        tx.commit().await.map_err(AppError::from)?;

        Ok(BuildRecord {
            id: record.id,
            app_id: record.app_id,
            job_id: record.job_id,
            commit_sha: record.commit_sha,
            repo_url: record.repo_url,
            subpath: record.subpath,
            dockerfile: record.dockerfile,
            engine_kind: record.engine_kind,
            engine_version: record.engine_version,
            rootless: record.rootless,
            network_policy: record.network_policy,
            image_digest: None,
            state: BuildState::Running,
            error: None,
            log_ref: None,
            started_at: record.started_at,
            finished_at: None,
        })
    }

    pub(crate) async fn get_build_record_impl(
        &self,
        id: BuildId,
    ) -> Result<Option<BuildRecord>, AppError> {
        let row = sqlx::query(
            "SELECT id, app_id, job_id, commit_sha, repo_url, subpath, dockerfile,
                    engine_kind, engine_version, rootless, network_policy,
                    image_digest, state, error, log_ref, started_at, finished_at
             FROM build_record WHERE id = ?",
        )
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("get_build_record: {e}")))?;

        match row {
            Some(r) => Ok(Some(build_record_from_row(&r)?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn list_build_records_impl(
        &self,
        app_id: AppId,
        limit: u32,
    ) -> Result<Vec<BuildRecord>, AppError> {
        let rows = sqlx::query(
            "SELECT id, app_id, job_id, commit_sha, repo_url, subpath, dockerfile,
                    engine_kind, engine_version, rootless, network_policy,
                    image_digest, state, error, log_ref, started_at, finished_at
             FROM build_record WHERE app_id = ?
             ORDER BY started_at DESC, id DESC LIMIT ?",
        )
        .bind(app_id.as_uuid())
        .bind(limit.clamp(1, 1000) as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("list_build_records: {e}")))?;

        rows.iter().map(build_record_from_row).collect()
    }

    pub(crate) async fn update_build_record_state_impl(
        &self,
        id: BuildId,
        state: BuildState,
        image_digest: Option<&str>,
        error: Option<&str>,
        log_ref: Option<&str>,
        finished_at: Option<Timestamp>,
    ) -> Result<bool, AppError> {
        let canonical_digest = image_digest
            .map(ImageDigest::parse)
            .transpose()
            .map_err(|reason| AppError::validation(format!("invalid build image digest: {reason}")))?;
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;

        let result = sqlx::query(
            "UPDATE build_record SET
                state = ?,
                image_digest = ?,
                error = ?,
                log_ref = ?,
                finished_at = ?
             WHERE id = ?",
        )
        .bind(state.as_str())
        .bind(canonical_digest.as_ref().map(ImageDigest::as_str))
        .bind(error)
        .bind(log_ref)
        .bind(finished_at.map(|t| t.as_secs()))
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Storage(format!("update_build_record_state: {e}")))?;

        tx.commit().await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }
}

fn build_record_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<BuildRecord, AppError> {
    let id_raw: uuid::Uuid = row
        .try_get("id")
        .map_err(|e| AppError::Storage(format!("read build_record.id: {e}")))?;
    let app_id_raw: uuid::Uuid = row
        .try_get("app_id")
        .map_err(|e| AppError::Storage(format!("read build_record.app_id: {e}")))?;
    let job_id_raw: Option<uuid::Uuid> = row
        .try_get("job_id")
        .map_err(|e| AppError::Storage(format!("read build_record.job_id: {e}")))?;

    let engine_kind_str: String = row
        .try_get("engine_kind")
        .map_err(|e| AppError::Storage(format!("read build_record.engine_kind: {e}")))?;
    let engine_kind = BuildEngineKind::parse(&engine_kind_str)
        .ok_or_else(|| AppError::Storage(format!("invalid engine_kind: {engine_kind_str}")))?;

    let network_policy_str: String = row
        .try_get("network_policy")
        .map_err(|e| AppError::Storage(format!("read build_record.network_policy: {e}")))?;
    let network_policy = BuildNetwork::parse(&network_policy_str)
        .ok_or_else(|| AppError::Storage(format!("invalid network_policy: {network_policy_str}")))?;

    let state_str: String = row
        .try_get("state")
        .map_err(|e| AppError::Storage(format!("read build_record.state: {e}")))?;
    let state = BuildState::parse(&state_str)
        .ok_or_else(|| AppError::Storage(format!("invalid state: {state_str}")))?;

    let rootless_raw: i64 = row
        .try_get("rootless")
        .map_err(|e| AppError::Storage(format!("read build_record.rootless: {e}")))?;

    let started_at_secs: i64 = row
        .try_get("started_at")
        .map_err(|e| AppError::Storage(format!("read build_record.started_at: {e}")))?;
    let finished_at_secs: Option<i64> = row
        .try_get("finished_at")
        .map_err(|e| AppError::Storage(format!("read build_record.finished_at: {e}")))?;

    let image_digest_str: Option<String> = row
        .try_get("image_digest")
        .map_err(|e| AppError::Storage(format!("read build_record.image_digest: {e}")))?;

    let image_digest = image_digest_str
        .map(ImageDigest::parse)
        .transpose()
        .map_err(|reason| AppError::Storage(format!("invalid build_record.image_digest: {reason}")))?;

    Ok(BuildRecord {
        id: BuildId::from_uuid(id_raw),
        app_id: AppId::from(app_id_raw),
        job_id: job_id_raw.map(sovereign_core::domain::JobId::from),
        commit_sha: row.try_get("commit_sha").map_err(AppError::from)?,
        repo_url: row.try_get("repo_url").map_err(AppError::from)?,
        subpath: row.try_get("subpath").map_err(AppError::from)?,
        dockerfile: row.try_get("dockerfile").map_err(AppError::from)?,
        engine_kind,
        engine_version: row.try_get("engine_version").map_err(AppError::from)?,
        rootless: rootless_raw != 0,
        network_policy,
        image_digest,
        state,
        error: row.try_get("error").map_err(AppError::from)?,
        log_ref: row.try_get("log_ref").map_err(AppError::from)?,
        started_at: Timestamp(started_at_secs),
        finished_at: finished_at_secs.map(Timestamp),
    })
}
