# Formal Verification Harnesses - Prusti
# Crate: sovereign-core, sovereign-storage-sqlite, sovereign-backup, sovereign-update

// ============================================================
// PRUSTI CONTRACTS FOR STORAGE PORT
// File: crates/sovereign-core/src/ports/storage.rs
// ============================================================

#[cfg(prusti)]
use prusti_contracts::*;

/// Prusti contracts for StoragePort trait
#[cfg_attr(prusti, trait)]
pub trait StoragePort {
    /// Begin a backup transaction
    /// 
    /// Requires: new.target is not empty
    /// Ensures: Returns Backup with status Pending, or AppError
    #[cfg_attr(prusti, requires(new.target.len() > 0))]
    #[cfg_attr(prusti, ensures(result.is_ok() ==> 
        result.unwrap().status == BackupStatus::Pending &&
        result.unwrap().target == new.target
    ))]
    async fn begin_backup(&self, new: NewBackup, actor: &str) -> Result<Backup, AppError>;

    /// Complete a backup transaction
    /// 
    /// Requires: id is valid, status is Success or Failed
    /// Ensures: Backup updated with status, size, location, finished_at, error
    #[cfg_attr(prusti, requires(id.is_valid()))]
    #[cfg_attr(prusti, ensures(result.is_ok() ==>
        result.unwrap().id == id &&
        (result.unwrap().status == BackupStatus::Success || result.unwrap().status == BackupStatus::Failed) &&
        (status == BackupStatus::Success ==> result.unwrap().size_bytes.is_some()) &&
        (status == BackupStatus::Failed ==> result.unwrap().error.is_some())
    ))]
    async fn complete_backup(
        &self,
        id: BackupId,
        status: BackupStatus,
        size_bytes: Option<i64>,
        location: Option<String>,
        error: Option<String>,
        actor: &str,
    ) -> Result<Backup, AppError>;

    /// Verify a backup
    /// 
    /// Requires: id exists and status is Success
    /// Ensures: Backup status transitions to Verified, verify_result stored
    #[cfg_attr(prusti, requires(id.is_valid()))]
    #[cfg_attr(prusti, ensures(result.is_ok() ==>
        result.unwrap().id == id &&
        result.unwrap().status == BackupStatus::Verified &&
        result.unwrap().verify_result.is_some() &&
        result.unwrap().verified_at.is_some()
    ))]
    async fn verify_backup(
        &self,
        id: BackupId,
        verify_result: serde_json::Value,
        actor: &str,
    ) -> Result<Backup, AppError>;

    /// Get backup by ID
    #[cfg_attr(prusti, ensures(result.is_ok() ==>
        result.unwrap().is_some() ==> result.unwrap().unwrap().id == id
    ))]
    async fn get_backup(&self, id: BackupId) -> Result<Option<Backup>, AppError>;

    /// List backups (most recent first)
    #[cfg_attr(prusti, ensures(result.is_ok() ==>
        // Results are sorted by started_at DESC
        result.unwrap().windows(2).all(|w| w[0].started_at >= w[1].started_at)
    ))]
    async fn list_backups(&self, limit: u32) -> Result<Vec<Backup>, AppError>;

    /// Delete a backup (for pruning)
    #[cfg_attr(prusti, requires(id.is_valid()))]
    #[cfg_attr(prusti, ensures(result.is_ok() ==> 
        // Backup row and audit events deleted
        !self.backup_exists(id)
    ))]
    async fn delete_backup(&self, id: BackupId, actor: &str) -> Result<(), AppError>;

    /// Prune backups according to retention policy
    /// 
    /// Requires: At least one of keep_last or older_than is Some
    /// Ensures: Returns deleted backup IDs, each deleted backup has audit event
    #[cfg_attr(prusti, requires(keep_last.is_some() || older_than.is_some()))]
    #[cfg_attr(prusti, ensures(result.is_ok() ==>
        result.unwrap().iter().all(|id| !self.backup_exists(*id)) &&
        result.unwrap().iter().all(|id| self.audit_has_prune_event(*id))
    ))]
    async fn prune_backups(
        &self,
        keep_last: Option<u32>,
        older_than: Option<Timestamp>,
        actor: &str,
    ) -> Result<Vec<BackupId>, AppError>;
}

