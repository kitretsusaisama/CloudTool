//! Durable host-side proxy controller shared by concrete engine adapters.
//!
//! The controller pins host-local Intent/Prepared/terminal receipts in the
//! host SQLite journal and keeps exact prior configuration in the encrypted
//! snapshot store. Engine-specific code is behind `RemoteProxyEnginePort`;
//! that port must perform its own lock, generation CAS, atomic publication,
//! reload and active-worker readback. An absent engine implementation fails
//! closed rather than falling back to ordinary `ProxyPort` route mutation.

#![deny(unsafe_code)]
#![warn(missing_docs)]

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::task::JoinError;
use uuid::Uuid;
use zeroize::Zeroizing;

use sovereign_core::{
    domain::{ProxyEngine, Timestamp},
    error::AppError,
    ports::{
        RemoteProxyEnginePort, RemoteProxyJournalLease, RemoteProxyJournalPhase,
        RemoteProxyJournalPort, RemoteProxyReadback, RemoteProxyReceipt,
        RemoteProxyReceiptPhase, RemoteProxyTransaction,
    },
};
use sovereign_proxy_snapshot::{
    persist_prepared_with_snapshot, RemoteProxyHostControllerPort,
    RemoteProxyHostOperation, RemoteProxyPrepareResult, SnapshotIdentity,
    SnapshotStore,
};

const MAX_LEASE_SECONDS: u32 = 300;
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;

/// Host controller configuration. The owner UUID must be unique per process
/// start; the lease window must exceed the bounded engine command deadlines.
pub struct RemoteProxyHostController {
    journal: Arc<dyn RemoteProxyJournalPort>,
    snapshots: Arc<SnapshotStore>,
    engine: Arc<dyn RemoteProxyEnginePort>,
    owner_id: Uuid,
    lease_seconds: u32,
    snapshot_lock_timeout: Duration,
}

impl std::fmt::Debug for RemoteProxyHostController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RemoteProxyHostController")
            .field("engine", &self.engine.engine())
            .field("owner_id", &self.owner_id)
            .field("lease_seconds", &self.lease_seconds)
            .field("snapshot_lock_timeout", &self.snapshot_lock_timeout)
            .finish_non_exhaustive()
    }
}

impl RemoteProxyHostController {
    /// Construct a host controller over its local durable journal and
    /// encrypted snapshot store. The journal and snapshot root must be host-
    /// local; sharing either across unrelated machines is unsupported.
    pub fn new(
        journal: Arc<dyn RemoteProxyJournalPort>,
        snapshots: Arc<SnapshotStore>,
        engine: Arc<dyn RemoteProxyEnginePort>,
        owner_id: Uuid,
        lease_seconds: u32,
        snapshot_lock_timeout: Duration,
    ) -> Result<Self, AppError> {
        if owner_id.is_nil() {
            return Err(AppError::validation("host proxy controller owner UUID must be non-nil"));
        }
        if !(5..=MAX_LEASE_SECONDS).contains(&lease_seconds) {
            return Err(AppError::validation("host proxy lease must be between 5 and 300 seconds"));
        }
        if snapshot_lock_timeout.is_zero() || snapshot_lock_timeout > Duration::from_secs(30) {
            return Err(AppError::validation("snapshot lock timeout must be between 1 ms and 30 seconds"));
        }
        Ok(Self { journal, snapshots, engine, owner_id, lease_seconds, snapshot_lock_timeout })
    }

    fn validate_transaction(&self, transaction: &RemoteProxyTransaction) -> Result<(), AppError> {
        transaction.validate()?;
        if self.engine.engine() != transaction.engine {
            return Err(AppError::validation("remote proxy transaction engine does not match host engine controller"));
        }
        Ok(())
    }

    async fn claim(&self, operation_id: Uuid) -> Result<sovereign_core::ports::RemoteProxyJournalRecord, AppError> {
        self.journal.claim_remote_proxy_operation(operation_id, self.owner_id, self.lease_seconds).await
    }

