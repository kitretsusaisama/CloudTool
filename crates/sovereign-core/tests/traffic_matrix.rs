//! T10 Conformance Matrix Spec Tests (Phase 09.5)
//!
//! Validates the pure specification, normalization, policy, and
//! derivation rules defined in `docs/plans/features/09-traffic-certs.md`.

use sovereign_core::domain::{
    AppEnv, AppId, DeploymentEvent, DeploymentStatus, NewApp, NewDeployment, NewDomain, PortPolicy,
    Strategy,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{
    ensure_upstream_port_allowed, ensure_upstream_port_allowed_with_policy, normalize_host,
    DesiredRoute, RateLimit, StoragePort, PLATFORM_RESERVED_PORTS,
};
use sovereign_core::use_cases::reconcile::derive_desired_routes;
use sovereign_storage_sqlite::SqliteState;

async fn new_test_db() -> SqliteState {
    let name = format!("traffic-matrix-{}", uuid::Uuid::new_v4());
    SqliteState::open_in_memory_named(&name).await.unwrap()
}

async fn create_test_app(s: &dyn StoragePort, name: &str) -> AppId {
    s.create_app(
        NewApp {
            name: name.to_string(),
            owner: "team".into(),
            env: AppEnv::Prod,
            config_yaml: format!("name: {name}\nframework: generic\nport: 8080\n"),
            ..Default::default()
        },
        "test",
    )
    .await
    .unwrap()
    .id
}

async fn create_healthy_deployment(s: &dyn StoragePort, app_id: AppId, port: u16) {
    let mut d = s
        .begin_deployment(
            NewDeployment {
                app_id,
                image_ref: "app:v1".to_string(),
                strategy: Strategy::Recreate,
                triggered_by: "system:test".into(),
                risk_score: None,
                job_id: None,
            },
            "test",
        )
        .await
        .unwrap();

    for next in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        d = s
            .transition_deployment(
                d.id,
                DeploymentEvent {
                    to: next,
                    error: None,
                    failure: None,
                    actor: "test".into(),
                },
                "test",
            )
            .await
            .unwrap();
    }
    s.set_deployment_host_port(d.id, port, "test").await.unwrap();
}

#[tokio::test]
async fn row_empty_route_set_derives_empty() {
    let storage = new_test_db().await;
    let routes = derive_desired_routes(&storage).await.unwrap();
    assert!(routes.is_empty(), "empty route set must derive empty");
}

#[tokio::test]
async fn row_one_route_roundtrip() {
    let storage = new_test_db().await;
    let app_id = create_test_app(&storage, "app-one").await;
    create_healthy_deployment(&storage, app_id, 8080).await;

    let _dom = storage
        .add_domain(
            NewDomain {
                app_id,
                hostname: "api.example.com".into(),
                verification_token: Some("tok123".into()),
                route_timeout_secs: Some(30),
                rate_limit_rps: Some(100),
                rate_limit_burst: Some(20),
            },
            "test",
        )
        .await
        .unwrap();

    // Verify domain so it participates in routing
    storage
        .verify_domain("api.example.com", "manual", "test")
        .await
        .unwrap();

    let routes = derive_desired_routes(&storage).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].host, "api.example.com");
    assert_eq!(routes[0].upstream_port, 8080);
    assert_eq!(routes[0].timeout_secs, Some(30));
    assert_eq!(routes[0].limit, Some(RateLimit { rps: 100, burst: 20 }));
}

#[tokio::test]
async fn row_duplicate_host_different_upstream_refused_at_derive_time() {
    let storage = new_test_db().await;
    let app1_id = create_test_app(&storage, "app1").await;
    let app2_id = create_test_app(&storage, "app2").await;

    create_healthy_deployment(&storage, app1_id, 8081).await;
    create_healthy_deployment(&storage, app2_id, 8082).await;

    // Both apps claim api.example.com
    storage
        .add_domain(
            NewDomain {
                app_id: app1_id,
                hostname: "api.example.com".into(),
                verification_token: Some("tok1".into()),
                route_timeout_secs: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
            },
            "test",
        )
        .await
        .unwrap();
    storage
        .verify_domain("api.example.com", "manual", "test")
        .await
        .unwrap();

    storage
        .add_domain(
            NewDomain {
                app_id: app2_id,
                hostname: "API.EXAMPLE.COM.".into(), // Normalized to same host
                verification_token: Some("tok2".into()),
                route_timeout_secs: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
            },
            "test",
        )
        .await
        .unwrap();
    storage
        .verify_domain("API.EXAMPLE.COM.", "manual", "test")
        .await
        .unwrap();

    // Derive must refuse conflicting upstreams at derive time with Conflict error
    let err = derive_desired_routes(&storage).await.unwrap_err();
    assert!(
        matches!(err, AppError::Conflict(_, _)),
        "Conflicting upstreams for same host must return Conflict, got {err:?}"
    );
}

