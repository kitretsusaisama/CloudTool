use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::HaError;

/// Operator-facing cluster health. `Degraded` still has a leader and quorum,
/// but has lost the ability to tolerate another voter failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterHealth {
    Healthy,
    Degraded,
    Unavailable,
}

impl ClusterHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Sanitized public node information from rqlite's `/nodes?ver=2` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RqliteNode {
    pub id: String,
    /// Informational only: never used as a request target; may be absent when unreachable.
    pub api_addr: Option<String>,
    pub raft_addr: String,
    pub leader: bool,
    pub reachable: bool,
    pub voter: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClusterReport {
    pub health: ClusterHealth,
    pub expected_voters: usize,
    pub observed_voters: usize,
    pub reachable_voters: usize,
    pub quorum_required: usize,
    pub leader_id: Option<String>,
    pub nodes: Vec<RqliteNode>,
    /// The seed hostname used to obtain this topology; never includes credentials.
    pub inspected_via: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawNode {
    pub(super) api_addr: Option<String>,
    pub(super) addr: String,
    pub(super) leader: bool,
    pub(super) reachable: bool,
    pub(super) voter: bool,
}

fn validate_api_address(value: &str) -> Result<(), ()> {
    if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
        return Err(());
    }

    // rqlite reports api_addr as an advertised host:port, and examples may
    // serialize it with an `http://` prefix even when the API listener uses
    // HTTPS. This value is metadata only in P21.01; requests are sent solely
    // to operator-configured HTTPS seeds. Accept either a bare authority or
    // an HTTP(S) URL while refusing credentials and URL components.
    let candidate = if value.contains("://") {
        value.to_string()
    } else {
        format!("http://{value}")
    };
    let url = reqwest::Url::parse(&candidate).map_err(|_| ())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(());
    }
    Ok(())
}

fn validate_raft_address(value: &str) -> Result<(), ()> {
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(());
    }
    let url = reqwest::Url::parse(&format!("http://{value}")).map_err(|_| ())?;
    if url.host_str().is_none()
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(());
    }
    Ok(())
}