    async fn load_snapshot(
        &self,
        transaction: &RemoteProxyTransaction,
        snapshot_id: Uuid,
        expected_sha256: &str,
    ) -> Result<Zeroizing<Vec<u8>>, AppError> {
        let store = Arc::clone(&self.snapshots);
        let identity = SnapshotIdentity::new(transaction.operation_id, snapshot_id)
            .map_err(|error| AppError::Storage(error.to_string()))?;
        let expected = expected_sha256.to_owned();
        let (descriptor, bytes) = tokio::task::spawn_blocking(move || store.read(identity))
            .await
            .map_err(join_error)?
            .map_err(|error| AppError::Storage(error.to_string()))?;
        if descriptor.plaintext_sha256 != expected {
            return Err(AppError::Storage("host proxy snapshot digest differs from its journal reference".into()));
        }
        Ok(Zeroizing::new(bytes))
    }

    async fn verify_snapshot(
        &self,
        transaction: &RemoteProxyTransaction,
        snapshot_id: Uuid,
        expected_sha256: &str,
    ) -> Result<(), AppError> {
        let store = Arc::clone(&self.snapshots);
        let identity = SnapshotIdentity::new(transaction.operation_id, snapshot_id)
            .map_err(|error| AppError::Storage(error.to_string()))?;
        let expected = expected_sha256.to_owned();
        tokio::task::spawn_blocking(move || store.verify(identity, &expected))
            .await
            .map_err(join_error)?
            .map_err(|error| AppError::Storage(error.to_string()))?;
        Ok(())
    }

    fn build_receipt(
        transaction: &RemoteProxyTransaction,
        previous_config_sha256: String,
        previous_route_present: bool,
        previous_candidate_sha256: Option<String>,
    ) -> Result<RemoteProxyReceipt, AppError> {
        let receipt = RemoteProxyReceipt {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256()?,
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            generation: transaction.generation,
            expected_previous_generation: transaction.expected_previous_generation,
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            phase: RemoteProxyReceiptPhase::Prepared,
            observed_generation: transaction.expected_previous_generation,
            observed_candidate_sha256: previous_candidate_sha256.clone(),
            previous_route_present,
            previous_candidate_sha256,
            previous_config_sha256,
            restore_generation: None,
            observed_at: Timestamp::now(),
        };
        receipt.validate_for(transaction)?;
        Ok(receipt)
    }

    fn transition_receipt(
        transaction: &RemoteProxyTransaction,
        prepared: &RemoteProxyReceipt,
        phase: RemoteProxyReceiptPhase,
        observed_generation: u64,
        observed_candidate_sha256: Option<String>,
        restore_generation: Option<u64>,
    ) -> Result<RemoteProxyReceipt, AppError> {
        let mut receipt = prepared.clone();
        receipt.phase = phase;
        receipt.observed_generation = observed_generation;
        receipt.observed_candidate_sha256 = observed_candidate_sha256;
        receipt.restore_generation = restore_generation;
        receipt.observed_at = Timestamp::now();
        receipt.validate_transition_from_prepared(transaction, prepared)?;
        Ok(receipt)
    }
}

#[async_trait]
impl RemoteProxyHostControllerPort for RemoteProxyHostController {
    fn engine(&self) -> ProxyEngine { self.engine.engine() }

