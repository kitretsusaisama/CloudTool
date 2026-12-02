//! Caddy Proxy Conformance Matrix Tests (T10, Phase 09.5)
//!
//! Validates the T10 conformance row requirements for CaddyProxy.

use serde_json::json;
use sovereign_core::error::AppError;
use sovereign_core::ports::{normalize_host, DesiredRoute, ProxyPort, RateLimit};
use sovereign_proxy_caddy::{route_census, CaddyProxy};

#[test]
fn row_empty_route_set() {
    let empty_cfg = json!({});
    let census = route_census(&empty_cfg);
    assert!(census.is_empty(), "empty Caddy config must inspect to an empty route set");

    let server_empty_cfg = json!({
        "apps": { "http": { "servers": { "srv0": { "routes": {} } } } }
    });
    assert!(route_census(&server_empty_cfg).is_empty());
}

#[test]
fn row_one_route_round_trip() {
    let cfg = json!({
        "apps": { "http": { "servers": { "srv0": { "routes": {
            "route-api_example_com": {
                "match": [{ "host": ["api.example.com"] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "upstreams": [{ "dial": "127.0.0.1:8080" }]
                }],
                "terminal": true
            }
        } } } } }
    });
    let census = route_census(&cfg);
    assert_eq!(census.len(), 1);
    assert_eq!(census[0].host, "api.example.com");
    assert_eq!(census[0].upstream.as_deref(), Some("127.0.0.1:8080"));
    assert_eq!(census[0].timeout_secs, None);
    assert_eq!(census[0].limit, None);
}

#[test]
fn row_host_normalization() {
    let host = normalize_host("API.EXAMPLE.COM.").unwrap();
    assert_eq!(host, "api.example.com", "host must be lowercased and stripped of trailing dot");

    let wildcard = normalize_host("*.EXAMPLE.COM.").unwrap();
    assert_eq!(wildcard, "*.example.com");
}

#[test]
fn row_unicode_host_refused() {
    let err = normalize_host("münchen.example.com").unwrap_err();
    assert!(matches!(err, AppError::Validation(_)));
}

#[tokio::test]
async fn row_reserved_port_refused_before_mutation() {
    let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
    let routes = [
        DesiredRoute::new("api.example.com", 2019), // Caddy admin port
    ];
    let err = proxy.apply_candidate(1, &routes).await.unwrap_err();
    assert!(
        matches!(err, AppError::Validation(_)),
        "Reserved upstream port 2019 must be refused at validation, got {err:?}"
    );
}

#[test]
fn row_timeout_census_extraction() {
    let cfg = json!({
        "apps": { "http": { "servers": { "srv0": { "routes": {
            "route-api_example_com": {
                "match": [{ "host": ["api.example.com"] }],
                "handle": [{
                    "handler": "reverse_proxy",
                    "transport": {
                        "protocol": "http",
                        "dial_timeout": "45s",
                        "read_timeout": "45s"
                    },
                    "upstreams": [{ "dial": "127.0.0.1:8080" }]
                }],
                "terminal": true
            }
        } } } } }
    });
    let census = route_census(&cfg);
    assert_eq!(census.len(), 1);
    assert_eq!(census[0].timeout_secs, Some(45));
}

#[tokio::test]
async fn row_rate_limit_explicitly_unsupported() {
    let proxy = CaddyProxy::new_unconnected("http://127.0.0.1:1");
    let routes = [
        DesiredRoute::new("api.example.com", 8080).with_policy(None, Some(RateLimit { rps: 10, burst: 5 })),
    ];
    let err = proxy.apply_candidate(1, &routes).await.unwrap_err();
    assert!(
        matches!(err, AppError::Unsupported(_)),
        "Caddy must explicitly return AppError::Unsupported for rate limiting, got {err:?}"
    );
}

#[test]
fn row_unknown_host_default_response_documented() {
    // In Caddy, an unknown host that doesn't match any route under srv0
    // returns HTTP 404 (or TLS handshake failure if no TLS cert covers it).
    // An empty config census observes 0 routes, ensuring unknown hosts hit the default 404.
    let empty_cfg = json!({
        "apps": { "http": { "servers": { "srv0": { "routes": {} } } } }
    });
    let routes = route_census(&empty_cfg);
    assert!(!routes.iter().any(|r| r.host == "unknown.example.com"));
}
