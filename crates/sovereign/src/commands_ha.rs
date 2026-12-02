//! Sovereign HA operations (P21).
//!
//! Status and local provisioning are deliberately separate from cluster
//! mutation. Membership, migration, and restore commands require explicit
//! confirmation tokens and a durable operation journal.

use std::{fs, path::Path};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use sovereign_dr::SecretString;
use sovereign_ha::{
    inspect_sqlite_freeze, prepare_sqlite_snapshot, thaw_sqlite_source, ClusterHealth,
    NodeProvisionSpec, RqliteAdminClient, RqliteBackupClient, RqliteClient,
    RqliteConfig, RqliteFencingStore, RqliteMigrationClient, RqliteOperationStore,
    RqliteRestoreClient, LifecycleJournal,
};
use uuid::Uuid;

use crate::{
    cli::{Cmd, HaCmd},
    commands::Dispatch,
    exit::AppExit,
    output::{Envelope, Output},
};

const MAX_SPEC_BYTES: u64 = 1024 * 1024;
const MIN_DR_PASSPHRASE_CHARS: usize = 12;

pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let ha_cmd = match cmd {
        Cmd::Ha { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };

    match ha_cmd {
        HaCmd::Status => inspect_status(out).await,
        HaCmd::PendingOperations { journal_dir } => pending_operations(out, journal_dir),
        HaCmd::ReconcileOperation { operation_id, journal_dir } => reconcile_operation(out, *operation_id, journal_dir).await,
        HaCmd::ProvisionInitial { inventory, node_id, data_dir, environment_file, confirm } => {
            provision_initial(out, inventory, node_id, data_dir, environment_file, confirm)
        }
        HaCmd::ProvisionReplacement { spec, existing_raft, existing_failure_domains, data_dir, environment_file, confirm } => {
            provision_replacement(out, spec, existing_raft, existing_failure_domains, data_dir, environment_file, confirm)
        }
        HaCmd::JoinReadReplicaIntent { spec, existing_failure_domains, actor, journal_dir, confirm } => {
            begin_read_replica_join(out, spec, existing_failure_domains, actor, journal_dir, confirm).await
        }
        HaCmd::VerifyReadReplicaJoin { spec, operation_id, journal_dir } => {
            verify_read_replica_join(out, spec, *operation_id, journal_dir).await
        }
        HaCmd::PromoteReadReplica { node_id, replica_https_origin, verified_join_operation_id, actor, journal_dir, confirm } => {
            promote_read_replica(out, node_id, replica_https_origin, *verified_join_operation_id, actor, journal_dir, confirm).await
        }
        HaCmd::DemoteVoter { node_id, verified_promotion_operation_id, actor, journal_dir, confirm } => {
            demote_voter(out, node_id, *verified_promotion_operation_id, actor, journal_dir, confirm).await
        }
        HaCmd::AttestDrain { node_id, actor, journal_dir, confirm } => {
            attest_drain(out, node_id, actor, journal_dir, confirm).await
        }
        HaCmd::RemoveDrainedNode { node_id, drain_attestation_id, actor, journal_dir, confirm } => {
            remove_drained_node(out, node_id, *drain_attestation_id, actor, journal_dir, confirm).await
        }
        HaCmd::InstallDataSchema { confirm } => install_data_schema(out, confirm).await,
        HaCmd::PrepareMigration { source_db, snapshot_dir, expected_schema_version, freeze_attestation } => {
            prepare_migration(out, source_db, snapshot_dir, *expected_schema_version, freeze_attestation).await
        }
        HaCmd::InspectMigrationFreeze { source_db } => inspect_migration_freeze(out, source_db),
        HaCmd::ThawMigration { source_db, freeze_id, actor, reason, confirm } => {
            thaw_migration(out, source_db, *freeze_id, actor, reason, confirm)
        }
        HaCmd::BootMigration { snapshot_dir, actor, journal_dir, confirm } => {
            boot_migration(out, snapshot_dir, actor, journal_dir, confirm).await
        }
        HaCmd::BackupCreate { destination, source_cluster, max_bytes } => {
            create_backup(out, destination, source_cluster, *max_bytes).await
        }
        HaCmd::BackupRestore { bundle, actor, journal_dir, confirm } => {
            restore_backup(out, bundle, actor, journal_dir, confirm).await
        }
    }
}

