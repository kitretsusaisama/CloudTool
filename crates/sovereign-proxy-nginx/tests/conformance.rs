//! Nginx Proxy Conformance Matrix Tests (T10, Phase 09.5)
//!
//! Validates the T10 conformance row requirements for NginxProxy.

use sovereign_core::error::AppError;
use sovereign_core::ports::{normalize_host, DesiredRoute, RateLimit};
use sovereign_proxy_nginx::{parse_nginx_routes, render_conf};

#[test]
fn row_empty_route_set() {
    let conf = render_conf(&[], 1).expect("empty route set must render successfully");
    let routes = parse_nginx_routes(&conf);
    assert!(routes.is_empty(), "empty route set must inspect to an empty route list");
}

#[test]
fn row_one_route_round_trip() {
    let desired = [DesiredRoute::new("api.example.com", 8080)];
    let conf = render_conf(&desired, 1).expect("single route must render successfully");
    assert!(conf.contains("server_name api.example.com;"));
    assert!(conf.contains("upstream sovereign_app_8080"));
    assert!(conf.contains("server 127.0.0.1:8080;"));

    let routes = parse_nginx_routes(&conf);
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].host, "api.example.com");
    assert_eq!(routes[0].upstream.as_deref(), Some("127.0.0.1:8080"));
    assert_eq!(routes[0].timeout_secs, None);
    assert_eq!(routes[0].limit, None);
}

#[test]
fn row_host_normalization() {
    let host = normalize_host("API.EXAMPLE.COM.").unwrap();
    assert_eq!(host, "api.example.com");

    let desired = [DesiredRoute::new("API.EXAMPLE.COM.", 8080)];
    let conf = render_conf(&desired, 1).expect("uppercase and trailing dot must normalize");
    assert!(conf.contains("server_name api.example.com;"));

    let routes = parse_nginx_routes(&conf);
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].host, "api.example.com");
}

#[test]
fn row_unicode_host_refused() {
    let desired = [DesiredRoute::new("münchen.example.com", 8080)];
    let err = render_conf(&desired, 1).unwrap_err();
    assert!(matches!(err, AppError::Validation(_)));

    let err_norm = normalize_host("münchen.example.com").unwrap_err();
    assert!(matches!(err_norm, AppError::Validation(_)));
}

#[test]
fn row_reserved_port_refused() {
    let desired = [DesiredRoute::new("api.example.com", 2019)];
    let err = render_conf(&desired, 1).unwrap_err();
    assert!(matches!(err, AppError::Validation(_)));

    let desired_zero = [DesiredRoute::new("api.example.com", 0)];
    let err_zero = render_conf(&desired_zero, 1).unwrap_err();
    assert!(matches!(err_zero, AppError::Validation(_)));
}

#[test]
fn row_timeout_rendering_and_census() {
    let desired = [DesiredRoute::new("api.example.com", 8080).with_policy(Some(45), None)];
    let conf = render_conf(&desired, 1).expect("timeout policy must render");
    assert!(conf.contains("proxy_read_timeout 45s;"));

    let routes = parse_nginx_routes(&conf);
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].timeout_secs, Some(45));
}

#[test]
fn row_rate_limit_rendering_and_census() {
    let desired = [
        DesiredRoute::new("api.example.com", 8080).with_policy(
            None,
            Some(RateLimit { rps: 20, burst: 10 }),
        ),
    ];
    let conf = render_conf(&desired, 1).expect("rate limit policy must render");
    assert!(conf.contains("limit_req_zone"));
    assert!(conf.contains("rate=20r/s"));
    assert!(conf.contains("limit_req zone="));
    assert!(conf.contains("burst=10 nodelay;"));

    let routes = parse_nginx_routes(&conf);
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].limit, Some(RateLimit { rps: 20, burst: 10 }));
}

#[test]
fn row_unknown_host_default_response_documented() {
    // In Nginx, sovereign renders `vhosts.conf` which is included into nginx.conf.
    // Unknown hosts that do not match any rendered `server_name` fall through to nginx's default_server.
    // An empty route set renders no matching server blocks:
    let conf = render_conf(&[], 1).unwrap();
    let routes = parse_nginx_routes(&conf);
    assert!(!routes.iter().any(|r| r.host == "unknown.example.com"));
    assert!(conf.contains("# route_count: 0"));
}
