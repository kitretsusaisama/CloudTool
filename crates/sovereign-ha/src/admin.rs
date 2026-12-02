use std::{fs, path::Path};

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use reqwest::Url;

use crate::{
    lifecycle::{LifecycleJournal, LifecyclePhase, LifecycleOperationWriter},
    ClusterHealth, ClusterReport, RqliteClient, RqliteConfig, HaError,
    transport::RqliteTransport,
};

/// The only supported initial HA profile. The three voter records must refer
/// to three distinct failure domains and stable node identities.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeProvisionSpec {
    pub node_id: String,
    pub failure_domain: String,
    pub http_advertised_address: String,
    pub raft_advertised_address: String,
    pub join_addresses: Vec<String>,
}

impl NodeProvisionSpec {
    pub fn validate_cluster(nodes: &[Self]) -> Result<(), HaError> {
        if nodes.len() != 3 {
            return Err(HaError::Configuration("the production HA profile requires exactly three node provisioning records".into()));
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut domains = std::collections::BTreeSet::new();
        let mut raft_addresses = std::collections::BTreeSet::new();
        let mut http_addresses = std::collections::BTreeSet::new();
        for node in nodes {
            validate_node_id(&node.node_id)?;
            validate_label(&node.failure_domain, "failure domain", 128)?;
            validate_host_port(&node.http_advertised_address, "HTTP advertised address")?;
            validate_host_port(&node.raft_advertised_address, "Raft advertised address")?;
            if !ids.insert(node.node_id.clone()) {
                return Err(HaError::Configuration("duplicate HA node ID".into()));
            }
            if !domains.insert(node.failure_domain.clone()) {
                return Err(HaError::Configuration("HA voters must occupy three distinct failure domains".into()));
            }
            if !raft_addresses.insert(node.raft_advertised_address.clone()) {
                return Err(HaError::Configuration("duplicate Raft advertised address".into()));
            }
            if !http_addresses.insert(node.http_advertised_address.clone()) {
                return Err(HaError::Configuration("duplicate HTTP advertised address".into()));
            }
        }
        let canonical_join = {
            let mut values = nodes.iter().map(|node| node.raft_advertised_address.clone()).collect::<Vec<_>>();
            values.sort();
            values
        };
        for node in nodes {
            let mut declared = node.join_addresses.clone();
            declared.sort();
            if declared != canonical_join {
                return Err(HaError::Configuration(format!("node {} has a JOIN_ADDRS list that differs from the three-node cluster inventory", node.node_id)));
            }
        }
        Ok(())
    }

    /// Render a non-secret systemd EnvironmentFile. Certificate paths are
    /// stable; the PKI must place the files with the documented ownership and
    /// permissions before the service is started.
    pub fn render_environment(&self) -> Result<String, HaError> {
        validate_node_id(&self.node_id)?;
        validate_host_port(&self.http_advertised_address, "HTTP advertised address")?;
        validate_host_port(&self.raft_advertised_address, "Raft advertised address")?;
        if self.join_addresses.len() != 3 {
            return Err(HaError::Configuration("JOIN_ADDRS must include all three Raft advertised addresses".into()));
        }
        for address in &self.join_addresses {
            validate_host_port(address, "join address")?;
        }
        let mut joins = self.join_addresses.clone();
        joins.sort();
        if joins.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(HaError::Configuration("JOIN_ADDRS contains duplicates".into()));
        }
        let join_addresses = joins.join(",");
        Ok(format!(
            "NODE_ID={}\nHTTP_BIND=0.0.0.0:4001\nHTTP_ADV={}\nRAFT_BIND=0.0.0.0:4002\nRAFT_ADV={}\nJOIN_ADDRS={}\nJOIN_USER=sovereign-join\nHTTP_CERT=/etc/sovereign/rqlite/pki/http-server.pem\nHTTP_KEY=/etc/sovereign/rqlite/pki/http-server-key.pem\nHTTP_CA=/etc/sovereign/rqlite/pki/http-client-ca.pem\nNODE_CERT=/etc/sovereign/rqlite/pki/node-peer.pem\nNODE_KEY=/etc/sovereign/rqlite/pki/node-peer-key.pem\nNODE_CA=/etc/sovereign/rqlite/pki/node-peer-ca.pem\nAUTH_FILE=/etc/sovereign/rqlite/auth.json\n",
            self.node_id, self.http_advertised_address, self.raft_advertised_address, join_addresses
        ))
    }

