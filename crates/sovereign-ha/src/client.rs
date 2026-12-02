use std::collections::BTreeMap;

use futures::StreamExt;
use reqwest::{header, Client, Url};
use tracing::debug;

use crate::{
    config::RqliteConfig,
    topology::{evaluate_topology, ClusterReport, RawNode},
    HaError,
};

const MAX_TOPOLOGY_RESPONSE_BYTES: usize = 256 * 1024;

/// Read-only rqlite HTTP client. This type intentionally exposes no SQL write,
/// cluster-join, node-removal, promotion, or demotion methods.
pub struct RqliteClient {
    http: Client,
    seed_urls: Vec<Url>,
    basic_auth: Option<crate::config::BasicAuth>,
    expected_voters: usize,
}

impl RqliteClient {
    pub fn new(config: RqliteConfig) -> Result<Self, HaError> {
        let (http, seed_urls, basic_auth, expected_voters) = config.into_client_parts()?;

        Ok(Self {
            http,
            seed_urls,
            basic_auth,
            expected_voters,
        })
    }

    /// Require a candidate read replica to confirm it has applied the commit
    /// index advertised by the Leader's latest heartbeat. The URL must be an
    /// operator-configured HTTPS origin; rqlite's `api_addr` metadata is never
    /// used as a request target.
    pub async fn verify_read_replica_sync(&self, candidate_https_origin: &str) -> Result<(), HaError> {
        let endpoint = readiness_endpoint(candidate_https_origin)?;

        let mut request = self.http.get(endpoint).header(header::ACCEPT, "text/plain");
        if let Some(auth) = &self.basic_auth {
            request = request.basic_auth(&auth.username, Some(&auth.password));
        }
        let mut response = request.send().await.map_err(|_| HaError::OperationRejected(
            "candidate read-replica readiness endpoint could not be reached".into(),
        ))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(HaError::AuthenticationRejected { seed: "candidate read replica".into() });
        }
        if !status.is_success() {
            return Err(HaError::HttpStatus { seed: "candidate read replica".into(), status: status.as_u16() });
        }
        let body = read_bounded(response).await?;
        let body = std::str::from_utf8(&body).map_err(|_| HaError::InvalidResponse)?;
        verify_readyz_sync_body(body)
    }

    /// Discover and classify the cluster through the first usable seed.
    ///
    /// The response is bounded to 256 KiB and redirects are disabled so that
    /// credentials cannot be forwarded to an unexpected endpoint.
    pub async fn inspect(&self) -> Result<ClusterReport, HaError> {
        let mut attempts = 0usize;
        let mut last_status = None;

        for seed in &self.seed_urls {
            attempts += 1;
            let endpoint = seed.join("nodes?ver=2").map_err(|_| {
                HaError::Configuration("could not construct rqlite nodes URL".into())
            })?;
            let seed_label = seed.host_str().unwrap_or("unknown").to_string();

            let mut request = self.http.get(endpoint).header(header::ACCEPT, "application/json");
            if let Some(auth) = &self.basic_auth {
                request = request.basic_auth(&auth.username, Some(&auth.password));
            }

            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    debug!(seed = %seed_label, error = %error, "rqlite seed request failed");
                    continue;
                }
            };

            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(HaError::AuthenticationRejected { seed: seed_label });
            }
            if !status.is_success() {
                last_status = Some(status.as_u16());
                debug!(
                    seed = %seed_label,
                    status = status.as_u16(),
                    "rqlite seed returned non-success status"
                );
                continue;
            }

            let body = read_bounded(response).await?;
            let raw: BTreeMap<String, RawNode> = serde_json::from_slice(&body)
                .map_err(|_| HaError::InvalidResponse)?;
            return evaluate_topology(raw, self.expected_voters, seed_label);
        }

        if let Some(status) = last_status {
            Err(HaError::HttpStatus {
                seed: "all configured seeds".into(),
                status,
            })
        } else {
            Err(HaError::NoReachableSeed { attempts })
        }
    }
}

