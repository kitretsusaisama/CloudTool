//! Trusted runtime-host inventory and transactional workload admission (P10.02).
//!
//! Enrollment identity must be authenticated by the caller (for example, an
//! mTLS-bound host certificate). This adapter persists that identity; it does
//! not establish trust from a self-asserted JSON host report.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use sovereign_core::error::AppError;
use sovereign_runtime_api::{IsolationClass, WorkloadSpec};

use crate::SqliteState;
use crate::workload_registry::{decode_record, RuntimeWorkloadRecord};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeHostStatus { Active, Draining, Offline, Quarantined }
impl RuntimeHostStatus {
    fn as_str(self) -> &'static str { match self { Self::Active => "active", Self::Draining => "draining", Self::Offline => "offline", Self::Quarantined => "quarantined" } }
}

/// Attested host inventory supplied by the authenticated enrollment boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeHostRegistration {
    pub host_id: Uuid,
    /// SHA-256 fingerprint of the host's enrolled identity key (lowercase hex).
    pub node_identity: String,
    /// `/proc/sys/kernel/random/boot_id` from this host boot.
    pub boot_id: String,
    /// OCI architecture name, such as `amd64` or `arm64`.
    pub architecture: String,
    pub agent_version: String,
    /// Allocatable capacity, excluding the host OS and runtime reserve.
    pub cpu_capacity_millis: i64,
    pub memory_capacity_bytes: i64,
    pub pids_capacity: i64,
    pub controllers: BTreeSet<String>,
    /// Capability keys are stable machine identifiers, not human descriptions.
    pub capabilities: BTreeSet<String>,
    pub isolation_classes: BTreeSet<String>,
    pub labels: BTreeMap<String, String>,
}

/// Persisted runtime host record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeHostRecord {
    pub host_id: Uuid,
    pub node_identity: String,
    pub boot_id: String,
    pub status: RuntimeHostStatus,
    pub architecture: String,
    pub agent_version: String,
    pub cpu_capacity_millis: i64,
    pub memory_capacity_bytes: i64,
    pub pids_capacity: i64,
    pub controllers: BTreeSet<String>,
    pub capabilities: BTreeSet<String>,
    pub isolation_classes: BTreeSet<String>,
    pub labels: BTreeMap<String, String>,
    pub host_generation: i64,
    pub heartbeat_at: i64,
}

/// Resource reservation and durable host assignment for a workload generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeWorkloadAssignment {
    pub workload_id: Uuid,
    pub host_id: Uuid,
    pub workload_generation: i64,
    pub host_generation: i64,
    pub cpu_millis: i64,
    pub memory_bytes: i64,
    pub pids_count: i64,
    pub assigned_at: i64,
}



/// Fenced authorization to stop the workload on its current host assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeStopPermit {
    pub workload_id: Uuid,
    pub workload_generation: i64,
    pub fencing_token: i64,
    pub host_id: Uuid,
    pub host_generation: i64,
    pub host_boot_id: String,
    pub cgroup_name: String,
    pub spec_json: String,
    pub spec_sha256: String,
}

/// Write-ahead permission to prepare one workload generation on one enrolled
/// host incarnation. A bare workload UUID or cgroup name is not a launch grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLaunchPermit {
    pub workload_id: Uuid,
    pub attempt_id: Uuid,
    pub workload_generation: i64,
    pub fencing_token: i64,
    pub host_id: Uuid,
    pub host_generation: i64,
    pub host_boot_id: String,
    pub cgroup_name: String,
    pub spec_json: String,
    pub spec_sha256: String,
    pub issued_at: i64,
}

impl SqliteState {
    /// Enroll/update a host after the caller has authenticated its enrolled key.
    /// A changed boot ID increments host_generation and invalidates old leases.
    pub async fn register_runtime_host(&self, input: RuntimeHostRegistration, now: i64) -> Result<RuntimeHostRecord, AppError> {
        validate_host_registration(&input, now)?;
        let controllers = serde_json::to_string(&input.controllers).map_err(|e| AppError::Storage(format!("encode host controllers: {e}")))?;
        let capabilities = serde_json::to_string(&input.capabilities).map_err(|e| AppError::Storage(format!("encode host capabilities: {e}")))?;
        let isolation = serde_json::to_string(&input.isolation_classes).map_err(|e| AppError::Storage(format!("encode host isolation classes: {e}")))?;
        let labels = serde_json::to_string(&input.labels).map_err(|e| AppError::Storage(format!("encode host labels: {e}")))?;
        let result = sqlx::query("INSERT INTO runtime_host (host_id,node_identity,boot_id,status,architecture,agent_version,cpu_capacity_millis,memory_capacity_bytes,pids_capacity,controllers_json,capabilities_json,isolation_classes_json,labels_json,host_generation,heartbeat_at,created_at,updated_at) VALUES (?,?,?,'active',?,?,?,?,?,?,?,?,?,1,?,?,?) ON CONFLICT(host_id) DO UPDATE SET boot_id=excluded.boot_id,status=runtime_host.status,architecture=excluded.architecture,agent_version=excluded.agent_version,cpu_capacity_millis=excluded.cpu_capacity_millis,memory_capacity_bytes=excluded.memory_capacity_bytes,pids_capacity=excluded.pids_capacity,controllers_json=excluded.controllers_json,capabilities_json=excluded.capabilities_json,isolation_classes_json=excluded.isolation_classes_json,labels_json=excluded.labels_json,host_generation=CASE WHEN runtime_host.boot_id<>excluded.boot_id THEN runtime_host.host_generation+1 ELSE runtime_host.host_generation END,heartbeat_at=excluded.heartbeat_at,updated_at=excluded.updated_at WHERE runtime_host.node_identity=excluded.node_identity AND (runtime_host.boot_id=excluded.boot_id OR runtime_host.host_generation<9223372036854775807)")
            .bind(input.host_id.as_bytes().as_slice()).bind(&input.node_identity).bind(input.boot_id.to_ascii_lowercase()).bind(&input.architecture).bind(&input.agent_version)
            .bind(input.cpu_capacity_millis).bind(input.memory_capacity_bytes).bind(input.pids_capacity).bind(controllers).bind(capabilities).bind(isolation).bind(labels)
            .bind(now).bind(now).bind(now).execute(&self.pool).await.map_err(|e| AppError::Storage(format!("register runtime host: {e}")))?;
        if result.rows_affected() != 1 {
            return Err(AppError::Storage("host enrollment identity conflicts with an existing host ID".into()));
        }
        self.get_runtime_host(input.host_id).await?.ok_or_else(|| AppError::Storage("runtime host disappeared after enrollment".into()))
    }