    /// Render a voter-join environment for adding a replacement while the
    /// original three voters are healthy. This uses an explicit join, not
    /// auto-bootstrap, so a network partition cannot accidentally create a
    /// second cluster from the same inventory.
    pub fn render_voter_join_environment(&self, existing_raft_addresses: &[String]) -> Result<String, HaError> {
        validate_node_id(&self.node_id)?;
        validate_label(&self.failure_domain, "failure domain", 128)?;
        validate_host_port(&self.http_advertised_address, "HTTP advertised address")?;
        validate_host_port(&self.raft_advertised_address, "Raft advertised address")?;
        if existing_raft_addresses.len() != 3 {
            return Err(HaError::Configuration("voter replacement join requires exactly three existing voter addresses".into()));
        }
        let mut joins = existing_raft_addresses.to_vec();
        for address in &joins { validate_host_port(address, "existing voter Raft address")?; }
        if joins.iter().any(|address| address == &self.raft_advertised_address) {
            return Err(HaError::Configuration("joining voter must have a new Raft address".into()));
        }
        joins.sort();
        if joins.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(HaError::Configuration("existing voter join list contains duplicates".into()));
        }
        Ok(format!(
            "NODE_ID={}\nHTTP_BIND=0.0.0.0:4001\nHTTP_ADV={}\nRAFT_BIND=0.0.0.0:4002\nRAFT_ADV={}\nJOIN_ADDRS={}\nJOIN_USER=sovereign-join\nHTTP_CERT=/etc/sovereign/rqlite/pki/http-server.pem\nHTTP_KEY=/etc/sovereign/rqlite/pki/http-server-key.pem\nHTTP_CA=/etc/sovereign/rqlite/pki/http-client-ca.pem\nNODE_CERT=/etc/sovereign/rqlite/pki/node-peer.pem\nNODE_KEY=/etc/sovereign/rqlite/pki/node-peer-key.pem\nNODE_CA=/etc/sovereign/rqlite/pki/node-peer-ca.pem\nAUTH_FILE=/etc/sovereign/rqlite/auth.json\n",
            self.node_id, self.http_advertised_address, self.raft_advertised_address, joins.join(",")
        ))
    }

    /// Render a separate non-voting replacement service environment. Its
    /// join list contains existing cluster members, not the joining node.
    pub fn render_read_replica_environment(&self, existing_raft_addresses: &[String]) -> Result<String, HaError> {
        validate_node_id(&self.node_id)?;
        validate_host_port(&self.http_advertised_address, "HTTP advertised address")?;
        validate_host_port(&self.raft_advertised_address, "Raft advertised address")?;
        if existing_raft_addresses.is_empty() || existing_raft_addresses.len() > 5 {
            return Err(HaError::Configuration("read replica join list must contain 1..=5 existing cluster addresses".into()));
        }
        let mut joins = existing_raft_addresses.to_vec();
        for address in &joins { validate_host_port(address, "existing Raft address")?; }
        if joins.iter().any(|address| address == &self.raft_advertised_address) {
            return Err(HaError::Configuration("read replica cannot join itself".into()));
        }
        joins.sort();
        if joins.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(HaError::Configuration("read replica join list contains duplicates".into()));
        }
        Ok(format!(
            "NODE_ID={}\nHTTP_BIND=0.0.0.0:4001\nHTTP_ADV={}\nRAFT_BIND=0.0.0.0:4002\nRAFT_ADV={}\nJOIN_ADDRS={}\nJOIN_USER=sovereign-replica-join\nHTTP_CERT=/etc/sovereign/rqlite/pki/http-server.pem\nHTTP_KEY=/etc/sovereign/rqlite/pki/http-server-key.pem\nHTTP_CA=/etc/sovereign/rqlite/pki/http-client-ca.pem\nNODE_CERT=/etc/sovereign/rqlite/pki/node-peer.pem\nNODE_KEY=/etc/sovereign/rqlite/pki/node-peer-key.pem\nNODE_CA=/etc/sovereign/rqlite/pki/node-peer-ca.pem\nAUTH_FILE=/etc/sovereign/rqlite/auth.json\n",
            self.node_id, self.http_advertised_address, self.raft_advertised_address, joins.join(",")
        ))
    }

    /// Create the first local identity file or verify an existing identity.
    /// A node ID change is never silently accepted after provisioning.
    pub fn create_or_verify_identity(&self, data_dir: &Path) -> Result<(), HaError> {
        validate_node_id(&self.node_id)?;
        match fs::symlink_metadata(data_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(HaError::Configuration("node data directory must be a real directory".into()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(data_dir).map_err(|error| HaError::Io(error.to_string()))?;
            }
            Err(error) => return Err(HaError::Io(error.to_string())),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700)).map_err(|error| HaError::Io(error.to_string()))?;
        }
        let identity_path = data_dir.join("node-identity.json");
        let expected = serde_json::to_vec(&json!({"schema":"sovereign-rqlite-node-identity/1","node_id":&self.node_id,"raft_address":&self.raft_advertised_address,"http_address":&self.http_advertised_address}))
            .map_err(|error| HaError::Configuration(error.to_string()))?;
        match fs::symlink_metadata(&identity_path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 16 * 1024 {
                    return Err(HaError::Configuration("node identity path is not a bounded regular file".into()));
                }
                let existing = fs::read(&identity_path).map_err(|error| HaError::Io(error.to_string()))?;
                if existing != expected {
                    return Err(HaError::Configuration("immutable node identity/address mismatch; refusing to reuse this data directory".into()));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&identity_path).map_err(|error| HaError::Io(error.to_string()))?;
                use std::io::Write;
                file.write_all(&expected).and_then(|_| file.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
                fs::File::open(data_dir).and_then(|directory| directory.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
                Ok(())
            }
            Err(error) => Err(HaError::Io(error.to_string())),
        }
    }

    /// Install the non-secret systemd environment file exactly once. A
    /// subsequent run must match byte-for-byte; this prevents a node's stable
    /// ID or advertised addresses from drifting without a reviewed migration.
    pub fn create_or_verify_environment_file(&self, path: &Path, contents: &str) -> Result<(), HaError> {
        validate_node_id(&self.node_id)?;
        if contents.len() > 16 * 1024 || !contents.starts_with(&format!("NODE_ID={}\n", self.node_id)) {
            return Err(HaError::Configuration("environment file is oversized or does not match this node identity".into()));
        }
        let parent = path.parent().ok_or_else(|| HaError::Configuration("environment file must have a parent directory".into()))?;
        fs::create_dir_all(parent).map_err(|error| HaError::Io(error.to_string()))?;
        let parent_meta = fs::symlink_metadata(parent).map_err(|error| HaError::Io(error.to_string()))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(HaError::Configuration("environment parent must be a real directory".into()));
        }
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 16 * 1024 {
                    return Err(HaError::Configuration("environment file is not a bounded regular file".into()));
                }
                let existing = fs::read(path).map_err(|error| HaError::Io(error.to_string()))?;
                if existing != contents.as_bytes() {
                    return Err(HaError::Configuration("existing environment file differs; refusing in-place rewrite".into()));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(path).map_err(|error| HaError::Io(error.to_string()))?;
                use std::io::Write;
                file.write_all(contents.as_bytes()).and_then(|_| file.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
                fs::File::open(parent).and_then(|directory| directory.sync_all()).map_err(|error| HaError::Io(error.to_string()))?;
            }
            Err(error) => return Err(HaError::Io(error.to_string())),
        }
        Ok(())
    }

    pub fn provision_initial_node(&self, data_dir: &Path, environment_file: &Path) -> Result<(), HaError> {
        self.create_or_verify_identity(data_dir)?;
        self.create_or_verify_environment_file(environment_file, &self.render_environment()?)
    }

    pub fn provision_replacement(
        &self,
        data_dir: &Path,
        environment_file: &Path,
        existing_raft_addresses: &[String],
        existing_failure_domains: &[String],
    ) -> Result<(), HaError> {
        if existing_failure_domains.len() != 3 {
            return Err(HaError::Configuration("replacement provisioning requires the three existing voter failure-domain labels from the authoritative infrastructure inventory".into()));
        }
        let distinct = existing_failure_domains.iter().collect::<std::collections::BTreeSet<_>>();
        if distinct.len() != 3 || existing_failure_domains.iter().any(|domain| domain == &self.failure_domain) {
            return Err(HaError::Configuration("replacement voter must be placed in a new failure domain, distinct from all three existing voters".into()));
        }
        self.create_or_verify_identity(data_dir)?;
        self.create_or_verify_environment_file(
            environment_file,
            &self.render_read_replica_environment(existing_raft_addresses)?,
        )
    }
}

