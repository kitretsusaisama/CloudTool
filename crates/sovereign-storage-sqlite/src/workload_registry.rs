//! Durable workload intent and fenced reconciliation ownership (P10).
//!
//! This registry is authoritative for desired state. Cgroup directories and
//! process observations are never sufficient evidence that a workload should run.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Pool, Row, Sqlite};
use uuid::Uuid;
use crate::SqliteState;
use sovereign_core::error::AppError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredWorkloadState { Running, Stopped }
impl DesiredWorkloadState { fn as_str(self) -> &'static str { match self { Self::Running => "running", Self::Stopped => "stopped" } } }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedWorkloadState { Unknown, Creating, Running, Stopping, Stopped, Failed, Orphaned }
impl ObservedWorkloadState { pub(crate) fn as_str(self) -> &'static str { match self { Self::Unknown => "unknown", Self::Creating => "creating", Self::Running => "running", Self::Stopping => "stopping", Self::Stopped => "stopped", Self::Failed => "failed", Self::Orphaned => "orphaned" } } }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRuntimeWorkload {
    pub workload_id: Uuid, pub tenant_id: Uuid, pub app_id: Uuid, pub deployment_id: Uuid,
    pub host_id: Option<Uuid>, pub desired_state: DesiredWorkloadState,
    pub spec_json: String, pub spec_sha256: String, pub cgroup_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeWorkloadRecord {
    pub workload_id: Uuid, pub tenant_id: Uuid, pub app_id: Uuid, pub deployment_id: Uuid,
    pub host_id: Option<Uuid>, pub desired_state: DesiredWorkloadState,
    pub observed_state: ObservedWorkloadState, pub generation: i64, pub fencing_token: i64,
    pub spec_json: String, pub spec_sha256: String, pub cgroup_name: String,
    pub runtime_pid: Option<i64>, pub runtime_start_time: Option<i64>, pub runtime_boot_id: Option<String>,
    pub runtime_pid_namespace_inode: Option<i64>, pub restart_count: i64, pub next_restart_at: Option<i64>, pub last_exit_at: Option<i64>,
    pub launch_attempt_id: Option<String>, pub launch_attempt_generation: Option<i64>, pub launch_attempt_fence: Option<i64>, pub launch_started_at: Option<i64>, pub launch_attempt_boot_id: Option<String>,
    pub exit_code: Option<i64>, pub failure_code: Option<String>,
    pub lease_owner: Option<String>, pub lease_expires_at: Option<i64>,
    pub created_at: i64, pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileLease { pub workload: RuntimeWorkloadRecord, pub owner: String, pub fencing_token: i64 }

impl SqliteState {
    /// Persist initial desired state before any kernel workload resources are created.
    pub async fn create_runtime_workload(&self, input: NewRuntimeWorkload) -> Result<RuntimeWorkloadRecord, AppError> {
        if input.workload_id.is_nil() || input.tenant_id.is_nil() || input.app_id.is_nil() || input.deployment_id.is_nil() || input.host_id.is_some_and(|id| id.is_nil()) {
            return Err(AppError::Storage("runtime workload identity must not be nil".into()));
        }
        if input.spec_sha256.len() != 64 || !input.spec_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AppError::Storage("runtime workload spec_sha256 must be 64 hexadecimal characters".into()));
        }
        if input.cgroup_name != format!("workload-{}", input.workload_id.simple()) {
            return Err(AppError::Storage("runtime workload cgroup name must be derived from workload identity".into()));
        }
        let _: serde_json::Value = serde_json::from_str(&input.spec_json).map_err(|e| AppError::Storage(format!("invalid workload spec JSON: {e}")))?;
        let actual_digest = Sha256::digest(input.spec_json.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        if !actual_digest.eq_ignore_ascii_case(&input.spec_sha256) {
            return Err(AppError::Storage("runtime workload spec digest does not match spec bytes".into()));
        }
        let now = chrono::Utc::now().timestamp();
        sqlx::query("INSERT INTO runtime_workload (workload_id,tenant_id,app_id,deployment_id,host_id,desired_state,observed_state,generation,fencing_token,spec_json,spec_sha256,cgroup_name,created_at,updated_at) VALUES (?,?,?,?,?,?, 'unknown',1,0,?,?,?,?,?) ON CONFLICT(workload_id) DO NOTHING")
            .bind(input.workload_id.as_bytes().as_slice()).bind(input.tenant_id.as_bytes().as_slice()).bind(input.app_id.as_bytes().as_slice()).bind(input.deployment_id.as_bytes().as_slice())
            .bind(input.host_id.map(|v| v.as_bytes().to_vec())).bind(input.desired_state.as_str()).bind(&input.spec_json).bind(input.spec_sha256.to_ascii_lowercase()).bind(&input.cgroup_name).bind(now).bind(now)
            .execute(&self.pool).await.map_err(|e| AppError::Storage(format!("create runtime workload: {e}")))?;
        let record = self.get_runtime_workload(input.workload_id).await?.ok_or_else(|| AppError::Storage("runtime workload disappeared after insert".into()))?;
        if record.tenant_id != input.tenant_id || record.app_id != input.app_id || record.deployment_id != input.deployment_id
            || record.host_id != input.host_id || record.desired_state != input.desired_state
            || record.spec_json != input.spec_json || record.spec_sha256 != input.spec_sha256.to_ascii_lowercase()
            || record.cgroup_name != input.cgroup_name {
            return Err(AppError::Storage("runtime workload identity already exists with different immutable input".into()));
        }
        Ok(record)
    }

    /// Read the authoritative workload record.
    pub async fn get_runtime_workload(&self, id: Uuid) -> Result<Option<RuntimeWorkloadRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM runtime_workload WHERE workload_id=?").bind(id.as_bytes().as_slice()).fetch_optional(&self.pool).await.map_err(AppError::from)?;
        row.map(decode_record).transpose()
    }