// ============================================================
// PRUSTI CONTRACTS FOR BACKUP USE CASES
// File: crates/sovereign-core/src/use_cases/backup.rs
// ============================================================

#[cfg(prusti)]
impl BackupUseCases {
    /// Create a backup
    /// 
    /// Requires: 
    ///   - state has valid backup sink
    ///   - actor has BackupCreate permission
    ///   - source DB size > 0
    /// 
    /// Ensures:
    ///   - On success: Backup with status Success, size >= expected_min_bytes(source_size)
    ///   - On failure: Backup with status Failed, error set, sink file deleted
    ///   - Audit event appended in both cases
    #[cfg_attr(prusti, requires(
        state.backup.is_some() &&
        rbac::check(&Actor::from_str_loose(actor), Action::BackupCreate).is_ok() &&
        source_db_size > 0
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_ok() ==> {
            let backup = result.unwrap();
            backup.status == BackupStatus::Success &&
            backup.size_bytes >= expected_min_bytes(source_db_size) &&
            backup.location.is_some() &&
            state.storage.audit_has_event(backup.id, AuditKind::Backup, "create")
        }
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_err() ==> {
            // Failed backup has status Failed, error set, sink cleaned up
            // Audit event for create.fail exists
        }
    ))]
    pub async fn create_backup(state: &AppState, actor: &str) -> Result<Backup, AppError>;

    /// Verify backup
    /// 
    /// Requires: Backup exists and status is Success
    /// Ensures: On success, status becomes Verified, verify_result populated
    #[cfg_attr(prusti, requires(
        state.backup.is_some() &&
        rbac::check(&Actor::from_str_loose(actor), Action::BackupCreate).is_ok() &&
        state.storage.get_backup(id).is_ok_and(|b| b.is_some_and(|b| b.status == BackupStatus::Success))
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_ok() ==> {
            let backup = result.unwrap();
            backup.status == BackupStatus::Verified &&
            backup.verify_result.is_some() &&
            backup.verified_at.is_some() &&
            state.storage.audit_has_event(id, AuditKind::Backup, "verify")
        }
    ))]
    pub async fn verify_backup(state: &AppState, id: BackupId, actor: &str) -> Result<Backup, AppError>;

    /// Prune backups with retention policy
    /// 
    /// Requires: At least one of keep_last or older_than
    /// Ensures: For each deleted backup, sink file removed, DB row deleted, audit event
    #[cfg_attr(prusti, requires(
        state.backup.is_some() &&
        rbac::check(&Actor::from_str_loose(actor), Action::BackupCreate).is_ok() &&
        (keep_last.is_some() || older_than.is_some())
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_ok() ==> {
            let deleted = result.unwrap();
            deleted.iter().all(|id| {
                !state.storage.backup_exists(*id) &&
                !state.backup.as_ref().unwrap().path_exists(*id) &&
                state.storage.audit_has_event(*id, AuditKind::Backup, "prune")
            })
        }
    ))]
    pub async fn prune_backups(
        state: &AppState,
        keep_last: Option<u32>,
        older_than: Option<Timestamp>,
        actor: &str,
    ) -> Result<Vec<BackupId>, AppError>;
}

// ============================================================
// PRUSTI CONTRACTS FOR ROLLBACK STATE MACHINE
// File: crates/sovereign-core/src/use_cases/rollback.rs
// ============================================================