    async fn prepare_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyPrepareResult, AppError> {
        self.validate_transaction(transaction)?;
        let initial = self.journal.begin_remote_proxy_operation(transaction).await?;
        match initial.phase {
            RemoteProxyJournalPhase::Prepared => {
                let snapshot_id = initial.snapshot_id.ok_or_else(|| AppError::Storage("prepared host operation has no snapshot ID".into()))?;
                let snapshot_sha = initial.snapshot_sha256.as_deref().ok_or_else(|| AppError::Storage("prepared host operation has no snapshot digest".into()))?;
                let snapshot = self.load_snapshot(transaction, snapshot_id, snapshot_sha).await?;
                let receipt = initial.prepared_receipt.ok_or_else(|| AppError::Storage("prepared host operation has no receipt".into()))?;
                return Ok(RemoteProxyPrepareResult { receipt, previous_config_snapshot: snapshot });
            }
            RemoteProxyJournalPhase::Committed | RemoteProxyJournalPhase::Restored | RemoteProxyJournalPhase::NeedsOperator => {
                return Err(AppError::Conflict("host remote proxy operation is terminal", 0));
            }
            RemoteProxyJournalPhase::Intent => {}
        }

        let claimed = self.claim(transaction.operation_id).await?;
        if claimed.phase != RemoteProxyJournalPhase::Intent {
            return Err(AppError::Conflict("host remote proxy prepare lease", claimed.lease.as_ref().map_or(0, |lease| lease.fencing_token)));
        }
        let state = self.engine.capture_remote_route_state(transaction).await?;
        if state.active_generation != transaction.expected_previous_generation {
            return Err(AppError::Conflict("host proxy active generation", state.active_generation.min(i64::MAX as u64) as i64));
        }
        validate_sha256(&state.config_sha256, "captured host configuration")?;
        if state.config.len() as u64 > MAX_SNAPSHOT_BYTES {
            return Err(AppError::validation("captured host proxy configuration exceeds 64 MiB"));
        }
        let preflight = self.engine.preflight_remote_route(transaction).await?;
        preflight.validate_for(transaction)?;
        if preflight.active_config_sha256 != state.config_sha256 {
            return Err(AppError::Conflict("host proxy configuration changed between capture and preflight", 0));
        }
        if state.previous_route_present != state.previous_candidate_sha256.is_some() {
            return Err(AppError::validation("engine snapshot prior-route presence and digest disagree"));
        }
        if let Some(digest) = state.previous_candidate_sha256.as_deref() {
            validate_sha256(digest, "previous managed route")?;
        }

        let receipt = Self::build_receipt(
            transaction,
            state.config_sha256,
            state.previous_route_present,
            state.previous_candidate_sha256,
        )?;
        let previous_config_snapshot = Zeroizing::new(state.config.to_vec());
        let snapshot_id = Uuid::new_v4();
        let lease = claimed.lease.ok_or_else(|| AppError::Storage("claimed host intent has no lease".into()))?;
        persist_prepared_with_snapshot(
            Arc::clone(&self.snapshots),
            self.journal.as_ref(),
            transaction,
            &receipt,
            snapshot_id,
            state.config,
            &lease,
            self.snapshot_lock_timeout,
        ).await.map_err(|error| AppError::Storage(error.to_string()))?;
        Ok(RemoteProxyPrepareResult { receipt, previous_config_snapshot })
    }

    async fn inspect_remote_route_operation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<Option<RemoteProxyHostOperation>, AppError> {
        self.validate_transaction(transaction)?;
        let Some(record) = self.journal.get_remote_proxy_operation(transaction.operation_id).await? else {
            return Ok(None);
        };
        if record.transaction != *transaction || record.request_sha256 != transaction.request_sha256()? {
            return Err(AppError::validation("host operation journal identity differs from activation transaction"));
        }
        let (receipt, include_snapshot) = match record.phase {
            RemoteProxyJournalPhase::Intent => return Ok(None),
            RemoteProxyJournalPhase::Prepared => {
                let prepared = record.prepared_receipt.as_ref().ok_or_else(|| AppError::Storage("prepared host operation has no receipt".into()))?;
                let observed = self.engine.readback_remote_route_generation(transaction).await?;
                let receipt = if observed.active_generation == transaction.generation
                    && observed.route_present
                    && observed.candidate_sha256.as_deref() == Some(transaction.candidate.config_sha256.as_str())
                {
                    // The engine mutation may have succeeded immediately
                    // before a process crash, while the host journal still
                    // records Prepared. This receipt is read-only evidence,
                    // not a journal write; the caller must still verify it
                    // against the active worker before finalizing or restore.
                    Self::transition_receipt(
                        transaction, prepared, RemoteProxyReceiptPhase::Committed,
                        observed.active_generation, observed.candidate_sha256, None,
                    )?
                } else if observed.active_generation == transaction.expected_previous_generation
                    && observed.route_present == prepared.previous_route_present
                    && observed.candidate_sha256 == prepared.previous_candidate_sha256
                {
                    prepared.clone()
                } else {
                    Self::transition_receipt(
                        transaction, prepared, RemoteProxyReceiptPhase::NeedsOperator,
                        observed.active_generation, observed.candidate_sha256, None,
                    )?
                };
                let include_snapshot = receipt.phase == RemoteProxyReceiptPhase::Prepared;
                (receipt, include_snapshot)
            }
            RemoteProxyJournalPhase::Committed | RemoteProxyJournalPhase::Restored | RemoteProxyJournalPhase::NeedsOperator => {
                (record.latest_receipt.ok_or_else(|| AppError::Storage("terminal host operation has no latest receipt".into()))?, false)
            }
        };
        let previous_config_snapshot = if include_snapshot {
            let snapshot_id = record.snapshot_id.ok_or_else(|| AppError::Storage("prepared host operation has no snapshot ID".into()))?;
            let snapshot_sha = record.snapshot_sha256.as_deref().ok_or_else(|| AppError::Storage("prepared host operation has no snapshot digest".into()))?;
            Some(self.load_snapshot(transaction, snapshot_id, snapshot_sha).await?)
        } else { None };
        Ok(Some(RemoteProxyHostOperation { receipt, previous_config_snapshot }))
    }