    /// Change desired state with optimistic generation control. The spec digest is
    /// recomputed from the exact persisted bytes; a stale caller cannot overwrite a
    /// newer deployment intent.
    pub async fn set_runtime_desired_state(&self, id: Uuid, expected_generation: i64, desired: DesiredWorkloadState, spec_json: &str, spec_sha256: &str, now: i64) -> Result<Option<i64>, AppError> {
        if expected_generation <= 0 || expected_generation == i64::MAX || now < 0 || spec_sha256.len() != 64 || !spec_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AppError::Storage("invalid desired-state generation or digest".into()));
        }
        let _: serde_json::Value = serde_json::from_str(spec_json).map_err(|e| AppError::Storage(format!("invalid workload spec JSON: {e}")))?;
        let actual = Sha256::digest(spec_json.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        if !actual.eq_ignore_ascii_case(spec_sha256) { return Err(AppError::Storage("runtime workload spec digest does not match spec bytes".into())); }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        let row = sqlx::query("SELECT * FROM runtime_workload WHERE workload_id=?").bind(id.as_bytes().as_slice())
            .fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(row) = row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let current = decode_record(row)?;
        if current.generation != expected_generation {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let live = current.runtime_pid.is_some() || matches!(current.observed_state, ObservedWorkloadState::Running | ObservedWorkloadState::Creating | ObservedWorkloadState::Stopping);
        if live && (desired != DesiredWorkloadState::Stopped || spec_json != current.spec_json) {
            return Err(AppError::Storage("a live or in-flight workload must be stopped and confirmed empty before changing its specification or requesting another run".into()));
        }
        let result = sqlx::query("UPDATE runtime_workload SET desired_state=?,spec_json=?,spec_sha256=?,generation=generation+1,fencing_token=fencing_token+1,restart_count=0,next_restart_at=NULL,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,lease_owner=NULL,lease_expires_at=NULL,updated_at=? WHERE workload_id=? AND generation=? AND generation<9223372036854775807 AND fencing_token<9223372036854775807")
            .bind(desired.as_str()).bind(spec_json).bind(actual).bind(now).bind(id.as_bytes().as_slice()).bind(expected_generation)
            .execute(&mut *tx).await.map_err(AppError::from)?;
        if result.rows_affected() != 1 { tx.rollback().await.map_err(AppError::from)?; return Ok(None); }
        // A still-reserved host remains responsible for stopping the existing
        // cgroup. Advance the assignment's workload generation atomically.
        sqlx::query("UPDATE runtime_workload_assignment SET workload_generation=? WHERE workload_id=? AND workload_generation=?")
            .bind(expected_generation + 1).bind(id.as_bytes().as_slice()).bind(expected_generation)
            .execute(&mut *tx).await.map_err(AppError::from)?;
        tx.commit().await.map_err(AppError::from)?;
        Ok(Some(expected_generation + 1))
    }

    /// Return a bounded page of workloads whose observed state differs from durable intent
    /// and whose lease is currently free/expired. This is a scan primitive, not authority
    /// to launch: every item must still be claimed before side effects.
    pub async fn list_runtime_workloads_due(&self, now: i64, limit: i64) -> Result<Vec<RuntimeWorkloadRecord>, AppError> {
        if !(1..=500).contains(&limit) { return Err(AppError::Storage("runtime reconciliation page size must be between 1 and 500".into())); }
        let rows = sqlx::query("SELECT * FROM runtime_workload WHERE (lease_expires_at IS NULL OR lease_expires_at<=?) AND (next_restart_at IS NULL OR next_restart_at<=?) AND ((desired_state='running' AND observed_state<>'running') OR (desired_state='stopped' AND observed_state<>'stopped')) ORDER BY updated_at ASC, workload_id ASC LIMIT ?")
            .bind(now).bind(now).bind(limit).fetch_all(&self.pool).await.map_err(AppError::from)?;
        rows.into_iter().map(decode_record).collect()
    }

    /// Atomically acquire/steal an expired reconciliation lease and mint a new fencing token.
    /// A stale reconciler cannot update observed state after another owner has claimed it.
    pub async fn claim_runtime_workload(&self, id: Uuid, owner: &str, now: i64, lease_seconds: i64) -> Result<Option<ReconcileLease>, AppError> {
        if now < 0 || owner.is_empty() || owner.len() > 256 || owner.bytes().any(|b| b.is_ascii_control()) || lease_seconds <= 0 || lease_seconds > 3600 {
            return Err(AppError::Storage("invalid runtime reconciliation lease parameters".into()));
        }
        let expires = now.checked_add(lease_seconds).ok_or_else(|| AppError::Storage("lease expiry overflow".into()))?;
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        let result = sqlx::query("UPDATE runtime_workload SET lease_owner=?, lease_expires_at=?, fencing_token=fencing_token+1, updated_at=? WHERE workload_id=? AND (lease_expires_at IS NULL OR lease_expires_at<=?) AND fencing_token<9223372036854775807")
            .bind(owner).bind(expires).bind(now).bind(id.as_bytes().as_slice()).bind(now).execute(&mut *tx).await.map_err(AppError::from)?;
        if result.rows_affected() != 1 { tx.rollback().await.map_err(AppError::from)?; return Ok(None); }
        let row = sqlx::query("SELECT * FROM runtime_workload WHERE workload_id=?").bind(id.as_bytes().as_slice()).fetch_one(&mut *tx).await.map_err(AppError::from)?;
        let workload = decode_record(row)?;
        tx.commit().await.map_err(AppError::from)?;
        Ok(Some(ReconcileLease { fencing_token: workload.fencing_token, owner: owner.to_string(), workload }))
    }

    /// Commit an observed transition only while both lease owner and fence remain current.
    pub async fn set_runtime_observed_state(&self, id: Uuid, owner: &str, fence: i64, state: ObservedWorkloadState, runtime_pid: Option<i64>, exit_code: Option<i64>, failure_code: Option<&str>, now: i64) -> Result<bool, AppError> {
        if now < 0 || fence <= 0 || runtime_pid.is_some_and(|pid| pid <= 0) || failure_code.is_some_and(|v| v.len() > 128 || v.bytes().any(|b| b.is_ascii_control())) {
            return Err(AppError::Storage("invalid runtime observation".into()));
        }
        if state == ObservedWorkloadState::Running {
            return Err(AppError::Storage("running state requires record_runtime_process_identity with boot/start-time/cgroup proof".into()));
        }
        if runtime_pid.is_some() || matches!(state, ObservedWorkloadState::Stopped | ObservedWorkloadState::Failed) {
            return Err(AppError::Storage("terminal process transitions must use clear_runtime_process_identity; running requires durable identity proof".into()));
        }
        let result = sqlx::query("UPDATE runtime_workload SET observed_state=?,exit_code=?,failure_code=?,updated_at=? WHERE workload_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>?")
            .bind(state.as_str()).bind(exit_code).bind(failure_code).bind(now).bind(id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Persist the next retry deadline and increment the durable attempt counter.
    /// The caller computes a bounded policy delay and owns the current fence.
    pub async fn schedule_runtime_restart(&self, id: Uuid, owner: &str, fence: i64, now: i64, delay_seconds: i64, failure_code: &str) -> Result<bool, AppError> {
        if owner.is_empty() || fence <= 0 || now < 0 || !(1..=86_400).contains(&delay_seconds) || failure_code.is_empty() || failure_code.len() > 128 || failure_code.bytes().any(|b| b.is_ascii_control()) {
            return Err(AppError::Storage("invalid restart schedule".into()));
        }
        let next = now.checked_add(delay_seconds).ok_or_else(|| AppError::Storage("restart deadline overflow".into()))?;
        let result = sqlx::query("UPDATE runtime_workload SET observed_state='failed',restart_count=restart_count+1,next_restart_at=?,last_exit_at=?,failure_code=?,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,updated_at=? WHERE workload_id=? AND desired_state='running' AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND restart_count<9223372036854775807 AND runtime_pid IS NULL AND launch_attempt_id IS NULL")
            .bind(next).bind(now).bind(failure_code).bind(now).bind(id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Release only the exact current lease; a stale owner cannot clear a successor's lease.
    pub async fn release_runtime_lease(&self, id: Uuid, owner: &str, fence: i64, now: i64) -> Result<bool, AppError> {
        if now < 0 || fence <= 0 || owner.is_empty() { return Err(AppError::Storage("invalid runtime lease release parameters".into())); }
        let result = sqlx::query("UPDATE runtime_workload SET lease_owner=NULL,lease_expires_at=NULL,updated_at=? WHERE workload_id=? AND lease_owner=? AND fencing_token=?")
            .bind(now).bind(id.as_bytes().as_slice()).bind(owner).bind(fence).execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }
}

pub(crate) fn decode_record(row: sqlx::sqlite::SqliteRow) -> Result<RuntimeWorkloadRecord, AppError> {
    fn uuid(bytes: Vec<u8>, field: &str) -> Result<Uuid, AppError> { Uuid::from_slice(&bytes).map_err(|_| AppError::Storage(format!("runtime workload {field} is not a 16-byte UUID"))) }
    let desired: String = row.try_get("desired_state").map_err(AppError::from)?;
    let observed: String = row.try_get("observed_state").map_err(AppError::from)?;
    let desired_state = match desired.as_str() { "running" => DesiredWorkloadState::Running, "stopped" => DesiredWorkloadState::Stopped, _ => return Err(AppError::Storage("invalid persisted desired workload state".into())) };
    let observed_state = match observed.as_str() { "unknown" => ObservedWorkloadState::Unknown, "creating" => ObservedWorkloadState::Creating, "running" => ObservedWorkloadState::Running, "stopping" => ObservedWorkloadState::Stopping, "stopped" => ObservedWorkloadState::Stopped, "failed" => ObservedWorkloadState::Failed, "orphaned" => ObservedWorkloadState::Orphaned, _ => return Err(AppError::Storage("invalid persisted observed workload state".into())) };
    Ok(RuntimeWorkloadRecord {
        workload_id: uuid(row.try_get("workload_id").map_err(AppError::from)?, "workload_id")?, tenant_id: uuid(row.try_get("tenant_id").map_err(AppError::from)?, "tenant_id")?,
        app_id: uuid(row.try_get("app_id").map_err(AppError::from)?, "app_id")?, deployment_id: uuid(row.try_get("deployment_id").map_err(AppError::from)?, "deployment_id")?,
        host_id: row.try_get::<Option<Vec<u8>>,_>("host_id").map_err(AppError::from)?.map(|v| uuid(v,"host_id")).transpose()?, desired_state, observed_state,
        generation: row.try_get("generation").map_err(AppError::from)?, fencing_token: row.try_get("fencing_token").map_err(AppError::from)?,
        spec_json: row.try_get("spec_json").map_err(AppError::from)?, spec_sha256: row.try_get("spec_sha256").map_err(AppError::from)?, cgroup_name: row.try_get("cgroup_name").map_err(AppError::from)?,
        runtime_pid: row.try_get("runtime_pid").map_err(AppError::from)?, runtime_start_time: row.try_get("runtime_start_time").map_err(AppError::from)?,
        runtime_boot_id: row.try_get("runtime_boot_id").map_err(AppError::from)?, runtime_pid_namespace_inode: row.try_get("runtime_pid_namespace_inode").map_err(AppError::from)?,
        restart_count: row.try_get("restart_count").map_err(AppError::from)?, next_restart_at: row.try_get("next_restart_at").map_err(AppError::from)?,
        last_exit_at: row.try_get("last_exit_at").map_err(AppError::from)?,
        launch_attempt_id: row.try_get("launch_attempt_id").map_err(AppError::from)?,
        launch_attempt_boot_id: row.try_get("launch_attempt_boot_id").map_err(AppError::from)?,
        launch_attempt_generation: row.try_get("launch_attempt_generation").map_err(AppError::from)?,
        launch_attempt_fence: row.try_get("launch_attempt_fence").map_err(AppError::from)?,
        launch_started_at: row.try_get("launch_started_at").map_err(AppError::from)?,
        exit_code: row.try_get("exit_code").map_err(AppError::from)?, failure_code: row.try_get("failure_code").map_err(AppError::from)?,
        lease_owner: row.try_get("lease_owner").map_err(AppError::from)?, lease_expires_at: row.try_get("lease_expires_at").map_err(AppError::from)?, created_at: row.try_get("created_at").map_err(AppError::from)?, updated_at: row.try_get("updated_at").map_err(AppError::from)?,
    })
}