fn readiness_endpoint(candidate_https_origin: &str) -> Result<Url, HaError> {
    let mut origin = Url::parse(candidate_https_origin)
        .map_err(|_| HaError::Configuration("candidate read-replica URL is invalid".into()))?;
    if origin.scheme() != "https"
        || origin.host_str().is_none()
        || origin.port().is_none()
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return Err(HaError::Configuration(
            "candidate read-replica URL must be an HTTPS origin with an explicit port and no credentials/path/query/fragment".into(),
        ));
    }
    origin.set_path("readyz");
    origin.set_query(Some("sync&timeout=4s"));
    Ok(origin)
}

fn verify_readyz_sync_body(body: &str) -> Result<(), HaError> {
    let lines = body.lines().map(str::trim).collect::<std::collections::BTreeSet<_>>();
    let required = ["[+]node ok", "[+]leader ok", "[+]store ok", "[+]sync ok"];
    if required.iter().all(|line| lines.contains(line)) {
        Ok(())
    } else {
        Err(HaError::OperationRejected(
            "candidate read replica did not pass node, leader, store and synchronized-commit readiness".into(),
        ))
    }
}

async fn read_bounded(mut response: reqwest::Response) -> Result<Vec<u8>, HaError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_TOPOLOGY_RESPONSE_BYTES as u64)
    {
        return Err(HaError::ResponseTooLarge {
            limit: MAX_TOPOLOGY_RESPONSE_BYTES,
        });
    }

    let mut body = Vec::with_capacity(4096);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| HaError::InvalidResponse)?;
        if body.len().saturating_add(chunk.len()) > MAX_TOPOLOGY_RESPONSE_BYTES {
            return Err(HaError::ResponseTooLarge {
                limit: MAX_TOPOLOGY_RESPONSE_BYTES,
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Duration};

    use reqwest::{Certificate, Identity, Url};
    use wiremock::{
        matchers::{basic_auth, method, path, query_param},
        Mock, MockServer, ResponseTemplate,
    };

    use super::*;
    use crate::config::EXPECTED_VOTERS;

    #[test]
    fn readyz_sync_requires_all_four_readiness_conditions() {
        let complete = "[+]node ok\n[+]leader ok\n[+]store ok\n[+]sync ok\n";
        assert!(verify_readyz_sync_body(complete).is_ok());
        assert!(verify_readyz_sync_body("[+]node ok\n[+]leader ok\n[+]store ok\n").is_err());
        assert!(verify_readyz_sync_body("[+]node ok\n[+]leader ok\n[+]store ok\n[+]sync failed\n").is_err());
    }

    #[test]
    fn readyz_url_requires_operator_supplied_https_origin() {
        assert_eq!(readiness_endpoint("https://replica.example:4001/").unwrap().as_str(), "https://replica.example:4001/readyz?sync&timeout=4s");
        for invalid in [
            "http://replica.example:4001/",
            "https://replica.example/",
            "https://user:pass@replica.example:4001/",
            "https://replica.example:4001/other",
            "https://replica.example:4001/?unsafe=1",
        ] {
            assert!(readiness_endpoint(invalid).is_err(), "accepted unsafe endpoint {invalid}");
        }
    }

    fn test_config(seed: Url) -> RqliteConfig {
        RqliteConfig {
            seed_urls: vec![seed],
            basic_auth: Some(crate::config::BasicAuth {
                username: "ha-health".into(),
                password: "test-only-password".into(),
            }),
            ca_certificate: Option::<Certificate>::None,
            client_identity: Option::<Identity>::None,
            request_timeout: Duration::from_secs(2),
            expected_voters: EXPECTED_VOTERS,
        }
    }

    fn healthy_json() -> serde_json::Value {
        let nodes: BTreeMap<String, serde_json::Value> = (1..=3)
            .map(|index| {
                (
                    format!("node-{index}"),
                    serde_json::json!({
                        "api_addr": format!("https://node-{index}.internal:4001"),
                        "addr": format!("node-{index}.internal:4002"),
                        "leader": index == 1,
                        "reachable": true,
                        "voter": true
                    }),
                )
            })
            .collect();
        serde_json::to_value(nodes).unwrap()
    }

    #[tokio::test]
    async fn inspection_uses_status_authorization_and_nodes_v2() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .and(query_param("ver", "2"))
            .and(basic_auth("ha-health", "test-only-password"))
            .respond_with(ResponseTemplate::new(200).set_body_json(healthy_json()))
            .expect(1)
            .mount(&server)
            .await;

        let client = RqliteClient::new(test_config(Url::parse(&server.uri()).unwrap())).unwrap();
        let report = client.inspect().await.unwrap();
        assert_eq!(report.health, crate::ClusterHealth::Healthy);
        assert_eq!(report.observed_voters, 3);
    }

    #[tokio::test]
    async fn missing_api_addr_on_unreachable_voter_is_deserialized_safely() {
        let server = MockServer::start().await;
        let mut nodes = healthy_json();
        let unreachable = nodes
            .get_mut("node-3")
            .and_then(serde_json::Value::as_object_mut)
            .unwrap();
        unreachable.insert("reachable".into(), serde_json::Value::Bool(false));
        unreachable.remove("api_addr");

        Mock::given(method("GET"))
            .and(path("/nodes"))
            .and(query_param("ver", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(nodes))
            .expect(1)
            .mount(&server)
            .await;

        let client = RqliteClient::new(test_config(Url::parse(&server.uri()).unwrap())).unwrap();
        let report = client.inspect().await.unwrap();
        assert_eq!(report.health, crate::ClusterHealth::Degraded);
        assert_eq!(report.observed_voters, 3);
    }

    #[tokio::test]
    async fn authentication_failure_does_not_fall_through_to_another_seed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;

        let client = RqliteClient::new(test_config(Url::parse(&server.uri()).unwrap())).unwrap();
        assert!(matches!(
            client.inspect().await,
            Err(HaError::AuthenticationRejected { .. })
        ));
    }

    #[tokio::test]
    async fn failed_seed_falls_through_to_the_next_configured_seed() {
        let unavailable = MockServer::start().await;
        let healthy = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&unavailable)
            .await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .and(query_param("ver", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(healthy_json()))
            .expect(1)
            .mount(&healthy)
            .await;

        let mut config = test_config(Url::parse(&unavailable.uri()).unwrap());
        config.seed_urls.push(Url::parse(&healthy.uri()).unwrap());
        let client = RqliteClient::new(config).unwrap();
        let report = client.inspect().await.unwrap();
        assert_eq!(report.health, crate::ClusterHealth::Healthy);
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let source = MockServer::start().await;
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/nodes", target.uri())),
            )
            .expect(1)
            .mount(&source)
            .await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(healthy_json()))
            .expect(0)
            .mount(&target)
            .await;

        let client = RqliteClient::new(test_config(Url::parse(&source.uri()).unwrap())).unwrap();
        assert!(matches!(
            client.inspect().await,
            Err(HaError::HttpStatus { status: 302, .. })
        ));
    }

    #[tokio::test]
    async fn oversized_topology_response_is_rejected_before_json_decode() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![
                b'x';
                MAX_TOPOLOGY_RESPONSE_BYTES + 1
            ]))
            .expect(1)
            .mount(&server)
            .await;

        let client = RqliteClient::new(test_config(Url::parse(&server.uri()).unwrap())).unwrap();
        assert!(matches!(
            client.inspect().await,
            Err(HaError::ResponseTooLarge { limit: MAX_TOPOLOGY_RESPONSE_BYTES })
        ));
    }

    #[tokio::test]
    async fn malformed_topology_is_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nodes"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;

        let client = RqliteClient::new(test_config(Url::parse(&server.uri()).unwrap())).unwrap();
        assert!(matches!(client.inspect().await, Err(HaError::InvalidTopology(_))));
    }
}
