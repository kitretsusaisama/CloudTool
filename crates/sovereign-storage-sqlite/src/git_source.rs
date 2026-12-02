// SQLite storage adapter implementation for git_source (auto-pull and poll fallback).

use sqlx::Row;
use sovereign_core::domain::{AppId, GitSource, Timestamp};
use sovereign_core::error::AppError;

use crate::SqliteState;

impl SqliteState {
    pub(crate) async fn get_git_source_impl(&self, app_id: AppId) -> Result<Option<GitSource>, AppError> {
        let row = sqlx::query(
            "SELECT app_id, repo_url, ref, key_secret_ref, subpath, auto_pull, \
                    poll_interval_secs, last_observed_commit, last_deployed_commit, \
                    force_push_redeploys, created_at, updated_at \
             FROM git_source WHERE app_id = ?"
        )
        .bind(app_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("get_git_source: {e}")))?;

        row.map(|r| git_source_from_row(&r)).transpose()
    }

    pub(crate) async fn upsert_git_source_impl(&self, s: GitSource) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO git_source (
                app_id, repo_url, ref, key_secret_ref, subpath, auto_pull,
                poll_interval_secs, last_observed_commit, last_deployed_commit,
                force_push_redeploys, created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(app_id) DO UPDATE SET
                repo_url = excluded.repo_url,
                ref = excluded.ref,
                key_secret_ref = excluded.key_secret_ref,
                subpath = excluded.subpath,
                auto_pull = excluded.auto_pull,
                poll_interval_secs = excluded.poll_interval_secs,
                force_push_redeploys = excluded.force_push_redeploys,
                updated_at = excluded.updated_at"
        )
        .bind(s.app_id.as_uuid())
        .bind(&s.repo_url)
        .bind(&s.git_ref)
        .bind(&s.key_secret_ref)
        .bind(&s.subpath)
        .bind(s.auto_pull as i64)
        .bind(s.poll_interval_secs.map(|v| v as i64))
        .bind(&s.last_observed_commit)
        .bind(&s.last_deployed_commit)
        .bind(s.force_push_redeploys as i64)
        .bind(s.created_at.as_secs())
        .bind(s.updated_at.as_secs())
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("upsert_git_source: {e}")))?;

        Ok(())
    }

    pub(crate) async fn delete_git_source_impl(&self, app_id: AppId) -> Result<bool, AppError> {
        let res = sqlx::query("DELETE FROM git_source WHERE app_id = ?")
            .bind(app_id.as_uuid())
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("delete_git_source: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub(crate) async fn list_pollable_sources_impl(&self) -> Result<Vec<GitSource>, AppError> {
        let rows = sqlx::query(
            "SELECT app_id, repo_url, ref, key_secret_ref, subpath, auto_pull, \
                    poll_interval_secs, last_observed_commit, last_deployed_commit, \
                    force_push_redeploys, created_at, updated_at \
             FROM git_source \
             WHERE poll_interval_secs IS NOT NULL AND auto_pull = 1"
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("list_pollable_sources: {e}")))?;

        rows.iter().map(git_source_from_row).collect()
    }

    pub(crate) async fn record_observed_commit_impl(
        &self,
        app_id: AppId,
        expected_prev: Option<&str>,
        commit: &str,
        at: Timestamp,
    ) -> Result<bool, AppError> {
        let query = if let Some(prev) = expected_prev {
            sqlx::query(
                "UPDATE git_source SET last_observed_commit = ?, updated_at = ? \
                 WHERE app_id = ? AND last_observed_commit = ?"
            )
            .bind(commit)
            .bind(at.as_secs())
            .bind(app_id.as_uuid())
            .bind(prev)
        } else {
            sqlx::query(
                "UPDATE git_source SET last_observed_commit = ?, updated_at = ? \
                 WHERE app_id = ? AND last_observed_commit IS NULL"
            )
            .bind(commit)
            .bind(at.as_secs())
            .bind(app_id.as_uuid())
        };

        let res = query
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("record_observed_commit: {e}")))?;
        Ok(res.rows_affected() == 1)
    }

    pub(crate) async fn record_deployed_commit_impl(
        &self,
        app_id: AppId,
        expected_prev: Option<&str>,
        commit: &str,
        at: Timestamp,
    ) -> Result<bool, AppError> {
        let query = if let Some(prev) = expected_prev {
            sqlx::query(
                "UPDATE git_source SET last_deployed_commit = ?, updated_at = ? \
                 WHERE app_id = ? AND last_deployed_commit = ?"
            )
            .bind(commit)
            .bind(at.as_secs())
            .bind(app_id.as_uuid())
            .bind(prev)
        } else {
            sqlx::query(
                "UPDATE git_source SET last_deployed_commit = ?, updated_at = ? \
                 WHERE app_id = ? AND last_deployed_commit IS NULL"
            )
            .bind(commit)
            .bind(at.as_secs())
            .bind(app_id.as_uuid())
        };

        let res = query
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::Storage(format!("record_deployed_commit: {e}")))?;
        Ok(res.rows_affected() == 1)
    }
}

fn git_source_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<GitSource, AppError> {
    let raw_app_id: uuid::Uuid = row.try_get("app_id").map_err(AppError::from)?;
    let auto_pull_int: i64 = row.try_get("auto_pull").map_err(AppError::from)?;
    let poll_interval: Option<i64> = row.try_get("poll_interval_secs").map_err(AppError::from)?;
    let force_push_int: i64 = row.try_get("force_push_redeploys").map_err(AppError::from)?;
    let created_at: i64 = row.try_get("created_at").map_err(AppError::from)?;
    let updated_at: i64 = row.try_get("updated_at").map_err(AppError::from)?;

    Ok(GitSource {
        app_id: AppId::from(raw_app_id),
        repo_url: row.try_get("repo_url").map_err(AppError::from)?,
        git_ref: row.try_get("ref").map_err(AppError::from)?,
        key_secret_ref: row.try_get("key_secret_ref").map_err(AppError::from)?,
        subpath: row.try_get("subpath").map_err(AppError::from)?,
        auto_pull: auto_pull_int != 0,
        poll_interval_secs: poll_interval.map(|v| v as u32),
        last_observed_commit: row.try_get("last_observed_commit").map_err(AppError::from)?,
        last_deployed_commit: row.try_get("last_deployed_commit").map_err(AppError::from)?,
        force_push_redeploys: force_push_int != 0,
        created_at: Timestamp(created_at),
        updated_at: Timestamp(updated_at),
    })
}