/// Convert the node map exposed by rqlite into a deterministic report.
pub(crate) fn evaluate_topology(
    raw: BTreeMap<String, RawNode>,
    expected_voters: usize,
    inspected_via: String,
) -> Result<ClusterReport, HaError> {
    if expected_voters < 3 || expected_voters % 2 == 0 {
        return Err(HaError::InvalidTopology(
            "expected voter count must be an odd number greater than or equal to three".into(),
        ));
    }
    if raw.is_empty() || raw.len() > 64 {
        return Err(HaError::InvalidTopology(
            "node list must contain between one and 64 entries".into(),
        ));
    }

    let mut nodes = Vec::with_capacity(raw.len());
    for (id, node) in raw {
        if id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
            return Err(HaError::InvalidTopology(
                "node ID is empty, oversized, or contains control characters".into(),
            ));
        }
        if let Some(api_addr) = node.api_addr.as_deref() {
            validate_api_address(api_addr).map_err(|_| {
                HaError::InvalidTopology(format!(
                    "node `{id}` has an invalid advertised API address"
                ))
            })?;
        }
        validate_raft_address(&node.addr).map_err(|_| {
            HaError::InvalidTopology(format!("node `{id}` has an invalid advertised Raft address"))
        })?;
        nodes.push(RqliteNode {
            id,
            api_addr: node.api_addr,
            raft_addr: node.addr,
            leader: node.leader,
            reachable: node.reachable,
            voter: node.voter,
        });
    }
    nodes.sort_by(|left, right| left.id.cmp(&right.id));

    let voters: Vec<&RqliteNode> = nodes.iter().filter(|node| node.voter).collect();
    let reachable_voters = voters.iter().filter(|node| node.reachable).count();
    let leaders: Vec<&RqliteNode> = voters.iter().filter(|node| node.leader).collect();
    let reachable_leaders: Vec<&RqliteNode> = leaders
        .iter()
        .filter(|node| node.reachable)
        .collect();
    let quorum_required = expected_voters / 2 + 1;

    if leaders.len() > 1 {
        return Err(HaError::InvalidTopology(
            "multiple voting leaders were reported; refusing to classify the cluster as safe".into(),
        ));
    }
    let leader_id = leaders.first().map(|node| node.id.clone());

    let health = if voters.len() == expected_voters
        && reachable_voters == expected_voters
        && reachable_leaders.len() == 1
    {
        ClusterHealth::Healthy
    } else if voters.len() == expected_voters
        && reachable_voters >= quorum_required
        && reachable_leaders.len() == 1
    {
        ClusterHealth::Degraded
    } else {
        ClusterHealth::Unavailable
    };

    Ok(ClusterReport {
        health,
        expected_voters,
        observed_voters: voters.len(),
        reachable_voters,
        quorum_required,
        leader_id,
        nodes,
        inspected_via,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(leader: usize, reachable: &[usize]) -> BTreeMap<String, RawNode> {
        (1..=3)
            .map(|index| {
                (
                    format!("node-{index}"),
                    RawNode {
                        api_addr: Some(format!("http://node-{index}.internal:4001")),
                        addr: format!("node-{index}.internal:4002"),
                        leader: index == leader,
                        reachable: reachable.contains(&index),
                        voter: true,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn three_reachable_voters_and_one_leader_are_healthy() {
        let report = evaluate_topology(fixture(2, &[1, 2, 3]), 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Healthy);
        assert_eq!(report.reachable_voters, 3);
        assert_eq!(report.quorum_required, 2);
        assert_eq!(report.leader_id.as_deref(), Some("node-2"));
    }

    #[test]
    fn one_voter_failure_is_degraded_but_retains_quorum() {
        let report = evaluate_topology(fixture(1, &[1, 2]), 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Degraded);
        assert_eq!(report.reachable_voters, 2);
    }

    #[test]
    fn loss_of_quorum_is_unavailable() {
        let report = evaluate_topology(fixture(1, &[1]), 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Unavailable);
    }

    #[test]
    fn a_stale_unreachable_leader_is_not_healthy() {
        let report = evaluate_topology(fixture(1, &[2, 3]), 3, "seed-2".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Unavailable);
    }

    #[test]
    fn missing_member_is_not_mistaken_for_a_healthy_two_node_cluster() {
        let mut raw = fixture(1, &[1, 2]);
        raw.remove("node-3");
        let report = evaluate_topology(raw, 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Unavailable);
    }

    #[test]
    fn read_replicas_do_not_count_toward_voting_quorum() {
        let mut raw = fixture(1, &[1, 2, 3]);
        raw.insert(
            "replica-1".into(),
            RawNode {
                api_addr: Some("http://replica-1.internal:4001".into()),
                addr: "replica-1.internal:4002".into(),
                leader: false,
                reachable: true,
                voter: false,
            },
        );
        let report = evaluate_topology(raw, 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Healthy);
        assert_eq!(report.observed_voters, 3);
    }

    #[test]
    fn api_address_metadata_accepts_http_scheme_and_bare_authority() {
        let mut raw = fixture(1, &[1, 2, 3]);
        raw.get_mut("node-1").unwrap().api_addr =
            Some("http://node-1.internal:4001".into());
        raw.get_mut("node-2").unwrap().api_addr =
            Some("node-2.internal:4001".into());
        let report = evaluate_topology(raw, 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Healthy);
    }

    #[test]
    fn unreachable_node_may_omit_its_advertised_api_address() {
        let mut raw = fixture(1, &[1, 2]);
        raw.get_mut("node-3").unwrap().api_addr = None;
        let report = evaluate_topology(raw, 3, "seed-1".into()).unwrap();
        assert_eq!(report.health, ClusterHealth::Degraded);
        assert_eq!(report.observed_voters, 3);
        assert_eq!(report.nodes[2].api_addr, None);
    }

    #[test]
    fn advertised_api_addresses_reject_embedded_credentials_and_paths() {
        let mut credentials = fixture(1, &[1, 2, 3]);
        credentials.get_mut("node-1").unwrap().api_addr =
            Some("http://operator:secret@node-1.internal:4001".into());
        assert!(evaluate_topology(credentials, 3, "seed-1".into()).is_err());

        let mut path = fixture(1, &[1, 2, 3]);
        path.get_mut("node-1").unwrap().api_addr =
            Some("http://node-1.internal:4001/private?token=secret".into());
        assert!(evaluate_topology(path, 3, "seed-1".into()).is_err());
    }

    #[test]
    fn advertised_raft_addresses_must_be_valid_host_port_authorities() {
        let mut malformed = fixture(1, &[1, 2, 3]);
        malformed.get_mut("node-1").unwrap().addr =
            "node-1.internal:4002\nforged".into();
        assert!(evaluate_topology(malformed, 3, "seed-1".into()).is_err());
    }

    #[test]
    fn multiple_leaders_fail_closed() {
        let mut raw = fixture(1, &[1, 2, 3]);
        raw.get_mut("node-2").unwrap().leader = true;
        assert!(evaluate_topology(raw, 3, "seed-1".into()).is_err());
    }
}