    /// Read one registered host.
    pub async fn get_runtime_host(&self, host_id: Uuid) -> Result<Option<RuntimeHostRecord>, AppError> {
        let row = sqlx::query("SELECT * FROM runtime_host WHERE host_id=?").bind(host_id.as_bytes().as_slice()).fetch_optional(&self.pool).await.map_err(AppError::from)?;
        row.map(decode_host).transpose()
    }

    /// Refresh a host heartbeat only when its enrolled identity, boot ID and
    /// host-generation fence still match. Delayed heartbeats from an old boot
    /// cannot resurrect the prior host incarnation.
    pub async fn heartbeat_runtime_host(&self, host_id: Uuid, node_identity: &str, boot_id: &str, host_generation: i64, now: i64) -> Result<bool, AppError> {
        if now < 0 || host_generation <= 0 || !valid_fingerprint(node_identity) || !valid_boot_id(boot_id) {
            return Err(AppError::Storage("invalid host heartbeat identity or timestamp".into()));
        }
        let result = sqlx::query("UPDATE runtime_host SET heartbeat_at=?,updated_at=? WHERE host_id=? AND node_identity=? AND boot_id=? AND host_generation=? AND status IN ('active','draining') AND heartbeat_at<=?")
            .bind(now).bind(now).bind(host_id.as_bytes().as_slice()).bind(node_identity).bind(boot_id.to_ascii_lowercase()).bind(host_generation).bind(now)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Move a host into a non-admitting state using its current generation fence.
    pub async fn set_runtime_host_status(&self, host_id: Uuid, host_generation: i64, status: RuntimeHostStatus, now: i64) -> Result<bool, AppError> {
        if now < 0 || host_generation <= 0 { return Err(AppError::Storage("invalid host status update".into())); }
        let result = sqlx::query("UPDATE runtime_host SET status=?,updated_at=? WHERE host_id=? AND host_generation=?")
            .bind(status.as_str()).bind(now).bind(host_id.as_bytes().as_slice()).bind(host_generation)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Atomically check host compatibility/capacity and reserve resources for a
    /// workload generation. This is admission, not process launch. The workload
    /// must have no persisted runtime PID before it can move to another host.
    pub async fn admit_runtime_workload(&self, workload_id: Uuid, expected_generation: i64, host_id: Uuid, now: i64, heartbeat_ttl_seconds: i64) -> Result<Option<RuntimeWorkloadAssignment>, AppError> {
        if expected_generation <= 0 || now < 0 || !(5..=300).contains(&heartbeat_ttl_seconds) {
            return Err(AppError::Storage("invalid workload admission parameters".into()));
        }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        let workload_row = sqlx::query("SELECT * FROM runtime_workload WHERE workload_id=?").bind(workload_id.as_bytes().as_slice()).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(workload_row) = workload_row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let workload = decode_record(workload_row)?;
        if workload.generation != expected_generation || workload.desired_state != crate::workload_registry::DesiredWorkloadState::Running || workload.runtime_pid.is_some()
            || matches!(workload.observed_state, crate::workload_registry::ObservedWorkloadState::Running | crate::workload_registry::ObservedWorkloadState::Creating | crate::workload_registry::ObservedWorkloadState::Stopping) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let actual_digest = sha256_hex(workload.spec_json.as_bytes());
        if !actual_digest.eq_ignore_ascii_case(&workload.spec_sha256) {
            return Err(AppError::Storage("persisted workload specification digest mismatch; refusing host admission".into()));
        }
        let spec: WorkloadSpec = serde_json::from_str(&workload.spec_json).map_err(|e| AppError::Storage(format!("persisted workload spec cannot be decoded: {e}")))?;
        spec.validate().map_err(|errors| AppError::Storage(format!("persisted workload spec failed validation: {}", errors.join("; "))))?;
        if spec.workload_id != workload.workload_id || spec.tenant_id != workload.tenant_id || spec.app_id != workload.app_id || spec.deployment_id != workload.deployment_id {
            return Err(AppError::Storage("persisted workload spec identity does not match registry ownership".into()));
        }
        // Never silently migrate a workload while an old host assignment is
        // still reserved. The old host must first prove the workload stopped
        // and release its assignment under the stop/recovery workflow.
        let prior_assignment = sqlx::query("SELECT host_id FROM runtime_workload_assignment WHERE workload_id=?")
            .bind(workload_id.as_bytes().as_slice()).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        if let Some(row) = prior_assignment {
            let prior_host: Vec<u8> = row.try_get(0).map_err(AppError::from)?;
            if prior_host.as_slice() != host_id.as_bytes() {
                tx.rollback().await.map_err(AppError::from)?;
                return Ok(None);
            }
        }
        let host_row = sqlx::query("SELECT * FROM runtime_host WHERE host_id=?").bind(host_id.as_bytes().as_slice()).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(host_row) = host_row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let host = decode_host(host_row)?;
        let oldest_heartbeat = now.saturating_sub(heartbeat_ttl_seconds);
        if host.status != RuntimeHostStatus::Active || host.heartbeat_at < oldest_heartbeat || host.heartbeat_at > now
            || host.architecture != spec.image.architecture || !host_supports_workload(&host, &spec) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let (cpu_millis, memory_bytes, pids_count) = workload_reservation(&spec)?;
        let usage = sqlx::query("SELECT COALESCE(SUM(cpu_millis),0),COALESCE(SUM(memory_bytes),0),COALESCE(SUM(pids_count),0) FROM runtime_workload_assignment WHERE host_id=? AND workload_id<>?")
            .bind(host_id.as_bytes().as_slice()).bind(workload_id.as_bytes().as_slice()).fetch_one(&mut *tx).await.map_err(AppError::from)?;
        let used_cpu: i64 = usage.try_get(0).map_err(AppError::from)?;
        let used_memory: i64 = usage.try_get(1).map_err(AppError::from)?;
        let used_pids: i64 = usage.try_get(2).map_err(AppError::from)?;
        if used_cpu.checked_add(cpu_millis).is_none_or(|v| v > host.cpu_capacity_millis)
            || used_memory.checked_add(memory_bytes).is_none_or(|v| v > host.memory_capacity_bytes)
            || used_pids.checked_add(pids_count).is_none_or(|v| v > host.pids_capacity) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let assignment = RuntimeWorkloadAssignment { workload_id, host_id, workload_generation: expected_generation, host_generation: host.host_generation, cpu_millis, memory_bytes, pids_count, assigned_at: now };
        sqlx::query("INSERT INTO runtime_workload_assignment (workload_id,host_id,workload_generation,host_generation,cpu_millis,memory_bytes,pids_count,assigned_at) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(workload_id) DO UPDATE SET host_id=excluded.host_id,workload_generation=excluded.workload_generation,host_generation=excluded.host_generation,cpu_millis=excluded.cpu_millis,memory_bytes=excluded.memory_bytes,pids_count=excluded.pids_count,assigned_at=excluded.assigned_at")
            .bind(workload_id.as_bytes().as_slice()).bind(host_id.as_bytes().as_slice()).bind(expected_generation).bind(host.host_generation).bind(cpu_millis).bind(memory_bytes).bind(pids_count).bind(now)
            .execute(&mut *tx).await.map_err(AppError::from)?;
        let updated = sqlx::query("UPDATE runtime_workload SET host_id=?,fencing_token=fencing_token+1,lease_owner=NULL,lease_expires_at=NULL,updated_at=? WHERE workload_id=? AND generation=? AND runtime_pid IS NULL AND fencing_token<9223372036854775807")
            .bind(host_id.as_bytes().as_slice()).bind(now).bind(workload_id.as_bytes().as_slice()).bind(expected_generation)
            .execute(&mut *tx).await.map_err(AppError::from)?;
        if updated.rows_affected() != 1 {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Some(assignment))
    }

    /// Persist a write-ahead launch attempt under the current workload lease,
    /// generation, host generation and boot identity. Repeating the same
    /// attempt is idempotent; another attempt requires a newer fencing token.
    pub async fn prepare_runtime_launch(
        &self,
        workload_id: Uuid,
        owner: &str,
        fence: i64,
        attempt_id: Uuid,
        host_id: Uuid,
        host_generation: i64,
        now: i64,
        heartbeat_ttl_seconds: i64,
    ) -> Result<Option<RuntimeLaunchPermit>, AppError> {
        if owner.is_empty() || owner.len() > 256 || owner.bytes().any(|b| b.is_ascii_control())
            || fence <= 0 || attempt_id.is_nil() || host_generation <= 0 || now < 0
            || !(5..=300).contains(&heartbeat_ttl_seconds) {
            return Err(AppError::Storage("invalid runtime launch authorization".into()));
        }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        let workload_row = sqlx::query("SELECT * FROM runtime_workload WHERE workload_id=?")
            .bind(workload_id.as_bytes().as_slice()).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(workload_row) = workload_row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let workload = decode_record(workload_row)?;
        let attempt = attempt_id.to_string();
        if workload.desired_state != crate::workload_registry::DesiredWorkloadState::Running
            || workload.runtime_pid.is_some() || workload.host_id != Some(host_id)
            || workload.lease_owner.as_deref() != Some(owner) || workload.fencing_token != fence
            || workload.lease_expires_at.is_none_or(|expires| expires <= now)
            || workload.launch_attempt_fence.is_some_and(|prior| prior > fence)
            || (workload.launch_attempt_fence == Some(fence) && workload.launch_attempt_id.as_deref() != Some(attempt.as_str()))
            || (workload.observed_state == crate::workload_registry::ObservedWorkloadState::Creating
                && workload.launch_attempt_id.as_deref().is_some_and(|prior| prior != attempt.as_str())) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        if workload.cgroup_name != format!("workload-{}", workload_id.simple()) {
            return Err(AppError::Storage("persisted cgroup identity does not match workload UUID".into()));
        }
        let digest = sha256_hex(workload.spec_json.as_bytes());
        if !digest.eq_ignore_ascii_case(&workload.spec_sha256) {
            return Err(AppError::Storage("persisted workload specification digest mismatch".into()));
        }
        let spec: WorkloadSpec = serde_json::from_str(&workload.spec_json).map_err(|e| AppError::Storage(format!("persisted workload spec cannot be decoded: {e}")))?;
        spec.validate().map_err(|errors| AppError::Storage(format!("persisted workload spec failed validation: {}", errors.join("; "))))?;
        if spec.workload_id != workload_id || spec.tenant_id != workload.tenant_id || spec.app_id != workload.app_id || spec.deployment_id != workload.deployment_id {
            return Err(AppError::Storage("launch spec owner identity differs from durable registry".into()));
        }
        let assignment_row = sqlx::query("SELECT * FROM runtime_workload_assignment WHERE workload_id=? AND host_id=? AND workload_generation=? AND host_generation=?")
            .bind(workload_id.as_bytes().as_slice()).bind(host_id.as_bytes().as_slice()).bind(workload.generation).bind(host_generation)
            .fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(assignment_row) = assignment_row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let assignment = decode_assignment(assignment_row)?;
        let host_row = sqlx::query("SELECT * FROM runtime_host WHERE host_id=? AND host_generation=?")
            .bind(host_id.as_bytes().as_slice()).bind(host_generation).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(host_row) = host_row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let host = decode_host(host_row)?;
        if host.status != RuntimeHostStatus::Active || host.heartbeat_at > now || now.saturating_sub(host.heartbeat_at) > heartbeat_ttl_seconds
            || host.architecture != spec.image.architecture || !host_supports_workload(&host, &spec) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let (required_cpu, required_memory, required_pids) = workload_reservation(&spec)?;
        if assignment.cpu_millis != required_cpu || assignment.memory_bytes != required_memory || assignment.pids_count != required_pids {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let totals = sqlx::query("SELECT COALESCE(SUM(cpu_millis),0),COALESCE(SUM(memory_bytes),0),COALESCE(SUM(pids_count),0) FROM runtime_workload_assignment WHERE host_id=?")
            .bind(host_id.as_bytes().as_slice()).fetch_one(&mut *tx).await.map_err(AppError::from)?;
        let total_cpu: i64 = totals.try_get(0).map_err(AppError::from)?;
        let total_memory: i64 = totals.try_get(1).map_err(AppError::from)?;
        let total_pids: i64 = totals.try_get(2).map_err(AppError::from)?;
        if total_cpu > host.cpu_capacity_millis || total_memory > host.memory_capacity_bytes || total_pids > host.pids_capacity {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let update = sqlx::query("UPDATE runtime_workload SET observed_state='creating',launch_attempt_id=?,launch_attempt_generation=?,launch_attempt_fence=?,launch_started_at=?,launch_attempt_boot_id=?,updated_at=? WHERE workload_id=? AND generation=? AND desired_state='running' AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND runtime_pid IS NULL AND (launch_attempt_id IS NULL OR launch_attempt_fence<? OR (launch_attempt_id=? AND launch_attempt_generation=? AND launch_attempt_fence<=?))")
            .bind(&attempt).bind(workload.generation).bind(fence).bind(now).bind(&host.boot_id).bind(now)
            .bind(workload_id.as_bytes().as_slice()).bind(workload.generation).bind(host_id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .bind(fence).bind(&attempt).bind(workload.generation).bind(fence)
            .execute(&mut *tx).await.map_err(AppError::from)?;
        if update.rows_affected() != 1 { tx.rollback().await.map_err(AppError::from)?; return Ok(None); }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Some(RuntimeLaunchPermit {
            workload_id, attempt_id, workload_generation: assignment.workload_generation,
            fencing_token: fence, host_id, host_generation, host_boot_id: host.boot_id,
            cgroup_name: workload.cgroup_name, spec_json: workload.spec_json,
            spec_sha256: workload.spec_sha256, issued_at: now,
        }))
    }

    /// Authorize a stop only for a durable stopped intent, its current host
    /// assignment, and a non-expired owner/fencing lease.
    pub async fn prepare_runtime_stop(
        &self,
        workload_id: Uuid,
        owner: &str,
        fence: i64,
        host_id: Uuid,
        host_generation: i64,
        now: i64,
        heartbeat_ttl_seconds: i64,
    ) -> Result<Option<RuntimeStopPermit>, AppError> {
        if owner.is_empty() || owner.len() > 256 || owner.bytes().any(|b| b.is_ascii_control())
            || fence <= 0 || host_generation <= 0 || now < 0 || !(5..=300).contains(&heartbeat_ttl_seconds) {
            return Err(AppError::Storage("invalid runtime stop authorization".into()));
        }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        let row = sqlx::query("SELECT * FROM runtime_workload WHERE workload_id=?")
            .bind(workload_id.as_bytes().as_slice()).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(row) = row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let workload = decode_record(row)?;
        if workload.desired_state != crate::workload_registry::DesiredWorkloadState::Stopped
            || workload.host_id != Some(host_id) || workload.lease_owner.as_deref() != Some(owner)
            || workload.fencing_token != fence || workload.lease_expires_at.is_none_or(|expiry| expiry <= now)
            || workload.cgroup_name != format!("workload-{}", workload_id.simple()) {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let assignment = sqlx::query("SELECT 1 FROM runtime_workload_assignment WHERE workload_id=? AND host_id=? AND workload_generation=? AND host_generation=?")
            .bind(workload_id.as_bytes().as_slice()).bind(host_id.as_bytes().as_slice()).bind(workload.generation).bind(host_generation)
            .fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        if assignment.is_none() { tx.rollback().await.map_err(AppError::from)?; return Ok(None); }
        let host_row = sqlx::query("SELECT * FROM runtime_host WHERE host_id=? AND host_generation=?")
            .bind(host_id.as_bytes().as_slice()).bind(host_generation).fetch_optional(&mut *tx).await.map_err(AppError::from)?;
        let Some(host_row) = host_row else { tx.rollback().await.map_err(AppError::from)?; return Ok(None); };
        let host = decode_host(host_row)?;
        if !matches!(host.status, RuntimeHostStatus::Active | RuntimeHostStatus::Draining)
            || host.heartbeat_at > now || now.saturating_sub(host.heartbeat_at) > heartbeat_ttl_seconds {
            tx.rollback().await.map_err(AppError::from)?;
            return Ok(None);
        }
        let digest = sha256_hex(workload.spec_json.as_bytes());
        if !digest.eq_ignore_ascii_case(&workload.spec_sha256) {
            return Err(AppError::Storage("persisted workload specification digest mismatch".into()));
        }
        let result = sqlx::query("UPDATE runtime_workload SET observed_state='stopping',updated_at=? WHERE workload_id=? AND desired_state='stopped' AND generation=? AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>?")
            .bind(now).bind(workload_id.as_bytes().as_slice()).bind(workload.generation).bind(host_id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .execute(&mut *tx).await.map_err(AppError::from)?;
        if result.rows_affected() != 1 { tx.rollback().await.map_err(AppError::from)?; return Ok(None); }
        tx.commit().await.map_err(AppError::from)?;
        Ok(Some(RuntimeStopPermit {
            workload_id, workload_generation: workload.generation, fencing_token: fence,
            host_id, host_generation, host_boot_id: host.boot_id,
            cgroup_name: workload.cgroup_name, spec_json: workload.spec_json, spec_sha256: workload.spec_sha256,
        }))
    }

    /// Read the authoritative reservation for a workload.
    pub async fn get_runtime_workload_assignment(&self, workload_id: Uuid) -> Result<Option<RuntimeWorkloadAssignment>, AppError> {
        let row = sqlx::query("SELECT * FROM runtime_workload_assignment WHERE workload_id=?").bind(workload_id.as_bytes().as_slice()).fetch_optional(&self.pool).await.map_err(AppError::from)?;
        row.map(decode_assignment).transpose()
    }

    /// Persist a process identity and transition to running in one fenced update.
    /// The host incarnation must still match the assignment's generation and boot.
    pub async fn record_runtime_process_identity(&self, workload_id: Uuid, owner: &str, fence: i64, attempt_id: Uuid, host_id: Uuid, host_generation: i64, pid: i64, start_time_ticks: i64, boot_id: &str, pid_namespace_inode: i64, now: i64) -> Result<bool, AppError> {
        if owner.is_empty() || owner.len() > 256 || fence <= 0 || attempt_id.is_nil() || host_generation <= 0 || pid <= 0 || start_time_ticks <= 0 || pid_namespace_inode <= 0 || now < 0 || !valid_boot_id(boot_id) {
            return Err(AppError::Storage("invalid durable process identity".into()));
        }
        let result = sqlx::query("UPDATE runtime_workload SET observed_state='running',runtime_pid=?,runtime_start_time=?,runtime_boot_id=?,runtime_pid_namespace_inode=?,failure_code=NULL,updated_at=? WHERE workload_id=? AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND EXISTS (SELECT 1 FROM runtime_host h WHERE h.host_id=? AND h.host_generation=? AND h.boot_id=? AND h.status IN ('active','draining')) AND launch_attempt_id=? AND launch_attempt_generation=generation AND launch_attempt_fence=? AND launch_attempt_boot_id=? AND EXISTS (SELECT 1 FROM runtime_workload_assignment a WHERE a.workload_id=runtime_workload.workload_id AND a.host_id=? AND a.host_generation=? AND a.workload_generation=runtime_workload.generation)")
            .bind(pid).bind(start_time_ticks).bind(boot_id.to_ascii_lowercase()).bind(pid_namespace_inode).bind(now)
            .bind(workload_id.as_bytes().as_slice()).bind(host_id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .bind(host_id.as_bytes().as_slice()).bind(host_generation).bind(boot_id.to_ascii_lowercase())
            .bind(attempt_id.to_string()).bind(fence).bind(boot_id.to_ascii_lowercase())
            .bind(host_id.as_bytes().as_slice()).bind(host_generation)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Atomically close a write-ahead launch attempt after the host agent has
    /// verified that its exact UUID-derived cgroup is empty. The boolean is a
    /// trust-boundary assertion: callers must obtain it from the enrolled host
    /// agent, never infer it from a missing PID or a timeout.
    pub async fn abort_runtime_launch_attempt(
        &self,
        workload_id: Uuid,
        owner: &str,
        fence: i64,
        attempt_id: Uuid,
        workload_generation: i64,
        host_id: Uuid,
        host_generation: i64,
        host_boot_id: &str,
        now: i64,
        retry_delay_seconds: i64,
        failure_code: &str,
        cgroup_empty_verified: bool,
    ) -> Result<bool, AppError> {
        if !cgroup_empty_verified {
            return Err(AppError::Storage("cannot abort launch without verified empty workload cgroup".into()));
        }
        if owner.is_empty() || owner.len() > 256 || owner.bytes().any(|b| b.is_ascii_control())
            || fence <= 0 || attempt_id.is_nil() || workload_generation <= 0 || host_generation <= 0 || now < 0 || !valid_boot_id(host_boot_id)
            || !(1..=86_400).contains(&retry_delay_seconds) || failure_code.is_empty()
            || failure_code.len() > 128 || failure_code.bytes().any(|b| b.is_ascii_control()) {
            return Err(AppError::Storage("invalid launch-abort parameters".into()));
        }
        let next = now.checked_add(retry_delay_seconds).ok_or_else(|| AppError::Storage("launch retry deadline overflow".into()))?;
        let result = sqlx::query("UPDATE runtime_workload SET observed_state='failed',runtime_pid=NULL,runtime_start_time=NULL,runtime_boot_id=NULL,runtime_pid_namespace_inode=NULL,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,restart_count=restart_count+1,next_restart_at=?,last_exit_at=?,failure_code=?,updated_at=? WHERE workload_id=? AND desired_state='running' AND generation=? AND launch_attempt_generation=? AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND launch_attempt_id=? AND launch_attempt_fence=? AND launch_attempt_boot_id=? AND runtime_pid IS NULL AND restart_count<9223372036854775807 AND EXISTS (SELECT 1 FROM runtime_host h WHERE h.host_id=? AND h.host_generation=? AND h.boot_id=? AND h.status IN ('active','draining')) AND EXISTS (SELECT 1 FROM runtime_workload_assignment a WHERE a.workload_id=runtime_workload.workload_id AND a.host_id=? AND a.host_generation=?)")
            .bind(next).bind(now).bind(failure_code).bind(now)
            .bind(workload_id.as_bytes().as_slice()).bind(workload_generation).bind(workload_generation)
            .bind(host_id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .bind(attempt_id.to_string()).bind(fence).bind(host_boot_id.to_ascii_lowercase())
            .bind(host_id.as_bytes().as_slice()).bind(host_generation).bind(host_boot_id.to_ascii_lowercase())
            .bind(host_id.as_bytes().as_slice()).bind(host_generation)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Clear process identity after a verified exit, under the current lease fence.
    pub async fn clear_runtime_process_identity(&self, workload_id: Uuid, owner: &str, fence: i64, observed: crate::workload_registry::ObservedWorkloadState, exit_code: Option<i64>, failure_code: Option<&str>, now: i64) -> Result<bool, AppError> {
        if owner.is_empty() || fence <= 0 || now < 0
            || !matches!(observed, crate::workload_registry::ObservedWorkloadState::Stopped | crate::workload_registry::ObservedWorkloadState::Failed) {
            return Err(AppError::Storage("invalid process identity clear transition".into()));
        }
        let desired = if observed == crate::workload_registry::ObservedWorkloadState::Stopped { "stopped" } else { "running" };
        let result = sqlx::query("UPDATE runtime_workload SET observed_state=?,runtime_pid=NULL,runtime_start_time=NULL,runtime_boot_id=NULL,runtime_pid_namespace_inode=NULL,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,exit_code=?,failure_code=?,last_exit_at=?,updated_at=? WHERE workload_id=? AND desired_state=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>?")
            .bind(observed.as_str()).bind(exit_code).bind(failure_code).bind(now).bind(now).bind(workload_id.as_bytes().as_slice()).bind(desired).bind(owner).bind(fence).bind(now)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// Clear a persisted process identity only after proving it belongs to an
    /// earlier host boot. A missing PID, mismatched cgroup, or inaccessible procfs
    /// is not sufficient evidence; the host agent must perform the comparison.
    pub async fn clear_identity_after_host_reboot(&self, workload_id: Uuid, owner: &str, fence: i64, host_id: Uuid, current_boot_id: &str, host_generation: i64, now: i64) -> Result<bool, AppError> {
        if owner.is_empty() || fence <= 0 || host_generation <= 0 || now < 0 || !valid_boot_id(current_boot_id) {
            return Err(AppError::Storage("invalid boot-recovery identity".into()));
        }
        let result = sqlx::query("UPDATE runtime_workload SET observed_state=CASE WHEN desired_state='stopped' THEN 'stopped' ELSE 'orphaned' END,runtime_pid=NULL,runtime_start_time=NULL,runtime_boot_id=NULL,runtime_pid_namespace_inode=NULL,launch_attempt_id=NULL,launch_attempt_generation=NULL,launch_attempt_fence=NULL,launch_started_at=NULL,launch_attempt_boot_id=NULL,fencing_token=fencing_token+1,lease_owner=NULL,lease_expires_at=NULL,updated_at=? WHERE workload_id=? AND host_id=? AND lease_owner=? AND fencing_token=? AND lease_expires_at>? AND ((runtime_boot_id IS NOT NULL AND runtime_boot_id<>?) OR (launch_attempt_boot_id IS NOT NULL AND launch_attempt_boot_id<>?)) AND EXISTS (SELECT 1 FROM runtime_host h WHERE h.host_id=? AND h.boot_id=? AND h.host_generation=?) AND fencing_token<9223372036854775807")
            .bind(now).bind(workload_id.as_bytes().as_slice()).bind(host_id.as_bytes().as_slice()).bind(owner).bind(fence).bind(now)
            .bind(current_boot_id.to_ascii_lowercase()).bind(current_boot_id.to_ascii_lowercase()).bind(host_id.as_bytes().as_slice()).bind(current_boot_id.to_ascii_lowercase()).bind(host_generation)
            .execute(&self.pool).await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }

    /// List assigned workloads for boot recovery. This returns durable intent,
    /// never an instruction to launch; each result still requires a fresh lease.
    pub async fn list_runtime_workloads_for_host(&self, host_id: Uuid, limit: i64) -> Result<Vec<RuntimeWorkloadRecord>, AppError> {
        if !(1..=500).contains(&limit) { return Err(AppError::Storage("host recovery page size must be between 1 and 500".into())); }
        let rows = sqlx::query("SELECT w.* FROM runtime_workload w JOIN runtime_workload_assignment a ON a.workload_id=w.workload_id WHERE a.host_id=? ORDER BY w.updated_at ASC,w.workload_id ASC LIMIT ?")
            .bind(host_id.as_bytes().as_slice()).bind(limit).fetch_all(&self.pool).await.map_err(AppError::from)?;
        rows.into_iter().map(decode_record).collect()
    }

    /// Release an assignment only after the runtime has verified no process is
    /// present and the durable observation is stopped or failed.
    pub async fn release_runtime_workload_assignment(&self, workload_id: Uuid, host_id: Uuid, now: i64) -> Result<bool, AppError> {
        if now < 0 { return Err(AppError::Storage("invalid assignment release timestamp".into())); }
        let mut tx = self.pool.begin().await.map_err(AppError::from)?;
        let result = sqlx::query("DELETE FROM runtime_workload_assignment WHERE workload_id=? AND host_id=? AND EXISTS (SELECT 1 FROM runtime_workload w WHERE w.workload_id=runtime_workload_assignment.workload_id AND w.runtime_pid IS NULL AND w.observed_state IN ('stopped','failed'))")
            .bind(workload_id.as_bytes().as_slice()).bind(host_id.as_bytes().as_slice()).execute(&mut *tx).await.map_err(AppError::from)?;
        if result.rows_affected() == 1 {
            sqlx::query("UPDATE runtime_workload SET host_id=NULL,updated_at=? WHERE workload_id=? AND runtime_pid IS NULL AND observed_state IN ('stopped','failed')")
                .bind(now).bind(workload_id.as_bytes().as_slice()).execute(&mut *tx).await.map_err(AppError::from)?;
        }
        tx.commit().await.map_err(AppError::from)?;
        Ok(result.rows_affected() == 1)
    }
}

fn validate_host_registration(input: &RuntimeHostRegistration, now: i64) -> Result<(), AppError> {
    if input.host_id.is_nil() || now < 0 || !valid_fingerprint(&input.node_identity) || !valid_boot_id(&input.boot_id)
        || !matches!(input.architecture.as_str(), "amd64" | "arm64" | "386" | "arm" | "ppc64le" | "s390x" | "riscv64")
        || input.agent_version.is_empty() || input.agent_version.len() > 64 || input.agent_version.bytes().any(|b| b.is_ascii_control())
        || input.cpu_capacity_millis <= 0 || input.memory_capacity_bytes <= 0 || input.pids_capacity <= 0 {
        return Err(AppError::Storage("invalid runtime host enrollment record".into()));
    }
    for token in input.controllers.iter().chain(input.capabilities.iter()).chain(input.isolation_classes.iter()) {
        if token.is_empty() || token.len() > 64 || !token.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.' || b == b'-') {
            return Err(AppError::Storage("host controller/capability identifiers must be canonical tokens".into()));
        }
    }
    if !["cpu", "memory", "pids"].iter().all(|name| input.controllers.contains(*name)) {
        return Err(AppError::Storage("host enrollment must advertise cpu, memory and pids controllers".into()));
    }
    if input.labels.len() > 128 || input.labels.iter().any(|(k,v)| k.is_empty() || k.len() > 64 || v.len() > 256 || k.bytes().chain(v.bytes()).any(|b| b.is_ascii_control())) {
        return Err(AppError::Storage("host labels exceed safe limits".into()));
    }
    Ok(())
}

fn workload_reservation(spec: &WorkloadSpec) -> Result<(i64, i64, i64), AppError> {
    let quota = spec.resources.cpu_quota_us.ok_or_else(|| AppError::Storage("workload has no bounded CPU quota".into()))?;
    let period = spec.resources.cpu_period_us;
    if period == 0 { return Err(AppError::Storage("workload CPU period must be positive".into())); }
    let cpu_millis_u64 = quota.checked_mul(1000).and_then(|v| v.checked_add(period - 1))
        .ok_or_else(|| AppError::Storage("CPU reservation calculation overflow".into()))? / period;
    let cpu_millis = i64::try_from(cpu_millis_u64.max(1)).map_err(|_| AppError::Storage("CPU reservation exceeds SQLite integer range".into()))?;
    let memory_bytes = i64::try_from(spec.resources.memory_max_bytes.ok_or_else(|| AppError::Storage("workload has no bounded memory limit".into()))?)
        .map_err(|_| AppError::Storage("memory reservation exceeds SQLite integer range".into()))?;
    let pids_count = i64::from(spec.resources.pids_max.ok_or_else(|| AppError::Storage("workload has no bounded PID limit".into()))?);
    if memory_bytes <= 0 || pids_count <= 0 { return Err(AppError::Storage("workload memory and PID reservations must be positive".into())); }
    Ok((cpu_millis, memory_bytes, pids_count))
}

fn host_supports_workload(host: &RuntimeHostRecord, spec: &WorkloadSpec) -> bool {
    let required_controllers = if spec.resources.io_budget.is_some() || spec.resources.io_weight != 100 { vec!["cpu", "memory", "pids", "io"] } else { vec!["cpu", "memory", "pids"] };
    if !required_controllers.iter().all(|v| host.controllers.contains(*v)) { return false; }
    let isolation = match spec.isolation.class { IsolationClass::HostKernelNamespace => "host_kernel_namespace", IsolationClass::Gvisor => "gvisor", IsolationClass::MicroVm => "microvm" };
    if !host.isolation_classes.contains(isolation) { return false; }
    let required = ["cgroup_v2", "clone3_into_cgroup", "pidfd", "userns", "seccomp", "cgroup_kill", "cgroup_freeze"];
    if !required.iter().all(|v| host.capabilities.contains(*v)) { return false; }
    match spec.isolation.class {
        IsolationClass::HostKernelNamespace => {},
        IsolationClass::Gvisor if !host.capabilities.contains("gvisor") => return false,
        IsolationClass::MicroVm if !host.capabilities.contains("microvm") => return false,
        _ => {},
    }
    if spec.network.mode == sovereign_runtime_api::NetworkMode::ManagedBridge && !host.capabilities.contains("network_managed_bridge") { return false; }
    if !spec.network.egress_allow.is_empty() && !host.capabilities.contains("network_egress_filter") { return false; }
    if !spec.network.published_ports.is_empty() && !host.capabilities.contains("network_published_ports") { return false; }
    if !spec.filesystem.mounts.is_empty() && !host.capabilities.contains("workload_mounts") { return false; }
    if spec.filesystem.mounts.iter().any(|mount| matches!(&mount.source, sovereign_runtime_api::MountSource::Volume { .. }))
        && !host.capabilities.contains("persistent_volumes") { return false; }
    if !host.capabilities.contains("overlayfs") { return false; }
    true
}

fn decode_host(row: sqlx::sqlite::SqliteRow) -> Result<RuntimeHostRecord, AppError> {
    fn parse_set(json: String, field: &str) -> Result<BTreeSet<String>, AppError> { serde_json::from_str(&json).map_err(|e| AppError::Storage(format!("persisted host {field} JSON is invalid: {e}"))) }
    let status: String = row.try_get("status").map_err(AppError::from)?;
    let status = match status.as_str() { "active" => RuntimeHostStatus::Active, "draining" => RuntimeHostStatus::Draining, "offline" => RuntimeHostStatus::Offline, "quarantined" => RuntimeHostStatus::Quarantined, _ => return Err(AppError::Storage("persisted runtime host status is invalid".into())) };
    let host_id: Vec<u8> = row.try_get("host_id").map_err(AppError::from)?;
    Ok(RuntimeHostRecord {
        host_id: Uuid::from_slice(&host_id).map_err(|_| AppError::Storage("persisted host_id is invalid".into()))?,
        node_identity: row.try_get("node_identity").map_err(AppError::from)?, boot_id: row.try_get("boot_id").map_err(AppError::from)?, status,
        architecture: row.try_get("architecture").map_err(AppError::from)?, agent_version: row.try_get("agent_version").map_err(AppError::from)?,
        cpu_capacity_millis: row.try_get("cpu_capacity_millis").map_err(AppError::from)?, memory_capacity_bytes: row.try_get("memory_capacity_bytes").map_err(AppError::from)?, pids_capacity: row.try_get("pids_capacity").map_err(AppError::from)?,
        controllers: parse_set(row.try_get("controllers_json").map_err(AppError::from)?, "controllers")?,
        capabilities: parse_set(row.try_get("capabilities_json").map_err(AppError::from)?, "capabilities")?,
        isolation_classes: parse_set(row.try_get("isolation_classes_json").map_err(AppError::from)?, "isolation classes")?,
        labels: serde_json::from_str(&row.try_get::<String,_>("labels_json").map_err(AppError::from)?).map_err(|e| AppError::Storage(format!("persisted host labels JSON is invalid: {e}")))?,
        host_generation: row.try_get("host_generation").map_err(AppError::from)?, heartbeat_at: row.try_get("heartbeat_at").map_err(AppError::from)?,
    })
}

fn decode_assignment(row: sqlx::sqlite::SqliteRow) -> Result<RuntimeWorkloadAssignment, AppError> {
    fn id(bytes: Vec<u8>, field: &str) -> Result<Uuid, AppError> { Uuid::from_slice(&bytes).map_err(|_| AppError::Storage(format!("persisted assignment {field} is invalid"))) }
    Ok(RuntimeWorkloadAssignment {
        workload_id: id(row.try_get("workload_id").map_err(AppError::from)?, "workload_id")?,
        host_id: id(row.try_get("host_id").map_err(AppError::from)?, "host_id")?,
        workload_generation: row.try_get("workload_generation").map_err(AppError::from)?, host_generation: row.try_get("host_generation").map_err(AppError::from)?,
        cpu_millis: row.try_get("cpu_millis").map_err(AppError::from)?, memory_bytes: row.try_get("memory_bytes").map_err(AppError::from)?, pids_count: row.try_get("pids_count").map_err(AppError::from)?, assigned_at: row.try_get("assigned_at").map_err(AppError::from)?,
    })
}

fn sha256_hex(bytes: &[u8]) -> String { use sha2::{Digest, Sha256}; Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect() }

fn valid_fingerprint(value: &str) -> bool { value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) }
fn valid_boot_id(value: &str) -> bool { value.len() == 36 && value.bytes().enumerate().all(|(i,b)| if [8,13,18,23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() }) }