    async fn commit_remote_route(
        &self,
        operation_id: Uuid,
        operation_sha256: &str,
    ) -> Result<RemoteProxyReceipt, AppError> {
        validate_sha256(operation_sha256, "operation")?;
        let current = self.journal.get_remote_proxy_operation(operation_id).await?
            .ok_or(AppError::NotFound("host remote proxy operation"))?;
        if current.request_sha256 != operation_sha256 {
            return Err(AppError::validation("host commit operation digest does not match durable intent"));
        }
        if matches!(current.phase, RemoteProxyJournalPhase::Committed | RemoteProxyJournalPhase::Restored | RemoteProxyJournalPhase::NeedsOperator) {
            return current.latest_receipt.ok_or_else(|| AppError::Storage("terminal host operation has no receipt".into()));
        }
        if current.phase != RemoteProxyJournalPhase::Prepared {
            return Err(AppError::InvalidTransition("host remote proxy operation", "intent".into(), "commit".into()));
        }
        self.validate_transaction(&current.transaction)?;
        let claimed = self.claim(operation_id).await?;
        let lease = claimed.lease.clone().ok_or_else(|| AppError::Storage("claimed host operation has no lease".into()))?;
        let prepared = claimed.prepared_receipt.as_ref().ok_or_else(|| AppError::Storage("host prepared receipt is missing".into()))?;
        let snapshot_id = claimed.snapshot_id.ok_or_else(|| AppError::Storage("host prepared snapshot ID is missing".into()))?;
        let snapshot_sha = claimed.snapshot_sha256.as_deref().ok_or_else(|| AppError::Storage("host prepared snapshot digest is missing".into()))?;
        self.verify_snapshot(&claimed.transaction, snapshot_id, snapshot_sha).await?;

        // A retry after an ambiguous successful engine mutation is reconciled
        // by independent readback; it must not issue a second mutation.
        let observed = self.engine.readback_remote_route_generation(&claimed.transaction).await?;
        let committed = if observed.active_generation == claimed.transaction.generation
            && observed.route_present
            && observed.candidate_sha256.as_deref() == Some(claimed.transaction.candidate.config_sha256.as_str())
        {
            observed
        } else {
            let captured = self.engine.capture_remote_route_state(&claimed.transaction).await?;
            if captured.active_generation != claimed.transaction.expected_previous_generation
                || captured.config_sha256 != prepared.previous_config_sha256
            {
                return Err(AppError::Conflict("host proxy state changed after durable prepare", captured.active_generation.min(i64::MAX as u64) as i64));
            }
            self.engine.commit_remote_route_generation(&claimed.transaction).await?
        };
        if committed.active_generation != claimed.transaction.generation
            || !committed.route_present
            || committed.candidate_sha256.as_deref() != Some(claimed.transaction.candidate.config_sha256.as_str())
        {
            return Err(AppError::upstream("host proxy commit did not produce the exact candidate generation and route"));
        }
        let receipt = Self::transition_receipt(
            &claimed.transaction, prepared, RemoteProxyReceiptPhase::Committed,
            committed.active_generation, committed.candidate_sha256, None,
        )?;
        self.journal.finish_remote_proxy_operation(&claimed.transaction, &receipt, &lease).await?;
        Ok(receipt)
    }

