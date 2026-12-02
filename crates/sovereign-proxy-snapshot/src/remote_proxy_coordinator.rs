//! Journal- and snapshot-backed host coordinator for remote proxy transactions.
//!
//! This module deliberately separates the durable coordinator from the Caddy
//! and Nginx engines. Concrete host controllers implement
//! [`RemoteProxyHostControllerPort`] and must authenticate their remote agent
//! channel, enforce the deployment fence, and make prepare/commit/restore
//! idempotent by operation ID and request digest.
//!
//! The coordinator records intent before calling a host controller, persists
//! and authenticates the rollback snapshot before writing the journal's
//! `Prepared` receipt, verifies that snapshot before commit/restore, and only
//! records terminal state after receipt validation plus independent readback.
//! Ambiguous outcomes remain recoverable; they are never interpreted as
//! successful mutations merely because a request timed out.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use thiserror::Error;
use tokio::task::JoinError;
use uuid::Uuid;
use zeroize::Zeroizing;

use sovereign_core::{
    domain::{ProxyEngine, ServerId},
    error::AppError,
    ports::{
        RemoteProxyJournalLease, RemoteProxyJournalPhase, RemoteProxyJournalPort,
        AuthenticatedRemoteProxyActivation, RemoteProxyActivationAction,
        RemoteProxyActivationDispatchPort, RemoteProxyActivationDispatchResult,
        RemoteProxyJournalRecord, RemoteProxyReadback, RemoteProxyReceipt,
        RemoteProxyReceiptPhase, RemoteProxyTransaction,
    },
};

use crate::{
    persist_prepared_with_snapshot, SnapshotIdentity, SnapshotJournalError,
    SnapshotStore, SnapshotStoreError,
};

const MIN_LEASE_SECONDS: u32 = 5;
const MAX_LEASE_SECONDS: u32 = 300;

/// Host-side operation state returned by an authenticated proxy controller.
///
/// During recovery of an `Intent` row, a prepared host operation must return
/// the exact previous configuration bytes because the coordinator may have
/// crashed after the host staged its candidate but before the snapshot was
/// pinned in the journal. For an already-journaled `Prepared` operation the
/// bytes may be omitted: the coordinator loads its own encrypted snapshot.
pub struct RemoteProxyHostOperation {
    /// Identity-bound receipt produced by the host controller.
    pub receipt: RemoteProxyReceipt,
    /// Exact previous host configuration, required only when recovering an
    /// unpinned prepared host operation. Never log or serialize this value.
    pub previous_config_snapshot: Option<Zeroizing<Vec<u8>>>,
}

/// Result of a successful first prepare on the host.
pub struct RemoteProxyPrepareResult {
    /// The host's durable `Prepared` acknowledgement.
    pub receipt: RemoteProxyReceipt,
    /// Exact previous proxy configuration bytes whose digest is in `receipt`.
    pub previous_config_snapshot: Zeroizing<Vec<u8>>,
}

/// Authenticated host-side proxy mutation boundary used by the coordinator.
///
/// Implementations must reject a mismatched engine, host, deployment ID,
/// deployment fence, candidate digest, or workload identity. `inspect` must
/// be read-only and may return `None` only when the host can prove no external
/// mutation was dispatched. All mutating methods must be idempotent by the
/// immutable transaction identity and must return receipts that describe
/// observed state, not merely accepted commands.
#[async_trait]
pub trait RemoteProxyHostControllerPort: Send + Sync {
    /// Proxy engine managed by this controller.
    fn engine(&self) -> ProxyEngine;

    /// Stage a candidate without making it publicly active and capture the
    /// exact prior configuration. The candidate and prior state must be
    /// durable before a `Prepared` receipt is returned.
    async fn prepare_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyPrepareResult, AppError>;

    /// Read one durable host operation without changing proxy state.
    async fn inspect_remote_route_operation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<Option<RemoteProxyHostOperation>, AppError>;