/// Membership administration requires a separate scoped ACL identity from
/// the status/readiness identity used for topology inspection and promotion
/// catch-up checks.
pub struct RqliteAdminClient {
    status: RqliteClient,
    admin: RqliteTransport,
}

impl RqliteAdminClient {
    pub fn from_env() -> Result<Self, HaError> {
        let status = RqliteClient::new(RqliteConfig::from_env()?)?;
        let admin = RqliteTransport::new(RqliteConfig::membership_from_env()?)?;
        Ok(Self { status, admin })
    }

    pub async fn preflight(&self) -> Result<ClusterReport, HaError> {
        let report = self.status.inspect().await?;
        if report.health != ClusterHealth::Healthy {
            return Err(HaError::OperationRejected(format!(
                "membership operation requires exactly three reachable voters and one reachable leader; observed {} voters, {} reachable",
                report.observed_voters, report.reachable_voters
            )));
        }
        Ok(report)
    }

    /// Begin the controlled 3->4 voter replacement window. The new node is
    /// joined directly as a voter; all four must remain healthy before the old
    /// voter can be demoted. This avoids introducing a read replica into the
    /// production data path during a controlled voter replacement window.
    pub async fn begin_voter_join(
        &self,
        spec: &NodeProvisionSpec,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
    ) -> Result<uuid::Uuid, HaError> {
        require_confirmation(confirmation, "JOIN-VOTER", &spec.node_id)?;
        let before = self.preflight().await?;
        if before.nodes.iter().any(|node| node.id == spec.node_id || node.raft_addr == spec.raft_advertised_address) {
            return Err(HaError::OperationRejected("new voter ID or Raft address already exists in the cluster".into()));
        }
        let existing_addresses = before.nodes.iter().filter(|node| node.voter).map(|node| node.raft_addr.clone()).collect::<Vec<_>>();
        // Validate advertised addresses and the explicit join list against the
        // live cluster before creating a durable membership intent.
        spec.render_voter_join_environment(&existing_addresses)?;
        if before.nodes.iter().any(|node| node.api_addr.as_deref().is_some_and(|address| api_address_matches(address, &spec.http_advertised_address))) {
            return Err(HaError::OperationRejected("new HTTP advertised address already exists in cluster metadata".into()));
        }
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(&before).map_err(|error| HaError::LifecycleJournal(error.to_string()))?));
        let writer = LifecycleJournal::new(journal_root)?.begin(actor, "join-voter", &spec.node_id, &digest, &format!("direct voter join intent for {}", spec.raft_advertised_address))?;
        Ok(writer.operation_id())
    }

    pub async fn verify_voter_join(
        &self,
        operation_id: uuid::Uuid,
        spec: &NodeProvisionSpec,
        journal_root: &Path,
    ) -> Result<(), HaError> {
        let prior = LifecycleJournal::new(journal_root)?.load(operation_id)?;
        let prior_event = prior.latest().ok_or_else(|| HaError::LifecycleJournal("voter join operation has no events".into()))?;
        if prior_event.action != "join-voter" || prior_event.node_id != spec.node_id {
            return Err(HaError::OperationRejected("operation ID does not identify the voter-join intent for this node".into()));
        }
        if prior_event.phase == LifecyclePhase::Verified {
            return Ok(());
        }
        if !prior.requires_reconciliation() {
            return Err(HaError::OperationRejected("voter-join operation is terminal and cannot be reconciled".into()));
        }
        let report = self.status.inspect().await?;
        let node = find_node(&report, &spec.node_id)?;
        if !node.voter || !node.reachable || node.raft_addr != spec.raft_advertised_address
            || report.observed_voters != 4 || report.reachable_voters != 4 || report.leader_id.is_none() {
            let mut journal = LifecycleJournal::new(journal_root)?.resume(operation_id)?;
            journal.append(LifecyclePhase::OutcomeUnknown, "new node did not satisfy the healthy four-voter join postcondition")?;
            return Err(HaError::OperationRejected("voter join postcondition failed; do not demote or remove any existing voter".into()));
        }
        let mut journal = LifecycleJournal::new(journal_root)?.resume(operation_id)?;
        journal.append(LifecyclePhase::Applied, "new voter joined and all four voters are reachable")?;
        journal.append(LifecyclePhase::Verified, "four-voter replacement window verified; old-voter demotion may proceed")?;
        Ok(())
    }

    /// Write a durable join intent before the operator starts the read-replica
    /// systemd unit on the target host. The actual process start remains a host
    /// operation and is never hidden inside a control-plane HTTP call.
    pub async fn begin_read_replica_join(
        &self,
        spec: &NodeProvisionSpec,
        existing_failure_domains: &[String],
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
    ) -> Result<uuid::Uuid, HaError> {
        validate_label(&spec.failure_domain, "failure domain", 128)?;
        require_confirmation(confirmation, "JOIN-READ-REPLICA", &spec.node_id)?;
        if existing_failure_domains.len() != 3 {
            return Err(HaError::Configuration("read-replica join requires three existing failure-domain labels from the infrastructure inventory".into()));
        }
        let distinct_domains = existing_failure_domains.iter().collect::<std::collections::BTreeSet<_>>();
        if distinct_domains.len() != 3 || existing_failure_domains.iter().any(|domain| domain == &spec.failure_domain) {
            return Err(HaError::OperationRejected("replacement read replica must be assigned to a new failure domain, distinct from all existing voters".into()));
        }
        let before = self.preflight().await?;
        spec.render_read_replica_environment(
            &before.nodes.iter().filter(|node| node.voter).map(|node| node.raft_addr.clone()).collect::<Vec<_>>(),
        )?;
        if before.nodes.iter().any(|node| {
            node.id == spec.node_id
                || node.raft_addr == spec.raft_advertised_address
                || node.api_addr.as_deref().is_some_and(|address| api_address_matches(address, &spec.http_advertised_address))
        }) {
            return Err(HaError::OperationRejected("new read-replica identity or advertised endpoint already exists in cluster membership".into()));
        }
        let serialized = serde_json::to_vec(&before).map_err(|error| HaError::LifecycleJournal(error.to_string()))?;
        let digest = hex::encode(Sha256::digest(serialized));
        let writer = LifecycleJournal::new(journal_root)?.begin(actor, "join-read-replica", &spec.node_id, &digest, &format!("read replica join intent for {}", spec.raft_advertised_address))?;
        Ok(writer.operation_id())
    }

    /// Complete a previously journaled join only after the new non-voting node
    /// is visible and reachable. No automatic membership retry is attempted.
    pub async fn verify_read_replica_join(
        &self,
        operation_id: uuid::Uuid,
        spec: &NodeProvisionSpec,
        journal_root: &Path,
    ) -> Result<(), HaError> {
        let prior = LifecycleJournal::new(journal_root)?.load(operation_id)?;
        let prior_event = prior.latest().ok_or_else(|| HaError::LifecycleJournal("read-replica join operation has no events".into()))?;
        if prior_event.action != "join-read-replica" || prior_event.node_id != spec.node_id {
            return Err(HaError::OperationRejected("operation ID does not identify the read-replica join intent for this node".into()));
        }
        if prior_event.phase == LifecyclePhase::Verified {
            return Ok(());
        }
        if !prior.requires_reconciliation() {
            return Err(HaError::OperationRejected("read-replica join operation is terminal and cannot be reconciled".into()));
        }
        let report = self.status.inspect().await?;
        let node = find_node(&report, &spec.node_id)?;
        if node.voter || !node.reachable || node.raft_addr != spec.raft_advertised_address {
            let mut journal = LifecycleJournal::new(journal_root)?.resume(operation_id)?;
            journal.append(LifecyclePhase::OutcomeUnknown, "node visible but voter/reachability/advertised Raft address does not match read-replica join intent")?;
            return Err(HaError::OperationRejected("read-replica join postcondition failed; operator reconciliation required".into()));
        }
        let mut journal = LifecycleJournal::new(journal_root)?.resume(operation_id)?;
        journal.append(LifecyclePhase::Applied, "node appeared in cluster membership as a reachable non-voter")?;
        journal.append(LifecyclePhase::Verified, "read-replica join verified; promotion remains a separate explicit operation")?;
        Ok(())
    }

    pub async fn promote_read_replica(
        &self,
        node_id: &str,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
        verified_join_operation_id: uuid::Uuid,
        replica_https_origin: &str,
    ) -> Result<uuid::Uuid, HaError> {
        validate_node_id(node_id)?;
        require_confirmation(confirmation, "PROMOTE", node_id)?;
        let before = self.preflight().await?;
        let join = LifecycleJournal::new(journal_root)?.load(verified_join_operation_id)?;
        let join_event = join.latest().ok_or_else(|| HaError::LifecycleJournal("read-replica join operation has no events".into()))?;
        if join_event.action != "join-read-replica" || join_event.node_id != node_id || join_event.phase != LifecyclePhase::Verified {
            return Err(HaError::OperationRejected("promotion requires a verified read-replica join operation for this exact node".into()));
        }
        let candidate = find_node(&before, node_id)?;
        if candidate.voter || !candidate.reachable {
            return Err(HaError::OperationRejected("promotion target must be a reachable read replica".into()));
        }
        let advertised_api = candidate.api_addr.as_deref().ok_or_else(|| HaError::OperationRejected(
            "promotion target has no advertised API address; refusing to infer a readiness endpoint".into(),
        ))?;
        if !api_address_matches_https_origin(advertised_api, replica_https_origin) {
            return Err(HaError::OperationRejected(
                "operator-supplied HTTPS readiness endpoint does not match the candidate's advertised API host and port".into(),
            ));
        }
        self.status.verify_read_replica_sync(replica_https_origin).await?;
        let mut journal = start_journal(journal_root, actor, "promote", node_id, &before, "read-replica promotion intent after readyz sync barrier")?;
        if let Err(error) = self.admin.write_action(Method::POST, "promote", &json!({"id":node_id}), "read-replica promotion").await {
            let phase = if matches!(error, HaError::UncertainCommit { .. }) { LifecyclePhase::OutcomeUnknown } else { LifecyclePhase::Aborted };
            let _ = journal.append(phase, &error.to_string());
            return Err(error);
        }
        journal.append(LifecyclePhase::Applied, "promotion API acknowledged; verifying replicated membership")?;
        let after = self.status.inspect().await?;
        let promoted = find_node(&after, node_id)?;
        if !promoted.voter || !promoted.reachable || after.observed_voters != 4 || after.reachable_voters != 4 || after.leader_id.is_none() {
            journal.append(LifecyclePhase::OutcomeUnknown, "promotion response received but postcondition did not match; operator reconciliation required")?;
            return Err(HaError::OperationRejected("promotion postcondition failed; do not retry blindly".into()));
        }
        journal.append(LifecyclePhase::Verified, "read replica is now a reachable voting member; cluster temporarily has four voters")?;
        Ok(journal.operation_id())
    }

    pub async fn demote_voter(
        &self,
        node_id: &str,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
        verified_promotion_operation_id: uuid::Uuid,
    ) -> Result<uuid::Uuid, HaError> {
        validate_node_id(node_id)?;
        require_confirmation(confirmation, "DEMOTE", node_id)?;
        let before = self.status.inspect().await?;
        if before.observed_voters != 4 || before.reachable_voters != 4 || before.leader_id.is_none() {
            return Err(HaError::OperationRejected("demotion is allowed only during a healthy 4-voter replacement window".into()));
        }
        let promotion = LifecycleJournal::new(journal_root)?.load(verified_promotion_operation_id)?;
        let promotion_event = promotion.latest().ok_or_else(|| HaError::LifecycleJournal("verified promotion operation has no events".into()))?;
        if promotion_event.action != "promote" || promotion_event.phase != LifecyclePhase::Verified {
            return Err(HaError::OperationRejected("voter demotion requires a verified read-replica promotion operation".into()));
        }
        let replacement = find_node(&before, &promotion_event.node_id)?;
        if !replacement.voter || !replacement.reachable || replacement.id == node_id {
            return Err(HaError::OperationRejected("verified replacement voter is not present and reachable, or demotion target is the replacement".into()));
        }
        let target = find_node(&before, node_id)?;
        if !target.voter || target.leader || !target.reachable {
            return Err(HaError::OperationRejected("demotion target must be a reachable non-leader voter".into()));
        }
        let mut journal = start_journal(journal_root, actor, "demote", node_id, &before, &format!("voter demotion intent after verified promotion operation {verified_promotion_operation_id}"))?;
        if let Err(error) = self.admin.write_action(Method::POST, "demote", &json!({"id":node_id}), "voter demotion").await {
            let phase = if matches!(error, HaError::UncertainCommit { .. }) { LifecyclePhase::OutcomeUnknown } else { LifecyclePhase::Aborted };
            let _ = journal.append(phase, &error.to_string());
            return Err(error);
        }
        journal.append(LifecyclePhase::Applied, "demotion API acknowledged; verifying voter count")?;
        let after = self.status.inspect().await?;
        let demoted = find_node(&after, node_id)?;
        if demoted.voter || after.observed_voters != 3 || after.reachable_voters != 3 || after.health != ClusterHealth::Healthy {
            journal.append(LifecyclePhase::OutcomeUnknown, "demotion response received but three-voter invariant was not restored")?;
            return Err(HaError::OperationRejected("demotion postcondition failed; do not retry blindly".into()));
        }
        journal.append(LifecyclePhase::Verified, "cluster restored to three reachable voters")?;
        Ok(journal.operation_id())
    }


    /// Reconcile a previously journaled membership operation after a process
    /// crash or an uncertain HTTP response. This performs only a fresh topology
    /// read; it never retries the membership mutation.
    pub async fn reconcile_operation(
        &self,
        operation_id: uuid::Uuid,
        journal_root: &Path,
    ) -> Result<(), HaError> {
        let journal = LifecycleJournal::new(journal_root)?;
        let operation = journal.load(operation_id)?;
        let event = operation.latest().ok_or_else(|| HaError::LifecycleJournal("operation has no events".into()))?;
        if event.phase == LifecyclePhase::Verified {
            return Ok(());
        }
        if !operation.requires_reconciliation() {
            return Err(HaError::OperationRejected("operation is terminal and cannot be reconciled".into()));
        }
        let topology = self.status.inspect().await?;
        let verified = match event.action.as_str() {
            "join-voter" | "promote" => {
                let node = find_node(&topology, &event.node_id)?;
                node.voter && node.reachable && topology.observed_voters == 4
                    && topology.reachable_voters == 4 && topology.leader_id.is_some()
            }
            "join-read-replica" => {
                let node = find_node(&topology, &event.node_id)?;
                !node.voter && node.reachable && topology.observed_voters == 3
                    && topology.reachable_voters == 3 && topology.leader_id.is_some()
            }
            "demote" => {
                let node = find_node(&topology, &event.node_id)?;
                !node.voter && topology.health == ClusterHealth::Healthy
                    && topology.observed_voters == 3 && topology.reachable_voters == 3
            }
            "remove" => {
                topology.nodes.iter().all(|node| node.id != event.node_id)
                    && topology.health == ClusterHealth::Healthy
                    && topology.observed_voters == 3 && topology.reachable_voters == 3
            }
            _ => return Err(HaError::OperationRejected(format!("operation kind `{}` has no automatic topology reconciler", event.action))),
        };
        if !verified {
            return Err(HaError::OperationRejected("observed topology does not prove the requested postcondition; operation remains pending and no mutation was retried".into()));
        }
        let mut writer = journal.resume(operation_id)?;
        writer.append(LifecyclePhase::Verified, "membership postcondition independently confirmed by a fresh topology read after recovery")?;
        Ok(())
    }

    pub async fn remove_drained_replica(
        &self,
        node_id: &str,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
        drain_attestation_id: uuid::Uuid,
    ) -> Result<uuid::Uuid, HaError> {
        validate_node_id(node_id)?;
        require_confirmation(confirmation, "REMOVE", node_id)?;
        let drain = LifecycleJournal::new(journal_root)?.load(drain_attestation_id)?;
        let drain_event = drain.latest().ok_or_else(|| HaError::LifecycleJournal("drain attestation is empty".into()))?;
        if drain_event.action != "drain-attestation" || drain_event.node_id != node_id || drain_event.phase != LifecyclePhase::Verified {
            return Err(HaError::OperationRejected("removal requires a verified drain attestation for this exact node".into()));
        }
        let before = self.preflight().await?;
        let target = find_node(&before, node_id)?;
        if target.voter {
            return Err(HaError::OperationRejected("a voting member must be demoted and verified before removal".into()));
        }
        let mut journal = start_journal(journal_root, actor, "remove", node_id, &before, "drained non-voting replica removal intent")?;
        if let Err(error) = self.admin.write_action(Method::DELETE, "remove", &json!({"id":node_id}), "read-replica removal").await {
            let phase = if matches!(error, HaError::UncertainCommit { .. }) { LifecyclePhase::OutcomeUnknown } else { LifecyclePhase::Aborted };
            let _ = journal.append(phase, &error.to_string());
            return Err(error);
        }
        journal.append(LifecyclePhase::Applied, "remove API acknowledged; verifying node absence")?;
        let after = self.preflight().await?;
        if after.nodes.iter().any(|node| node.id == node_id) || after.observed_voters != 3 {
            journal.append(LifecyclePhase::OutcomeUnknown, "remove response received but node absence/three-voter postcondition failed")?;
            return Err(HaError::OperationRejected("remove postcondition failed; do not retry blindly".into()));
        }
        journal.append(LifecyclePhase::Verified, "non-voting node removed; three reachable voters remain")?;
        Ok(journal.operation_id())
    }

    /// Record an explicit operator attestation that Sovereign's daemon has
    /// been stopped and no local side effect remains in flight. This does not
    /// stop the daemon; orchestration must be drained by the host service
    /// manager before this attestation is made.
    pub fn record_drain_attestation(
        &self,
        node_id: &str,
        confirmation: &str,
        actor: &str,
        journal_root: &Path,
        topology: &ClusterReport,
    ) -> Result<uuid::Uuid, HaError> {
        validate_node_id(node_id)?;
        require_confirmation(confirmation, "DRAINED", node_id)?;
        let target = find_node(topology, node_id)?;
        if target.voter || topology.health != ClusterHealth::Healthy {
            return Err(HaError::OperationRejected("drain attestation requires a demoted non-voter and a healthy three-voter cluster".into()));
        }
        let mut journal = start_journal(journal_root, actor, "drain-attestation", node_id, topology, "operator asserted non-voting daemon stopped and in-flight side effects settled")?;
        journal.append(LifecyclePhase::Verified, "drain attestation recorded; this is not a remote stop operation")?;
        Ok(journal.operation_id())
    }
}