#[tokio::test]
async fn row_duplicate_host_identical_upstream_dedupes() {
    let storage = new_test_db().await;
    let app_id = create_test_app(&storage, "app-dedupe").await;
    create_healthy_deployment(&storage, app_id, 8080).await;

    storage
        .add_domain(
            NewDomain {
                app_id,
                hostname: "api.example.com".into(),
                verification_token: Some("tok1".into()),
                route_timeout_secs: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
            },
            "test",
        )
        .await
        .unwrap();
    storage
        .verify_domain("api.example.com", "manual", "test")
        .await
        .unwrap();

    storage
        .add_domain(
            NewDomain {
                app_id,
                hostname: "API.EXAMPLE.COM.".into(),
                verification_token: Some("tok2".into()),
                route_timeout_secs: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
            },
            "test",
        )
        .await
        .unwrap();
    storage
        .verify_domain("API.EXAMPLE.COM.", "manual", "test")
        .await
        .unwrap();

    let routes = derive_desired_routes(&storage).await.unwrap();
    assert_eq!(routes.len(), 1, "identical upstreams must deduplicate cleanly");
    assert_eq!(routes[0].host, "api.example.com");
}

#[tokio::test]
async fn row_reserved_port_refused() {
    assert!(ensure_upstream_port_allowed(0).is_err());
    for &port in PLATFORM_RESERVED_PORTS {
        let err = ensure_upstream_port_allowed(port).unwrap_err();
        assert!(matches!(err, AppError::Validation(_)));
    }
    assert!(ensure_upstream_port_allowed(8080).is_ok());
    assert!(ensure_upstream_port_allowed(3000).is_ok());
}

#[tokio::test]
async fn row_non_allowlisted_published_port_refused() {
    let policy = PortPolicy::Allowlist(vec![8080, 8444]);
    assert!(ensure_upstream_port_allowed_with_policy(8080, Some(&policy)).is_ok());
    assert!(ensure_upstream_port_allowed_with_policy(8444, Some(&policy)).is_ok());

    let err = ensure_upstream_port_allowed_with_policy(9090, Some(&policy)).unwrap_err();
    assert!(matches!(err, AppError::Validation(_)));

    // Reserved port is refused even if in allowlist
    let bad_policy = PortPolicy::Allowlist(vec![2019]);
    assert!(ensure_upstream_port_allowed_with_policy(2019, Some(&bad_policy)).is_err());
}

#[tokio::test]
async fn row_host_normalization_trailing_dot_and_uppercase() {
    let norm = normalize_host("API.EXAMPLE.COM.").unwrap();
    assert_eq!(norm, "api.example.com");

    let norm_wildcard = normalize_host("*.EXAMPLE.COM.").unwrap();
    assert_eq!(norm_wildcard, "*.example.com");
}

#[tokio::test]
async fn row_unicode_host_refused() {
    let err = normalize_host("münchen.example.com").unwrap_err();
    assert!(matches!(err, AppError::Validation(_)));

    let err_cjk = normalize_host("東京.example.com").unwrap_err();
    assert!(matches!(err_cjk, AppError::Validation(_)));
}

#[tokio::test]
async fn row_timeout_and_rate_limit_policy_in_desired_route() {
    let r1 = DesiredRoute::new("a.com", 8080).with_policy(Some(60), Some(RateLimit { rps: 10, burst: 5 }));
    let r2 = DesiredRoute::new("a.com", 8080).with_policy(Some(120), Some(RateLimit { rps: 10, burst: 5 }));

    assert_ne!(r1, r2, "timeout change must produce unequal DesiredRoute");
    assert_eq!(r1.host, "a.com");
    assert_eq!(r1.upstream_port, 8080);
    assert_eq!(r1.timeout_secs, Some(60));
    assert_eq!(r1.limit.unwrap().rps, 10);
}