    async fn readback_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyReadback, AppError> {
        self.validate_transaction(transaction)?;
        let observed = self.engine.readback_remote_route_generation(transaction).await?;
        Ok(RemoteProxyReadback {
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            observed_generation: observed.active_generation,
            route_present: observed.route_present,
            candidate_sha256: observed.candidate_sha256,
            observed_at: Timestamp::now(),
        })
    }

    async fn restore_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
        prepared_receipt: &RemoteProxyReceipt,
        previous_config_snapshot: &[u8],
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyReceipt, AppError> {
        self.validate_transaction(transaction)?;
        prepared_receipt.validate_for(transaction)?;
        if expected_active_generation != transaction.generation || restore_generation <= transaction.generation {
            return Err(AppError::validation("host restore generation CAS is invalid"));
        }
        if hex::encode(Sha256::digest(previous_config_snapshot)) != prepared_receipt.previous_config_sha256 {
            return Err(AppError::validation("host restore snapshot digest does not match prepared receipt"));
        }
        let current = self.journal.get_remote_proxy_operation(transaction.operation_id).await?
            .ok_or(AppError::NotFound("host remote proxy operation"))?;
        if current.transaction != *transaction || current.phase != RemoteProxyJournalPhase::Prepared
            || current.prepared_receipt.as_ref() != Some(prepared_receipt)
        {
            return Err(AppError::InvalidTransition("host remote proxy operation", format!("{:?}", current.phase), "restore".into()));
        }
        let snapshot_id = current.snapshot_id.ok_or_else(|| AppError::Storage("host restore snapshot ID is missing".into()))?;
        let snapshot_sha = current.snapshot_sha256.as_deref().ok_or_else(|| AppError::Storage("host restore snapshot digest is missing".into()))?;
        self.verify_snapshot(transaction, snapshot_id, snapshot_sha).await?;
        if snapshot_sha != prepared_receipt.previous_config_sha256 {
            return Err(AppError::Storage("host journal snapshot reference differs from immutable prepared receipt".into()));
        }
        let claimed = self.claim(transaction.operation_id).await?;
        let lease = claimed.lease.ok_or_else(|| AppError::Storage("claimed restore operation has no lease".into()))?;
        let active = self.engine.readback_remote_route_generation(transaction).await?;
        if active.active_generation != expected_active_generation || !active.route_present
            || active.candidate_sha256.as_deref() != Some(transaction.candidate.config_sha256.as_str())
        {
            return Err(AppError::Conflict("host proxy restore active generation", active.active_generation.min(i64::MAX as u64) as i64));
        }
        let restored = self.engine.restore_remote_route_generation(
            transaction, previous_config_snapshot, expected_active_generation, restore_generation,
        ).await?;
        if restored.active_generation != restore_generation
            || restored.route_present != prepared_receipt.previous_route_present
            || restored.candidate_sha256 != prepared_receipt.previous_candidate_sha256
        {
            return Err(AppError::upstream("host proxy restoration did not reproduce the exact prior route state"));
        }
        let receipt = Self::transition_receipt(
            transaction, prepared_receipt, RemoteProxyReceiptPhase::Restored,
            restored.active_generation, restored.candidate_sha256, Some(restore_generation),
        )?;
        self.journal.finish_remote_proxy_operation(transaction, &receipt, &lease).await?;
        Ok(receipt)
    }
}

fn validate_sha256(value: &str, label: &str) -> Result<(), AppError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(AppError::validation(format!("host proxy {label} digest must be lowercase SHA-256 hex")));
    }
    Ok(())
}

fn join_error(error: JoinError) -> AppError {
    AppError::Storage(format!("host snapshot blocking task failed: {error}"))
}