fn start_journal(
    root: &Path,
    actor: &str,
    action: &str,
    node_id: &str,
    topology: &ClusterReport,
    detail: &str,
) -> Result<LifecycleOperationWriter, HaError> {
    let serialized = serde_json::to_vec(topology).map_err(|error| HaError::LifecycleJournal(error.to_string()))?;
    let digest = hex::encode(Sha256::digest(serialized));
    LifecycleJournal::new(root)?.begin(actor, action, node_id, &digest, detail)
}

fn api_address_matches_https_origin(reported: &str, expected_https_origin: &str) -> bool {
    let reported_url = if reported.contains("://") {
        Url::parse(reported)
    } else {
        Url::parse(&format!("http://{reported}"))
    };
    let expected_url = Url::parse(expected_https_origin);
    match (reported_url, expected_url) {
        (Ok(reported), Ok(expected)) => {
            expected.scheme() == "https"
                && expected.username().is_empty()
                && expected.password().is_none()
                && expected.path() == "/"
                && expected.query().is_none()
                && expected.fragment().is_none()
                && expected.port().is_some()
                && reported.host_str() == expected.host_str()
                && reported.port() == expected.port()
        }
        _ => false,
    }
}

fn api_address_matches(reported: &str, expected_authority: &str) -> bool {
    let reported_url = if reported.contains("://") {
        Url::parse(reported)
    } else {
        Url::parse(&format!("http://{reported}"))
    };
    let expected_url = Url::parse(&format!("http://{expected_authority}"));
    match (reported_url, expected_url) {
        (Ok(reported), Ok(expected)) => reported.host_str() == expected.host_str() && reported.port() == expected.port(),
        _ => false,
    }
}