    /// Apply only the already-staged candidate for the exact operation.
    async fn commit_remote_route(
        &self,
        operation_id: Uuid,
        operation_sha256: &str,
    ) -> Result<RemoteProxyReceipt, AppError>;

    /// Independently observe the running proxy worker for one hostname.
    async fn readback_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyReadback, AppError>;

    /// Restore the exact previous configuration using a generation CAS.
    /// `previous_config_snapshot` is authenticated plaintext loaded from the
    /// coordinator's encrypted store; implementations must not accept a
    /// different snapshot or use it to overwrite unrelated operator state.
    async fn restore_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
        prepared_receipt: &RemoteProxyReceipt,
        previous_config_snapshot: &[u8],
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyReceipt, AppError>;
}

/// Coordinator failure. Errors intentionally identify operation boundaries
/// without including captured proxy configuration or key material.
#[derive(Debug, Error)]
pub enum RemoteProxyCoordinatorError {
    /// Core validation, journal, or host-controller operation failed.
    #[error(transparent)]
    App(#[from] AppError),
    /// Encrypted snapshot storage rejected an operation.
    #[error(transparent)]
    Snapshot(#[from] SnapshotStoreError),
    /// The prepared snapshot/journal handoff failed.
    #[error(transparent)]
    SnapshotJournal(#[from] SnapshotJournalError),
    /// Tokio's bounded blocking worker failed.
    #[error("snapshot blocking worker failed: {0}")]
    Blocking(#[from] JoinError),
    /// The journal and host controller cannot be reconciled automatically.
    #[error("remote proxy operation {operation_id} requires reconciliation: {reason}")]
    ReconciliationRequired { operation_id: Uuid, reason: &'static str },
    /// A persisted record did not have the state required by the requested
    /// operation. This is a caller/state-machine error, not a retry hint.
    #[error("remote proxy operation {operation_id} is in an invalid phase for {action}")]
    InvalidPhase { operation_id: Uuid, action: &'static str },
}

/// Host-side remote-proxy transaction coordinator.
///
/// A coordinator instance has one stable lease owner UUID. Deployments should
/// generate a fresh owner UUID per process start. Leases are bounded to 5–300
/// seconds; concrete host operations must have deadlines shorter than the
/// selected lease or a future lease-renewal increment must be integrated.
pub struct RemoteProxyCoordinator {
    journal: Arc<dyn RemoteProxyJournalPort>,
    host: Arc<dyn RemoteProxyHostControllerPort>,
    snapshots: Arc<SnapshotStore>,
    owner_id: Uuid,
    lease_seconds: u32,
    lock_timeout: Duration,
}

impl std::fmt::Debug for RemoteProxyCoordinator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteProxyCoordinator")
            .field("owner_id", &self.owner_id)
            .field("lease_seconds", &self.lease_seconds)
            .field("lock_timeout", &self.lock_timeout)
            .finish_non_exhaustive()
    }
}

impl RemoteProxyCoordinator {
    /// Construct a coordinator with a validated process owner, lease window,
    /// and snapshot-lock timeout.
    pub fn new(
        journal: Arc<dyn RemoteProxyJournalPort>,
        host: Arc<dyn RemoteProxyHostControllerPort>,
        snapshots: Arc<SnapshotStore>,
        owner_id: Uuid,
        lease_seconds: u32,
        lock_timeout: Duration,
    ) -> Result<Self, RemoteProxyCoordinatorError> {
        if owner_id.is_nil() {
            return Err(AppError::validation("remote proxy coordinator owner UUID must be non-nil").into());
        }
        if !(MIN_LEASE_SECONDS..=MAX_LEASE_SECONDS).contains(&lease_seconds) {
            return Err(AppError::validation("remote proxy coordinator lease must be between 5 and 300 seconds").into());
        }
        if lock_timeout.is_zero() || lock_timeout > Duration::from_secs(30) {
            return Err(AppError::validation("snapshot lock timeout must be between 1 ms and 30 seconds").into());
        }
        Ok(Self { journal, host, snapshots, owner_id, lease_seconds, lock_timeout })
    }

    /// Record intent, stage the exact route on the host, persist the encrypted
    /// prior configuration, then atomically pin the prepared receipt in the
    /// journal. Repeated calls for the same immutable transaction are
    /// idempotent; a different transaction under the same operation ID is
    /// rejected by the journal.
    pub async fn prepare(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyJournalRecord, RemoteProxyCoordinatorError> {
        self.validate_controller(transaction)?;
        let initial = self.journal.begin_remote_proxy_operation(transaction).await?;
        match initial.phase {
            RemoteProxyJournalPhase::Prepared => {
                self.verify_record_snapshot(&initial).await?;
                return Ok(initial);
            }
            RemoteProxyJournalPhase::Committed
            | RemoteProxyJournalPhase::Restored
            | RemoteProxyJournalPhase::NeedsOperator => return Ok(initial),
            RemoteProxyJournalPhase::Intent => {}
        }

        let claimed = self.claim(transaction.operation_id).await?;
        if claimed.phase != RemoteProxyJournalPhase::Intent {
            self.verify_record_snapshot(&claimed).await?;
            return Ok(claimed);
        }

        // Inspect first so a retry after a process crash does not issue a
        // second prepare when the host already staged the candidate.
        let host_state = self.host.inspect_remote_route_operation(transaction).await?;
        let prepared = match host_state {
            None => self.host.prepare_remote_route(transaction).await?,
            Some(operation) if operation.receipt.phase == RemoteProxyReceiptPhase::Prepared => {
                let snapshot = operation.previous_config_snapshot.ok_or(
                    RemoteProxyCoordinatorError::ReconciliationRequired {
                        operation_id: transaction.operation_id,
                        reason: "host has a prepared operation but cannot export its unjournaled rollback snapshot",
                    },
                )?;
                RemoteProxyPrepareResult { receipt: operation.receipt, previous_config_snapshot: snapshot }
            }
            Some(_) => {
                return Err(RemoteProxyCoordinatorError::ReconciliationRequired {
                    operation_id: transaction.operation_id,
                    reason: "host reports an effect while the journal is still Intent",
                });
            }
        };
        let lease = claimed.lease.clone().ok_or_else(|| {
            AppError::internal("claimed remote proxy intent has no durable lease")
        })?;
        self.persist_prepared(transaction, prepared, &lease).await
    }

    /// Commit a journaled prepared route. Before dispatch, the encrypted
    /// rollback snapshot is authenticated and checked against the journal.
    /// After dispatch, a terminal journal transition requires a matching host
    /// receipt and independent active-worker readback.
    pub async fn commit(
        &self,
        operation_id: Uuid,
    ) -> Result<RemoteProxyJournalRecord, RemoteProxyCoordinatorError> {
        let current = self.journal.get_remote_proxy_operation(operation_id).await?
            .ok_or(AppError::NotFound("remote proxy operation"))?;
        match current.phase {
            RemoteProxyJournalPhase::Committed
            | RemoteProxyJournalPhase::Restored
            | RemoteProxyJournalPhase::NeedsOperator => return Ok(current),
            RemoteProxyJournalPhase::Intent => {
                return Err(RemoteProxyCoordinatorError::InvalidPhase { operation_id, action: "commit" });
            }
            RemoteProxyJournalPhase::Prepared => {}
        }
        self.validate_controller(&current.transaction)?;
        let claimed = self.claim(operation_id).await?;
        if claimed.phase != RemoteProxyJournalPhase::Prepared {
            return Err(RemoteProxyCoordinatorError::InvalidPhase { operation_id, action: "commit" });
        }
        let lease = claimed.lease.clone().ok_or_else(|| AppError::internal("prepared operation has no lease"))?;
        let prepared_receipt = claimed.prepared_receipt.as_ref().ok_or_else(|| {
            AppError::internal("prepared journal operation has no prepared receipt")
        })?;
        self.verify_record_snapshot(&claimed).await?;
        let request_sha256 = claimed.request_sha256.clone();

        let host_state = self.host.inspect_remote_route_operation(&claimed.transaction).await?
            .ok_or(RemoteProxyCoordinatorError::ReconciliationRequired {
                operation_id,
                reason: "journal is Prepared but host cannot prove the operation exists",
            })?;
        let receipt = match host_state.receipt.phase {
            RemoteProxyReceiptPhase::Prepared => {
                if &host_state.receipt != prepared_receipt {
                    return Err(RemoteProxyCoordinatorError::ReconciliationRequired {
                        operation_id,
                        reason: "host prepared receipt differs from the immutable journal receipt",
                    });
                }
                self.host.commit_remote_route(operation_id, &request_sha256).await?
            }
            RemoteProxyReceiptPhase::Committed
            | RemoteProxyReceiptPhase::Restored
            | RemoteProxyReceiptPhase::NeedsOperator => host_state.receipt,
        };
        self.finish_from_host_receipt(&claimed, &receipt, &lease).await?;
        self.journal.get_remote_proxy_operation(operation_id).await?
            .ok_or_else(|| AppError::internal("finished remote proxy operation disappeared").into())
    }

    /// Compensate an operation whose host proxy has committed but whose
    /// journal is still `Prepared` (for example, the coordinator crashed
    /// after proxy activation and before the terminal journal write). This is
    /// not a post-commit rollback API: terminal journal rows are immutable and
    /// require a distinct compensating transaction in a later increment.
    ///
    /// The exact candidate must be active at `transaction.generation` before
    /// restoration is dispatched. The prior encrypted snapshot is loaded and
    /// authenticated first, and the terminal `Restored` journal write occurs
    /// only after the host receipt and independent worker readback prove the
    /// prior route or its prior absence at `restore_generation`.
    pub async fn restore_prepared(
        &self,
        operation_id: Uuid,
        restore_generation: u64,
    ) -> Result<RemoteProxyJournalRecord, RemoteProxyCoordinatorError> {
        let current = self.journal.get_remote_proxy_operation(operation_id).await?
            .ok_or(AppError::NotFound("remote proxy operation"))?;
        if current.phase != RemoteProxyJournalPhase::Prepared {
            return Err(RemoteProxyCoordinatorError::InvalidPhase { operation_id, action: "restore prepared operation" });
        }
        self.validate_controller(&current.transaction)?;
        if restore_generation <= current.transaction.generation {
            return Err(AppError::validation("restore generation must be greater than the candidate generation").into());
        }
        let claimed = self.claim(operation_id).await?;
        if claimed.phase != RemoteProxyJournalPhase::Prepared {
            return Err(RemoteProxyCoordinatorError::InvalidPhase { operation_id, action: "restore prepared operation" });
        }
        let lease = claimed.lease.clone().ok_or_else(|| AppError::internal("prepared operation has no lease"))?;
        let prepared_receipt = claimed.prepared_receipt.as_ref().ok_or_else(|| {
            AppError::internal("prepared operation has no immutable prepared receipt")
        })?;
        let previous_config = self.load_record_snapshot(&claimed).await?;
        let host_state = self.host.inspect_remote_route_operation(&claimed.transaction).await?
            .ok_or(RemoteProxyCoordinatorError::ReconciliationRequired {
                operation_id,
                reason: "journal is Prepared but host cannot prove the operation exists",
            })?;
        if host_state.receipt.phase != RemoteProxyReceiptPhase::Committed {
            return Err(RemoteProxyCoordinatorError::ReconciliationRequired {
                operation_id,
                reason: "compensation requires proof that the exact candidate was committed on the host",
            });
        }
        host_state.receipt.validate_transition_from_prepared(&claimed.transaction, prepared_receipt)?;
        let active = self.host.readback_remote_route(&claimed.transaction).await?;
        active.validate_committed(&claimed.transaction)?;

        let restored = self.host.restore_remote_route(
            &claimed.transaction,
            prepared_receipt,
            previous_config.as_slice(),
            claimed.transaction.generation,
            restore_generation,
        ).await?;
        restored.validate_transition_from_prepared(&claimed.transaction, prepared_receipt)?;
        if restored.phase != RemoteProxyReceiptPhase::Restored {
            return Err(AppError::validation("host compensation did not return a Restored receipt").into());
        }
        let readback = self.host.readback_remote_route(&claimed.transaction).await?;
        validate_restored_readback(&readback, &claimed.transaction, prepared_receipt, &restored)?;
        self.journal.finish_remote_proxy_operation(&claimed.transaction, &restored, &lease).await?;
        self.journal.get_remote_proxy_operation(operation_id).await?
            .ok_or_else(|| AppError::internal("restored remote proxy operation disappeared").into())
    }

    /// Reconcile all currently recoverable journal rows, oldest first. An
    /// `Intent` may be safely retried only when the host proves there is no
    /// operation, or when it can return the exact prior bytes for a staged
    /// prepared operation. Prepared records are committed or reconciled from
    /// authenticated host receipts and independent worker readback.
    pub async fn recover(
        &self,
        limit: u32,
    ) -> Result<Vec<RemoteProxyJournalRecord>, RemoteProxyCoordinatorError> {
        let pending = self.journal.list_recoverable_remote_proxy_operations(limit).await?;
        let mut completed = Vec::with_capacity(pending.len());
        for record in pending {
            let operation_id = record.transaction.operation_id;
            let prepared = match record.phase {
                RemoteProxyJournalPhase::Intent => self.prepare(&record.transaction).await?,
                RemoteProxyJournalPhase::Prepared => record,
                RemoteProxyJournalPhase::Committed
                | RemoteProxyJournalPhase::Restored
                | RemoteProxyJournalPhase::NeedsOperator => continue,
            };
            if prepared.phase == RemoteProxyJournalPhase::Prepared {
                completed.push(self.commit(operation_id).await?);
            } else {
                completed.push(prepared);
            }
        }
        Ok(completed)
    }

    async fn persist_prepared(
        &self,
        transaction: &RemoteProxyTransaction,
        prepared: RemoteProxyPrepareResult,
        lease: &RemoteProxyJournalLease,
    ) -> Result<RemoteProxyJournalRecord, RemoteProxyCoordinatorError> {
        let previous_config_snapshot = prepared.previous_config_snapshot;
        prepared.receipt.validate_for(transaction)?;
        if previous_config_snapshot.len() as u64 > 64 * 1024 * 1024 {
            return Err(AppError::validation("previous proxy configuration exceeds 64 MiB").into());
        }
        let snapshot_id = Uuid::new_v4();
        let record = persist_prepared_with_snapshot(
            Arc::clone(&self.snapshots),
            self.journal.as_ref(),
            transaction,
            &prepared.receipt,
            snapshot_id,
            previous_config_snapshot,
            lease,
            self.lock_timeout,
        ).await?;
        Ok(record)
    }

    async fn finish_from_host_receipt(
        &self,
        record: &RemoteProxyJournalRecord,
        receipt: &RemoteProxyReceipt,
        lease: &RemoteProxyJournalLease,
    ) -> Result<(), RemoteProxyCoordinatorError> {
        let prepared = record.prepared_receipt.as_ref().ok_or_else(|| {
            AppError::internal("prepared journal receipt disappeared during reconciliation")
        })?;
        receipt.validate_transition_from_prepared(&record.transaction, prepared)?;
        match receipt.phase {
            RemoteProxyReceiptPhase::Committed => {
                let readback = self.host.readback_remote_route(&record.transaction).await?;
                readback.validate_committed(&record.transaction)?;
            }
            RemoteProxyReceiptPhase::Restored => {
                let readback = self.host.readback_remote_route(&record.transaction).await?;
                validate_restored_readback(&readback, &record.transaction, prepared, receipt)?;
            }
            RemoteProxyReceiptPhase::NeedsOperator => {
                // A NeedsOperator receipt is terminal and deliberately keeps
                // the snapshot referenced. Operator workflow performs further
                // inspection; this path does not infer a successful route.
            }
            RemoteProxyReceiptPhase::Prepared => {
                return Err(AppError::validation("host reconciliation returned a non-terminal prepared receipt").into());
            }
        }
        self.journal.finish_remote_proxy_operation(&record.transaction, receipt, lease).await?;
        Ok(())
    }

    async fn claim(
        &self,
        operation_id: Uuid,
    ) -> Result<RemoteProxyJournalRecord, RemoteProxyCoordinatorError> {
        Ok(self.journal.claim_remote_proxy_operation(
            operation_id, self.owner_id, self.lease_seconds,
        ).await?)
    }

    async fn verify_record_snapshot(
        &self,
        record: &RemoteProxyJournalRecord,
    ) -> Result<(), RemoteProxyCoordinatorError> {
        let (identity, digest) = snapshot_identity_and_digest(record)?;
        let store = Arc::clone(&self.snapshots);
        tokio::task::spawn_blocking(move || store.verify(identity, &digest)).await??;
        Ok(())
    }

    async fn load_record_snapshot(
        &self,
        record: &RemoteProxyJournalRecord,
    ) -> Result<Zeroizing<Vec<u8>>, RemoteProxyCoordinatorError> {
        let (identity, digest) = snapshot_identity_and_digest(record)?;
        let store = Arc::clone(&self.snapshots);
        let (descriptor, bytes) = tokio::task::spawn_blocking(move || store.read(identity)).await??;
        if descriptor.plaintext_sha256 != digest {
            return Err(SnapshotStoreError::Integrity("journal snapshot digest differs from authenticated snapshot").into());
        }
        Ok(Zeroizing::new(bytes))
    }

    fn validate_controller(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<(), RemoteProxyCoordinatorError> {
        transaction.validate()?;
        if self.host.engine() != transaction.engine {
            return Err(AppError::validation("remote proxy transaction engine does not match the selected host controller").into());
        }
        Ok(())
    }
}



#[async_trait]
impl RemoteProxyActivationDispatchPort for RemoteProxyCoordinator {
    async fn dispatch(
        &self,
        activation: AuthenticatedRemoteProxyActivation,
    ) -> Result<RemoteProxyActivationDispatchResult, AppError> {
        let request = activation.request();
        let transaction = request.transaction.clone();
        let request_id = request.request_id;
        let operation_id = transaction.operation_id;
        let action = request.action;

        let (journal_phase, receipt, readback) = match action {
            RemoteProxyActivationAction::Prepare => {
                let record = self.prepare(&transaction).await
                    .map_err(|error| AppError::upstream(format!("remote proxy prepare failed: {error}")))?;
                (
                    Some(record.phase),
                    record.latest_receipt.clone().or(record.prepared_receipt.clone()),
                    None,
                )
            }
            RemoteProxyActivationAction::Inspect => {
                let record = self.journal.get_remote_proxy_operation(operation_id).await?;
                if let Some(record) = record.as_ref() {
                    if record.transaction != transaction {
                        return Err(AppError::validation("activation inspect transaction differs from durable operation"));
                    }
                    if record.phase == RemoteProxyJournalPhase::Prepared {
                        self.verify_record_snapshot(record).await
                            .map_err(|error| AppError::upstream(format!("remote proxy snapshot verification failed: {error}")))?;
                    }
                }
                let host_state = self.host.inspect_remote_route_operation(&transaction).await?;
                if let Some(record) = record.as_ref() {
                    if record.phase != RemoteProxyJournalPhase::Intent && host_state.is_none() {
                        return Err(AppError::upstream("durable remote proxy operation is missing from the host journal"));
                    }
                    if let (Some(prepared), Some(host_state)) = (record.prepared_receipt.as_ref(), host_state.as_ref()) {
                        if host_state.receipt.phase == RemoteProxyReceiptPhase::Prepared {
                            if &host_state.receipt != prepared {
                                return Err(AppError::validation("host prepared receipt differs from the durable coordinator receipt"));
                            }
                        } else {
                            host_state.receipt.validate_transition_from_prepared(&transaction, prepared)?;
                        }
                    }
                }
                let host_receipt = host_state.map(|state| state.receipt);
                let journal_phase = record.as_ref().map(|record| record.phase);
                let receipt = host_receipt.or_else(|| record.as_ref().and_then(|record| {
                    record.latest_receipt.clone().or(record.prepared_receipt.clone())
                }));
                (journal_phase, receipt, None)
            }
            RemoteProxyActivationAction::Commit => {
                let record = self.commit(operation_id).await
                    .map_err(|error| AppError::upstream(format!("remote proxy commit failed: {error}")))?;
                (
                    Some(record.phase),
                    record.latest_receipt.clone().or(record.prepared_receipt.clone()),
                    None,
                )
            }
            RemoteProxyActivationAction::Readback => {
                let observed = self.host.readback_remote_route(&transaction).await?;
                if observed.engine != transaction.engine
                    || observed.server_id != transaction.server_id()
                    || observed.host != transaction.host()
                {
                    return Err(AppError::validation("remote proxy worker readback target mismatch"));
                }
                (None, None, Some(observed))
            }
            RemoteProxyActivationAction::Restore => {
                let restore_generation = request.restore_generation.ok_or_else(|| {
                    AppError::validation("authenticated restore request is missing restore_generation")
                })?;
                let record = self.restore_prepared(operation_id, restore_generation).await
                    .map_err(|error| AppError::upstream(format!("remote proxy restore failed: {error}")))?;
                (
                    Some(record.phase),
                    record.latest_receipt.clone().or(record.prepared_receipt.clone()),
                    None,
                )
            }
        };

        let result = RemoteProxyActivationDispatchResult {
            schema_version: 1,
            request_id,
            operation_id,
            action,
            journal_phase,
            receipt,
            readback,
        };
        result.validate_for(&activation)?;
        Ok(result)
    }
}

fn snapshot_identity_and_digest(
    record: &RemoteProxyJournalRecord,
) -> Result<(SnapshotIdentity, String), RemoteProxyCoordinatorError> {
    let snapshot_id = record.snapshot_id.ok_or_else(|| {
        AppError::Storage("prepared remote proxy journal row has no snapshot ID".into())
    })?;
    let digest = record.snapshot_sha256.clone().ok_or_else(|| {
        AppError::Storage("prepared remote proxy journal row has no snapshot digest".into())
    })?;
    Ok((SnapshotIdentity::new(record.transaction.operation_id, snapshot_id)?, digest))
}

fn validate_restored_readback(
    readback: &RemoteProxyReadback,
    transaction: &RemoteProxyTransaction,
    prepared: &RemoteProxyReceipt,
    restored: &RemoteProxyReceipt,
) -> Result<(), AppError> {
    let restore_generation = restored.restore_generation.ok_or_else(|| {
        AppError::validation("restored receipt is missing restore generation")
    })?;
    if readback.engine != transaction.engine
        || readback.server_id != transaction.server_id()
        || readback.app_id != transaction.app_id()
        || readback.deployment_id != transaction.deployment_id()
        || readback.deployment_fence != transaction.deployment_fence
        || readback.host != transaction.host()
        || readback.observed_generation != restore_generation
        || readback.route_present != prepared.previous_route_present
        || readback.candidate_sha256.as_deref() != prepared.previous_candidate_sha256.as_deref()
    {
        return Err(AppError::validation("restore readback does not prove exact prior route state at restore generation"));
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::{
        domain::{AppId, DeploymentId, Timestamp},
        ports::{RemoteRouteCandidate, RemoteRouteConfigFormat, RemoteUpstream},
    };

    fn transaction() -> RemoteProxyTransaction {
        let upstream = RemoteUpstream {
            app_id: AppId::generate(),
            deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(),
            address: "127.0.0.1".parse().expect("loopback IP"),
            port: 9443,
            tls_server_name: "agent-01.fleet.internal".into(),
            identity_generation: 1,
            trust_bundle_sha256: "a".repeat(64),
            client_certificate_sha256: "b".repeat(64),
        };
        RemoteProxyTransaction {
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            engine: ProxyEngine::Caddy,
            generation: 2,
            expected_previous_generation: 1,
            deployment_fence: 1,
            candidate: RemoteRouteCandidate {
                format: RemoteRouteConfigFormat::CaddyJsonV1,
                host: "app.example.com".into(),
                upstream,
                route_id: "route-app.example.com".into(),
                client_key_sha256: "c".repeat(64),
                config_sha256: "d".repeat(64),
                config: serde_json::json!({}),
            },
        }
    }

    fn prepared_receipt(transaction: &RemoteProxyTransaction) -> RemoteProxyReceipt {
        RemoteProxyReceipt {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: "e".repeat(64),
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
            observed_candidate_sha256: None,
            previous_route_present: false,
            previous_candidate_sha256: None,
            previous_config_sha256: "f".repeat(64),
            restore_generation: None,
            observed_at: Timestamp::now(),
        }
    }

    #[test]
    fn snapshot_binding_rejects_missing_identity_or_digest() {
        let transaction = transaction();
        let mut record = RemoteProxyJournalRecord {
            transaction,
            request_sha256: "1".repeat(64),
            phase: RemoteProxyJournalPhase::Prepared,
            prepared_receipt: None,
            latest_receipt: None,
            snapshot_id: None,
            snapshot_sha256: Some("2".repeat(64)),
            lease: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        assert!(snapshot_identity_and_digest(&record).is_err());
        record.snapshot_id = Some(Uuid::new_v4());
        record.snapshot_sha256 = None;
        assert!(snapshot_identity_and_digest(&record).is_err());
        record.snapshot_sha256 = Some("2".repeat(64));
        let (identity, digest) = snapshot_identity_and_digest(&record).expect("valid journal binding");
        assert_eq!(identity.operation_id, record.transaction.operation_id);
        assert_eq!(identity.snapshot_id, record.snapshot_id.expect("snapshot ID"));
        assert_eq!(digest, "2".repeat(64));
    }

    #[test]
    fn restored_readback_proves_prior_route_absence_at_new_generation() {
        let transaction = transaction();
        let prepared = prepared_receipt(&transaction);
        let mut restored = prepared.clone();
        restored.phase = RemoteProxyReceiptPhase::Restored;
        restored.restore_generation = Some(3);
        restored.observed_generation = 3;
        let readback = RemoteProxyReadback {
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            observed_generation: 3,
            route_present: false,
            candidate_sha256: None,
            observed_at: Timestamp::now(),
        };
        validate_restored_readback(&readback, &transaction, &prepared, &restored)
            .expect("exact prior absence is proven");
    }

    #[test]
    fn restored_readback_rejects_generation_and_route_substitution() {
        let transaction = transaction();
        let prepared = prepared_receipt(&transaction);
        let mut restored = prepared.clone();
        restored.phase = RemoteProxyReceiptPhase::Restored;
        restored.restore_generation = Some(3);
        restored.observed_generation = 3;
        let mut readback = RemoteProxyReadback {
            engine: transaction.engine,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            observed_generation: 4,
            route_present: false,
            candidate_sha256: None,
            observed_at: Timestamp::now(),
        };
        assert!(validate_restored_readback(&readback, &transaction, &prepared, &restored).is_err());
        readback.observed_generation = 3;
        readback.route_present = true;
        readback.candidate_sha256 = Some("9".repeat(64));
        assert!(validate_restored_readback(&readback, &transaction, &prepared, &restored).is_err());
    }
}