async fn inspect_status(out: &Output) -> Dispatch {
    let config = match RqliteConfig::from_env() {
        Ok(config) => config,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    let client = match RqliteClient::new(config) {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    let report = match client.inspect().await {
        Ok(report) => report,
        Err(error) => return report_error(out, AppExit::Unavailable, error.to_string()),
    };
    let health = report.health;
    let message = format!(
        "HA control plane is {}: {}/{} voting nodes reachable; quorum required {}; leader {}",
        health.as_str(), report.reachable_voters, report.expected_voters,
        report.quorum_required, report.leader_id.as_deref().unwrap_or("none")
    );
    if matches!(out.format(), crate::output::Format::Text) {
        let _ = out.text(&message);
        for node in &report.nodes {
            let role = if node.voter { "voter" } else { "read-replica" };
            let state = if node.reachable { "reachable" } else { "unreachable" };
            let leader = if node.leader { ", leader" } else { "" };
            let _ = out.text(&format!("  {}: {}{} ({}, {})", node.id, role, leader, state, node.raft_addr));
        }
        return match health {
            ClusterHealth::Healthy => Dispatch::Ok,
            ClusterHealth::Degraded => Dispatch::Err(AppExit::Partial),
            ClusterHealth::Unavailable => Dispatch::Err(AppExit::Unavailable),
        };
    }
    match health {
        ClusterHealth::Healthy => {
            let mut envelope = Envelope::ok(report);
            envelope.message = Some(message);
            let _ = out.success(&envelope);
            Dispatch::Ok
        }
        ClusterHealth::Degraded => {
            let envelope = Envelope::err(AppExit::Partial, report, message);
            let _ = out.error(&envelope);
            Dispatch::Err(AppExit::Partial)
        }
        ClusterHealth::Unavailable => {
            let envelope = Envelope::err(AppExit::Unavailable, report, message);
            let _ = out.error(&envelope);
            Dispatch::Err(AppExit::Unavailable)
        }
    }
}

fn pending_operations(out: &Output, journal_dir: &Path) -> Dispatch {
    let journal = match LifecycleJournal::new(journal_dir) {
        Ok(journal) => journal,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    let pending = match journal.pending() {
        Ok(pending) => pending,
        Err(error) => return report_error(out, AppExit::Upstream, error.to_string()),
    };
    let operations = pending.into_iter().map(|operation| {
        let latest = operation.latest();
        json!({
            "operation_id": operation.operation_id,
            "action": latest.map(|event| event.action.as_str()),
            "node_id": latest.map(|event| event.node_id.as_str()),
            "phase": latest.map(|event| event.phase),
            "sequence": latest.map(|event| event.sequence),
            "requires_reconciliation": operation.requires_reconciliation(),
        })
    }).collect::<Vec<_>>();
    report_success(out, json!({"pending_count":operations.len(),"operations":operations}), "Pending operations are evidence of incomplete workflows. Reconcile the real cluster state before attempting any further mutation.")
}

async fn reconcile_operation(out: &Output, operation_id: Uuid, journal_dir: &Path) -> Dispatch {
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.reconcile_operation(operation_id, journal_dir).await {
        Ok(()) => report_success(out, json!({"operation_id":operation_id,"phase":"verified"}), "Membership postcondition verified from current cluster topology. No membership mutation was retried."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

fn provision_initial(
    out: &Output,
    inventory_path: &Path,
    node_id: &str,
    data_dir: &Path,
    environment_file: &Path,
    confirm: &str,
) -> Dispatch {
    if confirm != format!("PROVISION {node_id}") {
        return report_error(out, AppExit::Refused, format!("confirmation must equal `PROVISION {node_id}`"));
    }
    let nodes: Vec<NodeProvisionSpec> = match read_json_file(inventory_path) {
        Ok(nodes) => nodes,
        Err(error) => return report_error(out, AppExit::Usage, error),
    };
    if let Err(error) = NodeProvisionSpec::validate_cluster(&nodes) {
        return report_error(out, AppExit::Usage, error.to_string());
    }
    let Some(spec) = nodes.iter().find(|node| node.node_id == node_id) else {
        return report_error(out, AppExit::Usage, format!("node `{node_id}` is not present in inventory"));
    };
    if let Err(error) = spec.provision_initial_node(data_dir, environment_file) {
        return report_error(out, AppExit::Upstream, error.to_string());
    }
    report_success(out, json!({"node_id":node_id,"data_dir":data_dir,"environment_file":environment_file,"bootstrap_expect":3}), "Initial HA node identity and environment provisioned; distribute matching inventory and PKI to all three failure domains before starting services")
}

fn provision_replacement(
    out: &Output,
    spec_path: &Path,
    existing_raft: &[String],
    existing_failure_domains: &[String],
    data_dir: &Path,
    environment_file: &Path,
    confirm: &str,
) -> Dispatch {
    let spec: NodeProvisionSpec = match read_json_file(spec_path) {
        Ok(spec) => spec,
        Err(error) => return report_error(out, AppExit::Usage, error),
    };
    if confirm != format!("PROVISION-REPLACEMENT {}", spec.node_id) {
        return report_error(out, AppExit::Refused, format!("confirmation must equal `PROVISION-REPLACEMENT {}`", spec.node_id));
    }
    if let Err(error) = spec.provision_replacement(data_dir, environment_file, existing_raft, existing_failure_domains) {
        return report_error(out, AppExit::Upstream, error.to_string());
    }
    report_success(out, json!({"node_id":spec.node_id,"data_dir":data_dir,"environment_file":environment_file,"join_addresses":existing_raft,"failure_domain":spec.failure_domain,"initial_role":"non_voting_read_replica"}), "Replacement provisioned as a non-voting read replica. Record join intent, start rqlite-read-replica@.service, verify catch-up, then explicitly promote only after health checks.")
}

async fn begin_read_replica_join(out: &Output, spec_path: &Path, existing_failure_domains: &[String], actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let spec: NodeProvisionSpec = match read_json_file(spec_path) {
        Ok(spec) => spec,
        Err(error) => return report_error(out, AppExit::Usage, error),
    };
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.begin_read_replica_join(&spec, existing_failure_domains, confirm, actor, journal_dir).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"node_id":spec.node_id,"phase":"intent","role":"non_voting_read_replica"}), "Read-replica join intent durably recorded. Start rqlite-read-replica@.service; voter quorum is unchanged.") ,
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn verify_read_replica_join(out: &Output, spec_path: &Path, operation_id: Uuid, journal_dir: &Path) -> Dispatch {
    let spec: NodeProvisionSpec = match read_json_file(spec_path) {
        Ok(spec) => spec,
        Err(error) => return report_error(out, AppExit::Usage, error),
    };
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.verify_read_replica_join(operation_id, &spec, journal_dir).await {
        Ok(()) => report_success(out, json!({"operation_id":operation_id,"node_id":spec.node_id,"phase":"verified","role":"non_voting_read_replica"}), "Read replica is visible and reachable as a non-voter. Verify replication lag and application-level readiness before promotion.") ,
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn promote_read_replica(out: &Output, node_id: &str, replica_https_origin: &str, join_id: Uuid, actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.promote_read_replica(node_id, confirm, actor, journal_dir, join_id, replica_https_origin).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"node_id":node_id,"phase":"verified","voters":4}), "New voter promotion verified after the candidate passed rqlite readyz?sync and all four voters became reachable. Now select a reachable non-leader old voter for controlled demotion.") ,
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn demote_voter(out: &Output, node_id: &str, promotion_id: Uuid, actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.demote_voter(node_id, confirm, actor, journal_dir, promotion_id).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"node_id":node_id,"phase":"verified","voters":3}), "Old voter demoted and three-voter quorum restored. Stop the demoted node and settle its local jobs before recording drain attestation."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn attest_drain(out: &Output, node_id: &str, actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    let topology = match client.preflight().await {
        Ok(topology) => topology,
        Err(error) => return report_error(out, AppExit::Upstream, error.to_string()),
    };
    match client.record_drain_attestation(node_id, confirm, actor, journal_dir, &topology) {
        Ok(attestation_id) => report_success(out, json!({"attestation_id":attestation_id,"node_id":node_id,"phase":"verified"}), "Drain attestation recorded. It is an operator assertion, not a remote stop command; verify the node service is stopped and all local side effects are settled."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn remove_drained_node(out: &Output, node_id: &str, drain_id: Uuid, actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let client = match RqliteAdminClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.remove_drained_replica(node_id, confirm, actor, journal_dir, drain_id).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"node_id":node_id,"phase":"verified","voters":3}), "Drained non-voting node removed from cluster membership."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn install_data_schema(out: &Output, confirm: &str) -> Dispatch {
    if confirm != "INSTALL HA DATA SCHEMA" {
        return report_error(out, AppExit::Refused, "confirmation must equal `INSTALL HA DATA SCHEMA`".into());
    }
    let operations = match RqliteOperationStore::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    if let Err(error) = operations.install_receipt_schema().await {
        return report_error(out, AppExit::Upstream, error.to_string());
    }
    let fencing = match RqliteFencingStore::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    if let Err(error) = fencing.install_schema().await {
        return report_error(out, AppExit::Upstream, error.to_string());
    }
    report_success(out, json!({"receipt_schema":"installed","fencing_schema":"installed"}), "HA idempotency receipt and fencing schemas installed. No existing StoragePort methods were switched to rqlite by this command.")
}

async fn prepare_migration(out: &Output, source_db: &Path, snapshot_dir: &Path, expected_schema_version: i64, freeze_attestation: &str) -> Dispatch {
    let prepared = match prepare_sqlite_snapshot(source_db, freeze_attestation, expected_schema_version).await {
        Ok(prepared) => prepared,
        Err(error) => return report_error(out, AppExit::Upstream, error.to_string()),
    };
    let manifest = prepared.manifest.clone();
    if let Err(error) = prepared.persist_to_directory(snapshot_dir) {
        return report_error(out, AppExit::Upstream, error.to_string());
    }
    report_success(out, json!({"snapshot_dir":snapshot_dir,"manifest":manifest}), "Offline SQLite snapshot prepared and published with SHA-256 manifest. Keep all writers frozen until the isolated rqlite target is verified and the cutover is authorized.")
}

fn inspect_migration_freeze(out: &Output, source_db: &Path) -> Dispatch {
    match inspect_sqlite_freeze(source_db) {
        Ok(marker) => report_success(out, marker, "SQLite migration freeze marker is present. The source is intentionally read/write blocked until the cutover succeeds or an operator performs an audited thaw after rollback."),
        Err(error) => report_error(out, AppExit::Usage, error.to_string()),
    }
}

fn thaw_migration(out: &Output, source_db: &Path, freeze_id: Uuid, actor: &str, reason: &str, confirm: &str) -> Dispatch {
    match thaw_sqlite_source(source_db, freeze_id, actor, reason, confirm) {
        Ok(()) => report_success(out, json!({"freeze_id":freeze_id,"source_db":source_db,"thawed":true,"actor":actor,"reason":reason}), "SQLite writer freeze removed after a durable append-only thaw audit record. Confirm the HA cutover is rolled back before restarting the legacy writer."),
        Err(error) => report_error(out, AppExit::Refused, error.to_string()),
    }
}

async fn boot_migration(out: &Output, snapshot_dir: &Path, actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let prepared = match sovereign_ha::PreparedMigration::load_from_directory(snapshot_dir) {
        Ok(prepared) => prepared,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    let client = match RqliteMigrationClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.boot_isolated_node(&prepared, confirm, actor, journal_dir).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"phase":"verified","schema_version":prepared.manifest.schema_version,"data_epoch":prepared.manifest.data_epoch + 1}), "Isolated one-node migration boot verified. Join the remaining two voters only after review; do not expose public writes until application compatibility checks pass."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn create_backup(out: &Output, destination: &Path, source_cluster: &str, max_bytes: u64) -> Dispatch {
    let passphrase = match read_dr_passphrase() {
        Ok(passphrase) => passphrase,
        Err(error) => return report_error(out, AppExit::Usage, error),
    };
    let client = match RqliteBackupClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.create_encrypted_backup(destination, &passphrase, source_cluster, max_bytes).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"destination":destination}), "Encrypted rqlite backup bundle created after snapshot integrity, foreign-key, schema and data-epoch checks."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

async fn restore_backup(out: &Output, bundle: &Path, actor: &str, journal_dir: &Path, confirm: &str) -> Dispatch {
    let passphrase = match read_dr_passphrase() {
        Ok(passphrase) => passphrase,
        Err(error) => return report_error(out, AppExit::Usage, error),
    };
    let client = match RqliteRestoreClient::from_env() {
        Ok(client) => client,
        Err(error) => return report_error(out, AppExit::Usage, error.to_string()),
    };
    match client.restore_to_isolated_node(bundle, &passphrase, confirm, actor, journal_dir).await {
        Ok(operation_id) => report_success(out, json!({"operation_id":operation_id,"phase":"verified"}), "Encrypted backup restored and verified on an isolated one-node target; additional voters must be joined separately."),
        Err(error) => report_error(out, AppExit::Upstream, error.to_string()),
    }
}

fn read_json_file<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_SPEC_BYTES {
        return Err(format!("{} must be a non-empty regular file no larger than {MAX_SPEC_BYTES} bytes", path.display()));
    }
    let bytes = fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid JSON in {}: {error}", path.display()))
}

fn read_dr_passphrase() -> Result<SecretString, String> {
    let value = match std::env::var("SOVEREIGN_DR_PASSPHRASE") {
        Ok(value) if !value.is_empty() => value,
        Ok(_) => return Err("SOVEREIGN_DR_PASSPHRASE is set but empty".into()),
        Err(_) => rpassword::prompt_password("HA DR bundle passphrase: ")
            .map_err(|error| format!("read DR passphrase: {error}"))?,
    };
    if value.chars().count() < MIN_DR_PASSPHRASE_CHARS {
        return Err(format!("DR passphrase must contain at least {MIN_DR_PASSPHRASE_CHARS} characters"));
    }
    Ok(SecretString::from(value))
}

fn report_success<T: Serialize>(out: &Output, data: T, message: &str) -> Dispatch {
    let mut envelope = Envelope::ok(data);
    envelope.message = Some(message.to_string());
    let _ = out.success(&envelope);
    Dispatch::Ok
}

fn report_error(out: &Output, exit: AppExit, message: String) -> Dispatch {
    let envelope = Envelope::err(exit, Value::Null, message);
    let _ = out.error(&envelope);
    Dispatch::Err(exit)
}