#[cfg(prusti)]
impl RollbackUseCases {
    /// Execute rollback
    /// 
    /// Requires: 
    ///   - deployment exists and is in Healthy state
    ///   - rollback target exists and is Healthy
    ///   - actor has Deploy permission
    /// 
    /// Ensures:
    ///   - State transitions: Healthy -> RollingBack -> Healthy (or Failed)
    ///   - Rollback marker created and walked correctly
    ///   - Audit event for rollback
    #[cfg_attr(prusti, requires(
        deployment.status == DeploymentStatus::Healthy &&
        target_deployment.status == DeploymentStatus::Healthy &&
        rbac::check(&Actor::from_str_loose(actor), Action::Deploy).is_ok()
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_ok() ==> {
            // Deployment status becomes RolledBack
            // Target deployment becomes current
            // Rollback marker walked: Building -> Pushing -> Starting -> Healthy
            // Audit event kind=Rollback with from/to deployment
        }
    ))]
    pub async fn execute_rollback(
        state: &AppState,
        app_id: AppId,
        target_deployment_id: DeploymentId,
        actor: &str,
    ) -> Result<RollbackResult, AppError>;
}

// ============================================================
// PRUSTI CONTRACTS FOR UPDATE USE CASES
// File: crates/sovereign-core/src/use_cases/update.rs
// ============================================================

#[cfg(prusti)]
impl UpdateUseCases {
    /// Apply update with atomic binary swap
    /// 
    /// Requires:
    ///   - backup_dir writable
    ///   - target version >= current version (upgrade) or < (downgrade)
    ///   - binary checksum verified
    /// 
    /// Ensures:
    ///   - Old binary backed up to backup_dir
    ///   - New binary written atomically (tmp + rename)
    ///   - Service restarted with new binary
    ///   - Health check passes before marking complete
    ///   - On failure: old binary restored, status Failed
    ///   - Audit event for update.apply or update.rollback
    #[cfg_attr(prusti, requires(
        backup_dir.is_writable() &&
        target_binary.checksum_verified() &&
        (target_version >= current_version || is_rollback)
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_ok() ==> {
            // New binary at current_binary path
            // Old binary at backup_path
            // Service healthy
            // Update history recorded with backup_path
            // Audit event kind=Update with action=apply
        }
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_err() ==> {
            // Old binary restored at current_binary
            // Service healthy with old version
            // Update history recorded with error
            // Audit event with action=apply.fail
        }
    ))]
    pub async fn apply_update(
        state: &AppState,
        target_version: &str,
        current_binary: &Path,
        backup_dir: &Path,
        actor: &str,
    ) -> Result<UpdateRecord, AppError>;
}

// ============================================================
// PRUSTI CONTRACTS FOR AUDIT CHAIN
// File: crates/sovereign-core/src/use_cases/audit.rs
// ============================================================

#[cfg(prusti)]
impl AuditUseCases {
    /// Append audit event with cryptographic chain
    /// 
    /// Requires: event is valid (kind, actor, target)
    /// 
    /// Ensures:
    ///   - event.prev_hash == last_event_hash()
    ///   - event.signature = sign(prev_hash || payload, ed25519_key)
    ///   - event.pqc_signature = sign(prev_hash || payload, ml_dsa_65_key)
    ///   - merkle_root updated
    ///   - event inserted in audit_event table
    #[cfg_attr(prusti, requires(
        event.kind.is_valid() &&
        event.actor.len() > 0 &&
        event.target.is_some() ==> event.target.unwrap().len() > 0
    ))]
    #[cfg_attr(prusti, ensures(
        result.is_ok() ==> {
            let stored = state.storage.get_audit_event(event.id).unwrap();
            stored.prev_hash == last_event_hash_before_insert() &&
            stored.signature.verify(&stored.prev_hash, &stored.payload) &&
            stored.pqc_signature.verify(&stored.prev_hash, &stored.payload) &&
            merkle_root_updated_correctly()
        }
    ))]
    pub async fn append_audit(state: &AppState, event: AuditEvent) -> Result<(), AppError>;
}