fn find_node<'a>(report: &'a ClusterReport, node_id: &str) -> Result<&'a crate::RqliteNode, HaError> {
    report.nodes.iter().find(|node| node.id == node_id)
        .ok_or_else(|| HaError::OperationRejected(format!("node `{node_id}` is not present in the observed topology")))
}

fn require_confirmation(value: &str, action: &str, node_id: &str) -> Result<(), HaError> {
    let expected = format!("{action} {node_id}");
    if value != expected {
        return Err(HaError::OperationRejected(format!("explicit confirmation must equal `{expected}`")));
    }
    Ok(())
}

fn validate_node_id(value: &str) -> Result<(), HaError> {
    if value.trim().is_empty() || value.len() > 128 || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return Err(HaError::Configuration("node ID must be 1..=128 ASCII letters, digits, dash, underscore, or dot".into()));
    }
    Ok(())
}

fn validate_label(value: &str, name: &str, max: usize) -> Result<(), HaError> {
    if value.trim().is_empty() || value.len() > max || value.chars().any(char::is_control) {
        return Err(HaError::Configuration(format!("{name} is empty, oversized, or contains control characters")));
    }
    Ok(())
}

fn validate_host_port(value: &str, label: &str) -> Result<(), HaError> {
    if value.len() > 512 || value.contains('/') || value.contains('@') || value.contains('?') || value.contains('#') || value.chars().any(char::is_control) {
        return Err(HaError::Configuration(format!("{label} must be a bare host:port authority")));
    }
    let url = Url::parse(&format!("http://{value}")).map_err(|_| HaError::Configuration(format!("invalid {label}")))?;
    if url.host_str().is_none() || url.port().is_none() || url.path() != "/" || !url.username().is_empty() || url.password().is_some() {
        return Err(HaError::Configuration(format!("{label} must contain an explicit host and port")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, domain: &str, host: &str) -> NodeProvisionSpec {
        NodeProvisionSpec {
            node_id: id.into(),
            failure_domain: domain.into(),
            http_advertised_address: format!("{host}:4001"),
            raft_advertised_address: format!("{host}:4002"),
            join_addresses: vec!["ha-1.example:4002".into(), "ha-2.example:4002".into(), "ha-3.example:4002".into()],
        }
    }

    #[test]
    fn three_node_provisioning_requires_distinct_failure_domains_and_stable_join_list() {
        let nodes = vec![node("node-1", "zone-a", "ha-1.example"), node("node-2", "zone-b", "ha-2.example"), node("node-3", "zone-c", "ha-3.example")];
        assert!(NodeProvisionSpec::validate_cluster(&nodes).is_ok());
        let mut invalid = nodes.clone();
        invalid[2].failure_domain = "zone-b".into();
        assert!(NodeProvisionSpec::validate_cluster(&invalid).is_err());
    }

    #[test]
    fn node_environment_and_identity_are_deterministic_and_immutable() {
        let temp = tempfile::tempdir().unwrap();
        let node = node("node-1", "zone-a", "ha-1.example");
        assert!(node.render_environment().unwrap().contains("-"));
        node.create_or_verify_identity(temp.path()).unwrap();
        node.create_or_verify_identity(temp.path()).unwrap();
        let mut changed = node.clone();
        changed.node_id = "node-new".into();
        assert!(changed.create_or_verify_identity(temp.path()).is_err());
    }

    #[test]
    fn api_address_metadata_is_normalized_without_becoming_a_request_target() {
        assert!(api_address_matches("http://ha-4.example:4001", "ha-4.example:4001"));
        assert!(api_address_matches("ha-4.example:4001", "ha-4.example:4001"));
        assert!(!api_address_matches("https://ha-4.example:4001", "ha-5.example:4001"));
    }

    #[test]
    fn replacement_requires_a_new_infrastructure_failure_domain() {
        let temp = tempfile::tempdir().unwrap();
        let replacement = node("node-4", "zone-d", "ha-4.example");
        let existing = vec!["ha-1.example:4002".into(), "ha-2.example:4002".into(), "ha-3.example:4002".into()];
        let same_domains = vec!["zone-a".into(), "zone-b".into(), "zone-d".into()];
        assert!(replacement.provision_replacement(temp.path(), &temp.path().join("node.env"), &existing, &same_domains).is_err());
        let separate_domains = vec!["zone-a".into(), "zone-b".into(), "zone-c".into()];
        let env_path = temp.path().join("node.env");
        assert!(replacement.provision_replacement(temp.path(), &env_path, &existing, &separate_domains).is_ok());
        let environment = fs::read_to_string(env_path).unwrap();
        assert!(environment.contains("JOIN_USER=sovereign-replica-join"));
        assert!(replacement.render_read_replica_environment(&existing).unwrap().contains("JOIN_ADDRS="));
    }

    #[test]
    fn candidate_https_origin_must_match_the_reported_api_authority() {
        assert!(api_address_matches_https_origin("http://node-4.example:4001", "https://node-4.example:4001/"));
        assert!(!api_address_matches_https_origin("http://node-4.example:4001", "http://node-4.example:4001/"));
        assert!(!api_address_matches_https_origin("http://node-4.example:4001", "https://other.example:4001/"));
        assert!(!api_address_matches_https_origin("http://node-4.example:4001", "https://node-4.example:4001/readyz"));
        assert!(!api_address_matches_https_origin("http://node-4.example:4001", "https://user:pass@node-4.example:4001/"));
    }

    #[test]
    fn node_ids_and_authority_fields_reject_injection() {
        assert!(validate_node_id("node 1").is_err());
        assert!(validate_host_port("ha.internal:4001/path", "api").is_err());
        assert!(validate_host_port("user@ha.internal:4001", "api").is_err());
    }
}
