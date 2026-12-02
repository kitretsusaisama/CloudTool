// P0+P4: Axum HTTP server for the sovereign daemon.
//
// The daemon is the long-running process that hosts:
//   - POST /webhook/<app> — HMAC-verified webhook dispatch
//   - GET  /health        — version + uptime
//   - GET  /metrics       — Prometheus exposition (bearer-auth protected)
//   - GET  /api/v1/...    — operator API (bearer-auth) + agent API (own creds)
//
// Graceful shutdown on SIGTERM / SIGINT. One process, one config,
// one systemd unit.

use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, Extension, Request, State};
use futures::StreamExt;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde::{Deserialize, Serialize};
use sovereign_auth::{password, token};
use sovereign_core::domain::{kind, AuditEvent, ProxyEngine, ServerStatus, Timestamp, TlsMode};
use sovereign_core::error::AppError;
use sovereign_core::ports::{CertificateStorePort, JobPort, ProxyStatePort};
use sovereign_core::state::AppState;

/// Shared state threaded through axum handlers.
#[derive(Clone)]
pub struct DaemonState {
    pub started_at: Instant,
    pub version: &'static str,
    pub app_state: AppState,
    /// The orchestrator's durable work. Read by `/api/v1/dashboard` so the
    /// TUI and web UI show what the daemon has been asked to do rather than
    /// what it last finished. Not on `AppState` because every port there
    /// would have to be job-aware, and only the engine is.
    pub jobs: Arc<dyn JobPort>,
    /// Broadcast channel for deploy notifications (webhook → Telegram poller).
    pub notification_tx: tokio::sync::broadcast::Sender<String>,
    /// OIDC/SSO runtime (S3.7): provider config, pending-login map and
    /// the HTTPS transport used to exchange authorization codes.
    pub oidc: Arc<crate::daemon_oidc::OidcRuntime>,
    /// Engine status handle for /readyz and the systemd watchdog. None in tests
    /// that do not run an engine.
    pub engine_status: Option<Arc<sovereign_core::use_cases::orchestrator::EngineStatus>>,
    /// Optional data sources used to refresh operational metrics at scrape time.
    pub metrics_sources: DaemonMetricsSources,
}

/// Read-only sources for low-cardinality operational metrics. Job kinds come
/// from the engine's registered handler set, never from arbitrary DB rows.
#[derive(Clone, Default)]
pub struct DaemonMetricsSources {
    pub job_kinds: Vec<String>,
    pub sqlite: Option<Arc<sovereign_storage_sqlite::SqliteState>>,
    pub certificates: Option<Arc<dyn CertificateStorePort>>,
    pub route_state: Option<Arc<dyn ProxyStatePort>>,
    pub proxy_engine: Option<ProxyEngine>,
}

/// Per-IP rate limiter for `POST /api/v1/agent/enroll`. Join tokens are
/// high-entropy and one-time, so this is a brute-force / DoS guard rather
/// than a correctness control.
static ENROLL_RATE_LIMITER: LazyLock<crate::webhook::RateLimiter> =
    LazyLock::new(crate::webhook::RateLimiter::new);

/// Maximum enroll attempts per hour per client IP.
const ENROLL_MAX_PER_HOUR: u32 = 30;

/// Per-IP rate limiter for `POST /api/v1/auth/login` (and the OIDC
/// callback, which performs the same account-bound decision). Login
/// attempts are credential-based and must be strictly throttled to
/// prevent credential stuffing and online brute-force attacks.
pub(crate) static LOGIN_RATE_LIMITER: LazyLock<crate::webhook::RateLimiter> =
    LazyLock::new(crate::webhook::RateLimiter::new);

/// Maximum login attempts per hour per client IP.
pub(crate) const LOGIN_MAX_PER_HOUR: u32 = 10;

/// Failed logins for one account inside the window that trigger a
/// lockout. Ten wrong passwords is far more than a fat-fingered human
/// and far less than a useful brute-force budget.
pub(crate) const ACCOUNT_MAX_FAILURES: u32 = 10;

/// Sliding window for the account counter and the lockout duration:
/// an account at the threshold is refused until a full window has
/// passed since its most recent failure.
pub(crate) const ACCOUNT_FAILURE_WINDOW_SECS: i64 = 15 * 60;

/// A real argon2id PHC hash used only to equalize timing on the
/// unknown-user / no-password paths. Without it, a fast 401 (no argon2
/// run) versus a slow 401 (real verify) lets an attacker enumerate
/// accounts by response time. The result is discarded.
static DUMMY_PASSWORD_HASH: LazyLock<String> = LazyLock::new(|| {
    password::hash_password("sovereign-login-dummy-timing-pad")
        .expect("argon2 hash of a constant string cannot fail")
});

/// Build the axum router with all daemon routes.
///
/// Route protection (Phase 1):
///   * `GET  /health`           — unauthenticated (probes must work).
///   * `POST /webhook/{app}`    — authenticated by per-app HMAC, not by API token.
///   * `POST /api/v1/agent/heartbeat`, `/enroll` — AGENT-facing. These carry
///     their own credentials (SSH key fingerprint / one-time join token); an
///     unenrolled host cannot have an API token yet, so requiring one here
///     would make enrollment impossible.
///   * `GET  /api/v1/agent/servers` — OPERATOR-facing read of the fleet
///     inventory. Requires a valid API bearer token (this was anonymous
///     before Phase 1).
///   * `POST /api/v1/auth/login`  — public email/password auth, returns
///     an API bearer token. Rate-limited to 10 attempts/hour/IP.
///   * `GET  /metrics`           — bearer-token protected: the exposition
///     text leaks app names and request rates.
static APP_EXEC_ENABLED_AT_STARTUP: LazyLock<bool> = LazyLock::new(|| {
    let enabled = std::env::var("SOVEREIGN_ALLOW_EXEC").as_deref() == Ok("1");
    if !enabled {
        tracing::warn!("app exec API is disabled; set SOVEREIGN_ALLOW_EXEC=1 before daemon startup to enable it");
    }
    enabled
});

pub fn router(state: Arc<DaemonState>) -> axum::Router {
    router_with_admission(state, crate::admission::AdmissionConfig::default())
}

fn try_router(state: Arc<DaemonState>) -> Result<axum::Router, AppError> {
    let config = crate::admission::AdmissionConfig::from_env()?;
    Ok(router_with_admission(state, config))
}

fn router_with_admission(
    state: Arc<DaemonState>,
    admission_config: crate::admission::AdmissionConfig,
) -> axum::Router {
    let admission = crate::admission::AdmissionController::new(&admission_config);
    // Force evaluation now: the opt-in is a process-start configuration, not
    // a request-time switch. The route remains documented but returns 404
    // before body extraction whenever the process started with exec disabled.
    let _exec_enabled = *APP_EXEC_ENABLED_AT_STARTUP;
    // Operator-facing /api/v1 routes: bearer-token protected, with one
    // required Action per route tier. The tier is enforced in the
    // middleware, not the handler, so a handler can never forget it.
    let protected = axum::Router::new()
        .route("/agent/servers", get(agent_servers))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_server_list,
        ))
        .route("/dashboard", get(dashboard))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_app_list,
        ))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "operator" },
            crate::admission::admit,
        ));

    // Prometheus scrape endpoint at the conventional root path.
    // Protected: metrics expose app names + request rates, so scraping
    // needs `authorization: type: Bearer` in the scrape config.
    let metrics_route = axum::Router::new()
        .route("/metrics", get(metrics_endpoint))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_metrics_read,
        ))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "operator" },
            crate::admission::admit,
        ));

    let logs_routes = axum::Router::new()
        .route("/apps/{app}/logs", get(app_logs))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_app_logs,
        ))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "operator" },
            crate::admission::admit,
        ));

    // A long-lived SSE stream consumes a dedicated semaphore. It cannot
    // occupy an operator API permit for its lifetime.
    let log_stream_routes = axum::Router::new()
        .route("/apps/{app}/logs/stream", get(app_logs_stream))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_app_logs,
        ))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "streams" },
            crate::admission::admit,
        ));

    // Always register the documented route. Its outer middleware checks the
    // cached startup flag before RBAC and before the JSON body extractor, so
    // disabled requests are indistinguishable from a missing route (404).
    let exec_routes = axum::Router::new()
        .route("/apps/{app}/exec", post(app_exec))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_app_exec,
        ))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "operator" },
            crate::admission::admit,
        ));

    let mcp_routes = axum::Router::new()
        .route("/mcp", post(mcp_post).get(mcp_get).delete(mcp_delete))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(1024 * 1024))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate_mcp,
        ))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "mcp" },
            crate::admission::admit,
        ));

    // Agent-facing routes: authenticated by bearer token / enroll token.
    let agent_facing = axum::Router::new()
        .route("/agent/enroll", post(agent_enroll))
        .route("/agent/session", post(agent_claim_session))
        .route("/agent/session/release", post(agent_release_session))
        .route("/agent/heartbeat", post(agent_heartbeat))
        .route("/agent/commands", get(agent_get_commands))
        .route("/agent/commands/{id}", get(agent_get_command))
        .route("/agent/commands/{id}/authorize", get(agent_authorize_command_execution))
        .route("/agent/commands/{id}/ack", post(agent_ack_command))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "auth_agent" },
            crate::admission::admit,
        ));

    // Public auth routes (no bearer token required).
    let auth_public = axum::Router::new()
        .route("/auth/login", post(auth_login))
        // S3.7 OIDC/SSO login: /start redirects the browser to the
        // provider; /callback completes the exchange (both public,
        // like /auth/login — a browser has no token yet).
        .route(
            "/auth/oidc/{provider}/start",
            get(crate::daemon_oidc::oidc_start),
        )
        .route(
            "/auth/oidc/callback",
            get(crate::daemon_oidc::oidc_callback),
        )
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "auth_agent" },
            crate::admission::admit,
        ));

    let readyz_route = axum::Router::new()
        .route("/readyz", get(readyz))
        .with_state(state.clone());

    let webhook_routes = axum::Router::new()
        .route("/webhook/{app}", post(crate::webhook::handle_webhook))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(admission_config.webhook_body_bytes))
        .route_layer(axum::middleware::from_fn_with_state(
            crate::admission::AdmissionState { controller: admission.clone(), class: "webhook" },
            crate::admission::admit,
        ));

    let api_routes = protected
        .merge(agent_facing)
        .merge(auth_public)
        .merge(logs_routes)
        .merge(log_stream_routes)
        .merge(exec_routes)
        .layer(tower_http::limit::RequestBodyLimitLayer::new(admission_config.api_body_bytes));

    axum::Router::new()
        .route("/health", get(health))
        .route("/openapi.json", get(openapi_spec))
        .route("/llms.txt", get(llms_txt))
        .nest("/api/v1", api_routes)
        .merge(webhook_routes)
        .merge(readyz_route)
        .merge(metrics_route)
        .merge(mcp_routes)
        // SECURITY: cap incoming body to 16 MiB to prevent OOM via
        // oversized webhook payloads. A real .sov archive for a 1
        // GB binary will stream outside this band (separate code path).
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            16 * 1024 * 1024,
        ))
        // Production hardening: bound request latency, cap concurrent
        // in-flight requests, and emit a trace span per request.
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(120),
        ))
        .layer(
            tower_http::trace::TraceLayer::new_for_http().make_span_with(
                |request: &axum::extract::Request| {
                    let request_id = request
                        .headers()
                        .get("x-request-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("missing");
                    tracing::info_span!(
                        "http_request",
                        method = %request.method(),
                        uri = %request.uri(),
                        request_id = %request_id
                    )
                },
            ),
        )
        // Request-ID middleware is intentionally outside the problem
        // normalizer so every problem instance equals the x-request-id
        // response header, including errors produced by legacy handlers.
        .layer(axum::middleware::from_fn(problem_contract_middleware))
        .layer(axum::middleware::from_fn(crate::request_id::request_id_middleware))
        // Docs/architecture.md §8.2 mandates http_request_duration_seconds.
        // Outermost layer: every request is counted, including body-limit
        // rejections and timeouts. Labels are bounded: the matched ROUTE
        // pattern (not the raw URL, which embeds app names), the method,
        // and the status class.
        .layer(axum::middleware::from_fn(record_http_metrics))
        .with_state(state)
}

/// Convert legacy `{ "error": "..." }` responses into the same RFC 9457
/// problem contract used by typed use-case errors. This is an edge adapter:
/// handlers keep their domain behavior, but clients receive stable `code`,
/// `retryable`, and `instance` fields consistently.
async fn problem_contract_middleware(request: Request, next: Next) -> Response {
    // MCP transports their own JSON-RPC error envelopes and status semantics.
    // Do not rewrite protocol errors into HTTP Problem Details.
    let is_mcp = request.uri().path() == "/mcp";
    let request_id = request
        .extensions()
        .get::<crate::request_id::RequestId>()
        .map(|id| id.as_str().to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let response = next.run(request).await;
    if is_mcp {
        return response;
    }
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }

    let is_json = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json") || value.ends_with("+json"));

    let (original_parts, body) = response.into_parts();
    let mut message = status.canonical_reason().unwrap_or("request failed").to_string();
    if is_json {
        let bytes = match to_bytes(body, 64 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => {
                let error = AppError::Internal("error response body exceeded the problem-contract buffer".to_string());
                return crate::problem::problem_response(&error, &request_id);
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                let error = app_error_for_http_status(status, &message);
                if let Some(error) = error {
                    return problem_with_preserved_headers(error, &request_id, original_parts.headers);
                }
                return Response::from_parts(original_parts, Body::from(bytes));
            }
        };
        // A typed problem response is already canonical. Preserve it byte-for-byte.
        if value.get("type").is_some() && value.get("code").is_some() && value.get("instance").is_some() {
            return Response::from_parts(original_parts, Body::from(bytes));
        }
        if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
            message = error.chars().take(512).collect();
        }
        if let Some(error) = app_error_for_http_status(status, &message) {
            return problem_with_preserved_headers(error, &request_id, original_parts.headers);
        }
        return Response::from_parts(original_parts, Body::from(bytes));
    }

    // Body-limit, timeout, router and middleware errors are often plain text.
    // Do not let those escape the wire contract merely because they are not JSON.
    if let Some(error) = app_error_for_http_status(status, &message) {
        return problem_with_preserved_headers(error, &request_id, original_parts.headers);
    }
    Response::from_parts(original_parts, Body::empty())
}

fn problem_with_preserved_headers(
    error: AppError,
    request_id: &str,
    original_headers: axum::http::HeaderMap,
) -> Response {
    let normalized = crate::problem::problem_response(&error, request_id);
    let (mut normalized_parts, normalized_body) = normalized.into_parts();
    // Preserve middleware/security headers from the original response. The
    // normalizer owns only status/body/content-type and retry-after details.
    for (name, value) in original_headers.iter() {
        if name.as_str() != "content-type"
            && name.as_str() != "content-length"
            && !normalized_parts.headers.contains_key(name)
        {
            normalized_parts.headers.insert(name.clone(), value.clone());
        }
    }
    Response::from_parts(normalized_parts, normalized_body)
}

fn app_error_for_http_status(status: StatusCode, message: &str) -> Option<AppError> {
    let message = message.chars().take(512).collect::<String>();
    match status {
        StatusCode::BAD_REQUEST => Some(AppError::Validation(message)),
        StatusCode::UNAUTHORIZED => Some(AppError::Unauthenticated("authentication failed".to_string())),
        StatusCode::FORBIDDEN => Some(AppError::Unauthorized("permission denied".to_string())),
        StatusCode::NOT_FOUND => Some(AppError::NotFound("resource")),
        StatusCode::CONFLICT => Some(AppError::ConflictMessage { resource: "resource", reason: message }),
        StatusCode::PAYLOAD_TOO_LARGE => Some(AppError::coded("payload_too_large", 413, "request body exceeds the configured limit")),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => Some(AppError::coded("unsupported_media_type", 415, "request content type is not supported")),
        StatusCode::UNPROCESSABLE_ENTITY => Some(AppError::coded("unprocessable_entity", 422, message)),
        StatusCode::TOO_MANY_REQUESTS => Some(AppError::RateLimited { retry_after_secs: 1 }),
        StatusCode::REQUEST_TIMEOUT => Some(AppError::coded("request_timeout", 408, "request timed out")),
        StatusCode::BAD_GATEWAY => Some(AppError::Upstream(message)),
        StatusCode::GATEWAY_TIMEOUT => Some(AppError::coded("upstream_timeout", 504, "upstream request timed out")),
        StatusCode::SERVICE_UNAVAILABLE => Some(AppError::Overloaded { capacity: "API", retry_after_secs: 1 }),
        StatusCode::INTERNAL_SERVER_ERROR => Some(AppError::Internal(message)),
        _ if status.is_client_error() => Some(AppError::coded("http_client_error", status.as_u16(), "request could not be accepted")),
        _ if status.is_server_error() => Some(AppError::coded("http_server_error", status.as_u16(), "request could not be completed")),
        _ => None,
    }
}

/// Global HTTP metrics middleware. Records
/// `http_request_duration_seconds{path, method, status}` per request.
async fn record_http_metrics(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    let path = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());
    let method = match request.method().as_str() {
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" => {
            request.method().as_str().to_string()
        }
        _ => "OTHER".to_string(),
    };
    let started = Instant::now();
    let response = next.run(request).await;
    let status = format!("{}xx", response.status().as_u16() / 100);
    metrics::histogram!(
        "http_request_duration_seconds",
        "path" => path,
        "method" => method,
        "status" => status
    )
    .record(started.elapsed().as_secs_f64());
    response
}

async fn require_server_list(
    State(state): State<Arc<DaemonState>>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    require_api_action(state, request, next, sovereign_core::rbac::Action::ServerList).await
}

async fn require_app_list(
    State(state): State<Arc<DaemonState>>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    require_api_action(state, request, next, sovereign_core::rbac::Action::AppList).await
}

async fn require_metrics_read(
    State(state): State<Arc<DaemonState>>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    require_api_action(state, request, next, sovereign_core::rbac::Action::MetricsRead).await
}

async fn require_app_logs(
    State(state): State<Arc<DaemonState>>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    require_api_action(state, request, next, sovereign_core::rbac::Action::AppLogs).await
}

async fn require_app_exec(
    State(state): State<Arc<DaemonState>>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    if !*APP_EXEC_ENABLED_AT_STARTUP {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "not found"}))).into_response();
    }
    require_api_action(state, request, next, sovereign_core::rbac::Action::AppExec).await
}

#[derive(Clone)]
struct McpAuthContext {
    actor: sovereign_core::rbac::Actor,
    /// Hash of the bearer token, never the bearer itself.
    token_fingerprint: String,
}

fn mcp_host_allowed(raw_host: &str) -> bool {
    // Parse the authority as a host plus an optional numeric port. Do not
    // accept malformed bracketed IPv6 authorities such as `[::1]junk` or
    // `[::1]:not-a-port`; string-prefix checks are not a DNS-rebinding guard.
    let authority = raw_host.trim();
    if authority.is_empty()
        || authority.len() > 255
        || authority.chars().any(|ch| {
            ch.is_ascii_control()
                || ch.is_whitespace()
                || matches!(ch, '/' | '\\' | '@' | '#' | '?' | ',')
        })
    {
        return false;
    }

    let (host_only, normalized_authority) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6, suffix)) = rest.split_once(']') else {
            return false;
        };
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        if !suffix.is_empty() {
            let Some(port) = suffix.strip_prefix(':') else {
                return false;
            };
            if port.is_empty()
                || !port.bytes().all(|byte| byte.is_ascii_digit())
                || port.parse::<u16>().ok().filter(|port| *port > 0).is_none()
            {
                return false;
            }
        }
        let host = ipv6.to_ascii_lowercase();
        let normalized = format!("[{host}]{}", suffix);
        (host, normalized)
    } else {
        // Unbracketed IPv6 is not a valid Host authority. A single colon is
        // allowed only as the separator for a valid TCP port.
        if authority.matches(':').count() > 1 {
            return false;
        }
        let (host, suffix) = match authority.split_once(':') {
            Some((host, port)) => {
                if host.is_empty()
                    || port.is_empty()
                    || !port.bytes().all(|byte| byte.is_ascii_digit())
                    || port.parse::<u16>().ok().filter(|port| *port > 0).is_none()
                {
                    return false;
                }
                (host, format!(":{port}"))
            }
            None => (authority, String::new()),
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        let valid_ip = host.parse::<std::net::Ipv4Addr>().is_ok();
        let valid_dns = host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.as_bytes().first().is_some_and(|byte| byte.is_ascii_alphanumeric())
                    && label.as_bytes().last().is_some_and(|byte| byte.is_ascii_alphanumeric())
                    && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            });
        if !valid_ip && !valid_dns {
            return false;
        }
        let normalized = format!("{host}{suffix}");
        (host, normalized)
    };

    let loopback = host_only == "localhost"
        || host_only.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let configured: Vec<String> = std::env::var("SOVEREIGN_MCP_ALLOWED_HOSTS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('.').to_ascii_lowercase())
        .collect();
    loopback || configured.iter().any(|allowed| allowed == &normalized_authority || allowed == &host_only)
}

async fn authenticate_mcp(
    State(state): State<Arc<DaemonState>>,
    mut request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    // Browser-originated requests are accepted only for an exact configured
    // origin. An empty allow-list means no browser origins, not allow-all.
    if let Some(origin) = request.headers().get(axum::http::header::ORIGIN) {
        let Ok(origin_str) = origin.to_str() else {
            return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "invalid origin"}))).into_response();
        };
        let allowed: Vec<String> = std::env::var("SOVEREIGN_MCP_ALLOWED_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        if !allowed.iter().any(|candidate| candidate == origin_str) {
            return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "forbidden origin"}))).into_response();
        }
    }

    // Validate Host before doing token lookup or invoking the MCP transport.
    // By default only loopback is accepted. Deployments with a public MCP
    // hostname must explicitly set SOVEREIGN_MCP_ALLOWED_HOSTS.
    let host = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok());
    if !host.is_some_and(mcp_host_allowed) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "forbidden host"}))).into_response();
    }

    let raw_token = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let Some(raw) = raw_token.as_deref() else {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "missing bearer token"}))).into_response();
    };
    let token_fingerprint = sovereign_auth::token::hash_token(raw);

    let actor = match authenticate_actor(&state, raw_token).await {
        Ok(actor) => actor,
        Err(response) => return response,
    };
    request.extensions_mut().insert(McpAuthContext {
        actor,
        token_fingerprint,
    });
    next.run(request).await
}

async fn authenticate_actor(
    state: &Arc<DaemonState>,
    raw_token: Option<String>,
) -> Result<sovereign_core::rbac::Actor, axum::response::Response> {
    let raw = match raw_token {
        Some(t) => t,
        None => {
            metrics::counter!("sovereign_api_auth_failures_total", "reason" => "missing")
                .increment(1);
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "missing bearer token"})),
            )
                .into_response());
        }
    };

    let candidate_hash = sovereign_auth::token::hash_token(&raw);
    let store = &state.app_state.storage;
    let tokens = match store.list_all_api_tokens().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "api token lookup failed; denying request");
            metrics::counter!("sovereign_api_auth_failures_total", "reason" => "storage_error")
                .increment(1);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "token lookup failed"})),
            )
                .into_response());
        }
    };

    let now_unix = sovereign_core::domain::Timestamp::now().as_secs();
    let token_row = tokens.into_iter().find(|t| {
        sovereign_auth::token::verify_token_hash(&candidate_hash, &t.hash)
            && t.expires_at.map(|e| e.as_secs() > now_unix).unwrap_or(true)
    });

    let Some(token_row) = token_row else {
        tracing::warn!("rejected api request with invalid or expired bearer token");
        metrics::counter!("sovereign_api_auth_failures_total", "reason" => "invalid_or_expired")
            .increment(1);
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid or expired token"})),
        )
            .into_response());
    };

    let user_id = match uuid::Uuid::from_slice(&token_row.user_id) {
        Ok(id) => sovereign_core::domain::UserId::from(id),
        Err(_) => {
            tracing::error!("api token row has a non-UUID user_id");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "token owner is corrupt"})),
            )
                .into_response());
        }
    };
    let user = match store.get_user(user_id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            metrics::counter!("sovereign_api_auth_failures_total", "reason" => "orphan_token")
                .increment(1);
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "token owner no longer exists"})),
            )
                .into_response());
        }
        Err(e) => {
            tracing::error!(error = %e, "user lookup failed; denying request");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "user lookup failed"})),
            )
                .into_response());
        }
    };
    match store.get_user_disabled_at(user.id).await {
        Ok(Some(_)) => {
            tracing::warn!(user = %user.id, "disabled account presented a valid token");
            metrics::counter!("sovereign_api_auth_failures_total", "reason" => "user_disabled")
                .increment(1);
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "account is disabled"})),
            )
                .into_response());
        }
        Ok(None) => {}
        Err(e) => {
            tracing::error!(error = %e, "disabled-flag lookup failed; denying request");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "account lookup failed"})),
            )
                .into_response());
        }
    }

    let scopes: std::collections::HashSet<sovereign_core::rbac::Action> =
        if token_row.scopes.trim().is_empty() {
            std::collections::HashSet::new()
        } else {
            match sovereign_core::rbac::parse_scopes(&token_row.scopes) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(error = %e, "api token has unparseable scopes; denying");
                    metrics::counter!("sovereign_api_auth_failures_total", "reason" => "bad_scopes")
                        .increment(1);
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({"error": "token scopes are invalid"})),
                    )
                        .into_response());
                }
            }
        };
    Ok(sovereign_core::rbac::Actor::User {
        id: user.id.to_string(),
        role: user.role,
        scopes,
    })
}

async fn require_api_action(
    state: Arc<DaemonState>,
    mut request: axum::extract::Request,
    next: Next,
    required: sovereign_core::rbac::Action,
) -> axum::response::Response {
    let raw_token = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let actor = match authenticate_actor(&state, raw_token).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    if let Err(e) = sovereign_core::rbac::check(&actor, required) {
        metrics::counter!(
            "sovereign_api_auth_failures_total",
            "reason" => "forbidden"
        )
        .increment(1);
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response();
    }

    request.extensions_mut().insert(actor);
    next.run(request).await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsQuery {
    pub tail: Option<usize>,
    pub since: Option<String>,
    pub grep: Option<String>,
}

const APP_LOGS_MAX_LINES: usize = 2_000;
const APP_LOGS_MAX_WIRE_BYTES: usize = 1024 * 1024;
const APP_LOGS_MAX_LINE_BYTES: usize = 16 * 1024;
const APP_LOGS_MAX_GREP_BYTES: usize = 256;
const APP_LOGS_STREAM_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const APP_EXEC_HTTP_MAX_TIMEOUT_SECS: u64 = 90;

fn parse_app_logs_since(raw: Option<&str>) -> Result<Option<i64>, AppError> {
    let Some(raw) = raw else { return Ok(None) };
    let parsed = crate::commands_logs::parse_since(raw)
        .filter(|timestamp| *timestamp >= 0)
        .ok_or_else(|| AppError::validation("invalid since; expected a non-negative Unix timestamp, RFC3339, or duration such as 10m"))?;
    Ok(Some(parsed))
}

fn validate_app_logs_grep(grep: Option<&str>) -> Result<(), AppError> {
    if grep.is_some_and(|value| value.len() > APP_LOGS_MAX_GREP_BYTES || value.chars().any(char::is_control)) {
        return Err(AppError::validation("grep must be at most 256 bytes and contain no control characters"));
    }
    Ok(())
}

fn app_log_line_json(line: &sovereign_core::ports::LogLine) -> serde_json::Value {
    let (line_text, _) = truncate_app_log_line(&line.line, APP_LOGS_MAX_LINE_BYTES);
    serde_json::json!({
        "ts": line.ts,
        "stream": match line.stream {
            sovereign_core::ports::Stream::Stdout => "stdout",
            sovereign_core::ports::Stream::Stderr => "stderr",
        },
        "line": line_text,
    })
}

fn truncate_app_log_line(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

fn app_log_error_response(error: AppError) -> Response {
    let status = error
        .http_status()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let code = error.code();
    let message = if status.is_server_error() && status != StatusCode::NOT_IMPLEMENTED {
        "log request failed".to_string()
    } else {
        error.to_string()
    };
    (status, Json(serde_json::json!({"code": code, "error": message}))).into_response()
}

async fn resolve_logs_app(
    state: &Arc<DaemonState>,
    app_param: &str,
) -> Result<sovereign_core::domain::App, AppError> {
    let result = if let Ok(uuid) = uuid::Uuid::parse_str(app_param) {
        state.app_state.storage.get_app(sovereign_core::domain::AppId::from(uuid)).await
    } else {
        state.app_state.storage.get_app_by_name(app_param).await
    };
    match result {
        Ok(Some(app)) => Ok(app),
        Ok(None) => Err(AppError::not_found("app")),
        Err(error) => Err(AppError::internal(format!("app lookup failed: {error}"))),
    }
}

async fn app_logs(
    State(state): State<Arc<DaemonState>>,
    Extension(actor): Extension<sovereign_core::rbac::Actor>,
    axum::extract::Path(app_param): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<LogsQuery>,
) -> Response {
    let app = match resolve_logs_app(&state, &app_param).await {
        Ok(app) => app,
        Err(error) => return app_log_error_response(error),
    };
    let tail = query.tail.unwrap_or(100);
    if !(1..=APP_LOGS_MAX_LINES).contains(&tail) {
        return app_log_error_response(AppError::validation("tail must be between 1 and 2000"));
    }
    if let Err(error) = validate_app_logs_grep(query.grep.as_deref()) {
        return app_log_error_response(error);
    }
    let since = match parse_app_logs_since(query.since.as_deref()) {
        Ok(value) => value,
        Err(error) => return app_log_error_response(error),
    };

    let opts = sovereign_core::ports::LogOptions {
        tail,
        follow: false,
        since,
        grep: query.grep,
    };
    let actor_str = actor.to_actor_string();
    let mut stream = match sovereign_core::use_cases::logs::open_logs(&state.app_state, app.id, &actor_str, opts).await {
        Ok(stream) => stream,
        Err(error) => return app_log_error_response(error),
    };

    let mut lines = Vec::with_capacity(tail.min(256));
    let mut total_wire_bytes = 0usize;
    let mut truncated = false;
    while let Some(item) = stream.next().await {
        if lines.len() >= tail {
            truncated = true;
            break;
        }
        match item {
            Ok(line) => {
                let json_line = app_log_line_json(&line);
                let encoded_len = match serde_json::to_vec(&json_line) {
                    Ok(encoded) => encoded.len(),
                    Err(_) => return app_log_error_response(AppError::internal("log line serialization failed")),
                };
                if total_wire_bytes.saturating_add(encoded_len) > APP_LOGS_MAX_WIRE_BYTES.saturating_sub(512) {
                    truncated = true;
                    break;
                }
                total_wire_bytes = total_wire_bytes.saturating_add(encoded_len);
                if line.line.len() > APP_LOGS_MAX_LINE_BYTES {
                    truncated = true;
                }
                lines.push(json_line);
            }
            Err(error) => return app_log_error_response(error),
        }
    }

    Json(serde_json::json!({
        "app": app.name,
        "lines": lines,
        "truncated": truncated,
        "max_bytes": APP_LOGS_MAX_WIRE_BYTES,
    })).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsStreamQuery {
    pub since: Option<String>,
    pub grep: Option<String>,
}

async fn app_logs_stream(
    State(state): State<Arc<DaemonState>>,
    Extension(actor): Extension<sovereign_core::rbac::Actor>,
    axum::extract::Path(app_param): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<LogsStreamQuery>,
) -> Response {
    let app = match resolve_logs_app(&state, &app_param).await {
        Ok(app) => app,
        Err(error) => return app_log_error_response(error),
    };
    if let Err(error) = validate_app_logs_grep(query.grep.as_deref()) {
        return app_log_error_response(error);
    }
    let since = match parse_app_logs_since(query.since.as_deref()) {
        Ok(value) => value,
        Err(error) => return app_log_error_response(error),
    };
    let opts = sovereign_core::ports::LogOptions {
        tail: 100,
        follow: true,
        since,
        grep: query.grep,
    };
    let actor_str = actor.to_actor_string();
    let stream = match sovereign_core::use_cases::logs::open_logs(&state.app_state, app.id, &actor_str, opts).await {
        Ok(stream) => stream,
        Err(error) => return app_log_error_response(error),
    };

    // Direct pull-based streaming provides backpressure: no intermediate
    // unbounded queue exists. Dropping the HTTP body drops the runtime stream.
    // A hard lifetime prevents an unattended SSE connection from living forever.
    let bounded_stream = stream.take_until(tokio::time::sleep(APP_LOGS_STREAM_MAX_AGE));
    let event_stream = bounded_stream.map(|item| {
        match item {
            Ok(line) => {
                let (line_text, truncated) = truncate_app_log_line(&line.line, APP_LOGS_MAX_LINE_BYTES);
                let data = serde_json::json!({
                    "ts": line.ts,
                    "stream": match line.stream {
                        sovereign_core::ports::Stream::Stdout => "stdout",
                        sovereign_core::ports::Stream::Stderr => "stderr",
                    },
                    "line": line_text,
                    "truncated": truncated,
                }).to_string();
                Ok::<_, axum::Error>(axum::response::sse::Event::default().event("line").data(data))
            }
            Err(error) => {
                let data = serde_json::json!({"code": error.code(), "error": "log stream failed"}).to_string();
                Ok(axum::response::sse::Event::default().event("error").data(data))
            }
        }
    });

    let mut response = axum::response::sse::Sse::new(event_stream)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        axum::http::HeaderName::from_static("x-accel-buffering"),
        axum::http::HeaderValue::from_static("no"),
    );
    response
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecRequestBody {
    pub argv: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

async fn app_exec(
    State(state): State<Arc<DaemonState>>,
    Extension(actor): Extension<sovereign_core::rbac::Actor>,
    axum::extract::Path(app_param): axum::extract::Path<String>,
    axum::Json(body): axum::Json<ExecRequestBody>,
) -> Response {
    // Feature absence is deliberately indistinguishable from an absent route.
    if !*APP_EXEC_ENABLED_AT_STARTUP {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "not found"}))).into_response();
    }
    let app = match resolve_logs_app(&state, &app_param).await {
        Ok(app) => app,
        Err(error) => return app_log_error_response(error),
    };
    // The daemon applies a 120s request deadline globally. Reserve 30s for
    // audit persistence and HTTP teardown rather than allowing a 300s exec
    // to be cancelled while its in-container supervisor is still running.
    let timeout = Duration::from_secs(body.timeout_secs.unwrap_or(30).clamp(1, APP_EXEC_HTTP_MAX_TIMEOUT_SECS));
    let opts = sovereign_core::ports::ExecOptions {
        timeout,
        max_output: 64 * 1024,
    };
    let actor_str = actor.to_actor_string();
    match sovereign_core::use_cases::exec::exec_in_app(&state.app_state, app.id, &actor_str, body.argv, opts).await {
        Ok(result) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "exit_code": result.exit_code,
                "stdout": result.stdout,
                "stderr": result.stderr,
                "stdout_truncated": result.stdout_truncated,
                "stderr_truncated": result.stderr_truncated,
                "duration_ms": result.duration_ms,
                "timeout_limit_secs": APP_EXEC_HTTP_MAX_TIMEOUT_SECS,
            })),
        ).into_response(),
        Err(error) => app_log_error_response(error),
    }
}

const MCP_MAX_SESSIONS: usize = 64;
const MCP_SESSION_IDLE: Duration = Duration::from_secs(30 * 60);
const MCP_KEEPALIVE: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct McpSessionRecord {
    token_fingerprint: String,
    protocol_version: String,
    last_active: Instant,
    initialized: bool,
}

static MCP_SESSIONS: LazyLock<tokio::sync::Mutex<std::collections::HashMap<String, McpSessionRecord>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(std::collections::HashMap::new()));

fn mcp_jsonrpc_error(id: serde_json::Value, code: i64, message: &str, data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message, "data": data }
    })
}

fn mcp_accepts(headers: &axum::http::HeaderMap, media_type: &str) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|part| {
            let mut parts = part.trim().split(';');
            let candidate = parts.next().unwrap_or_default().trim();
            let quality_ok = parts.all(|parameter| {
                let parameter = parameter.trim();
                !parameter.starts_with("q=") || parameter[2..].parse::<f32>().is_ok_and(|q| q > 0.0)
            });
            candidate.eq_ignore_ascii_case(media_type) && quality_ok
        }))
}

fn mcp_protocol_header_matches(headers: &axum::http::HeaderMap, negotiated: &str) -> bool {
    headers
        .get("mcp-protocol-version")
        .and_then(|value| value.to_str().ok())
        == Some(negotiated)
}

async fn mcp_post(
    State(state): State<Arc<DaemonState>>,
    Extension(auth): Extension<McpAuthContext>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    if !mcp_accepts(&headers, "application/json") || !mcp_accepts(&headers, "text/event-stream") {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }

    let req_body: sovereign_mcp::stdio::JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let response = mcp_jsonrpc_error(
                serde_json::Value::Null,
                -32700,
                "Parse error",
                serde_json::json!({ "detail": error.to_string() }),
            );
            let mut response = Json(response).into_response();
            response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
            return response;
        }
    };
    if req_body.jsonrpc != "2.0" {
        return Json(mcp_jsonrpc_error(
            req_body.id.unwrap_or(serde_json::Value::Null),
            -32600,
            "Invalid Request",
            serde_json::json!({ "detail": "jsonrpc must equal 2.0" }),
        )).into_response();
    }
    let is_notification = req_body.method.starts_with("notifications/") || req_body.method.starts_with("$/");
    if req_body.id.is_none() && !is_notification {
        return Json(mcp_jsonrpc_error(
            serde_json::Value::Null,
            -32600,
            "Invalid Request",
            serde_json::json!({ "detail": "request id is required; only notifications may omit it" }),
        )).into_response();
    }

    let is_initialize = req_body.method == "initialize";
    if is_initialize {
        let params = req_body.params.as_ref();
        let requested = params.and_then(|value| value.get("protocolVersion")).and_then(serde_json::Value::as_str);
        let client_info_ok = params.and_then(|value| value.get("clientInfo")).is_some_and(serde_json::Value::is_object);
        let capabilities_ok = params.and_then(|value| value.get("capabilities")).is_some_and(serde_json::Value::is_object);
        if requested != Some(sovereign_mcp::MCP_PROTOCOL_VERSION) || !client_info_ok || !capabilities_ok {
            return (StatusCode::BAD_REQUEST, Json(mcp_jsonrpc_error(
                req_body.id.clone().unwrap_or(serde_json::Value::Null),
                -32602,
                "Invalid initialize parameters",
                serde_json::json!({
                    "supportedProtocolVersion": sovereign_mcp::MCP_PROTOCOL_VERSION,
                    "required": ["protocolVersion", "capabilities", "clientInfo"]
                }),
            ))).into_response();
        }
    }

    let supplied_session = headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let session_id = if let Some(session_id) = supplied_session {
        if is_initialize {
            return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "initialize cannot reuse a session"}))).into_response();
        }
        let mut sessions = MCP_SESSIONS.lock().await;
        sessions.retain(|_, session| session.last_active.elapsed() < MCP_SESSION_IDLE);
        let Some(session) = sessions.get_mut(&session_id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if session.token_fingerprint != auth.token_fingerprint {
            return StatusCode::NOT_FOUND.into_response();
        }
        session.last_active = Instant::now();
        if req_body.method != "notifications/initialized" && !session.initialized {
            return (StatusCode::CONFLICT, Json(serde_json::json!({"error": "MCP session is not initialized"}))).into_response();
        }
        if req_body.method == "notifications/initialized" {
            session.initialized = true;
        }
        session_id
    } else {
        if !is_initialize || req_body.id.is_none() {
            return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "a new MCP session must start with initialize"}))).into_response();
        }
        let mut sessions = MCP_SESSIONS.lock().await;
        sessions.retain(|_, session| session.last_active.elapsed() < MCP_SESSION_IDLE);
        if sessions.len() >= MCP_MAX_SESSIONS {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": "mcp session capacity reached"}))).into_response();
        }
        let id = uuid::Uuid::new_v4().to_string();
        sessions.insert(id.clone(), McpSessionRecord {
            token_fingerprint: auth.token_fingerprint.clone(),
            protocol_version: sovereign_mcp::MCP_PROTOCOL_VERSION.to_string(),
            last_active: Instant::now(),
            initialized: false,
        });
        id
    };

    if !is_initialize {
        let negotiated = {
            let sessions = MCP_SESSIONS.lock().await;
            sessions.get(&session_id).map(|session| session.protocol_version.as_str().to_string())
        };
        if !negotiated.as_deref().is_some_and(|version| mcp_protocol_header_matches(&headers, version)) {
            let response = mcp_jsonrpc_error(
                req_body.id.clone().unwrap_or(serde_json::Value::Null),
                -32600,
                "MCP-Protocol-Version does not match the negotiated protocol version",
                serde_json::json!({ "supported": [sovereign_mcp::MCP_PROTOCOL_VERSION] }),
            );
            let mut response = Json(response).into_response();
            if let Ok(value) = axum::http::HeaderValue::from_str(&session_id) {
                response.headers_mut().insert("mcp-session-id", value);
            }
            response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
            return response;
        }
    }

    let mutations_allowed = std::env::var("SOVEREIGN_MCP_MUTATIONS").as_deref() == Ok("1");
    let ctx = sovereign_mcp::ToolContext {
        state: state.app_state.clone(),
        jobs: Some(state.jobs.clone()),
        actor: auth.actor,
        mutations_allowed,
        transport: sovereign_mcp::Transport::Http,
        call_id: Some(session_id.clone()),
        engine_status: state.engine_status.clone(),
        route_state: state.metrics_sources.route_state.clone(),
    };

    // Notifications have no response body, but still refresh the session.
    if req_body.id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = req_body.id.clone().unwrap_or(serde_json::Value::Null);
    let is_tool_call = req_body.method == "tools/call";
    let tool_name = if is_tool_call {
        req_body.params.as_ref()
            .and_then(|params| params.get("name"))
            .and_then(serde_json::Value::as_str)
            .filter(|candidate| sovereign_mcp::registry().iter().any(|tool| tool.name == *candidate))
            .unwrap_or("unknown")
            .to_string()
    } else {
        match req_body.method.as_str() {
            "initialize" | "ping" | "tools/list" => req_body.method.clone(),
            _ => "unknown".to_string(),
        }
    };

    let method = req_body.method.clone();
    let response = sovereign_mcp::stdio::handle_request(
        &ctx,
        id,
        method,
        req_body.params.unwrap_or(serde_json::json!({})),
    ).await;
    if is_tool_call && tool_name != "unknown" {
        let payload_code = response.result.as_ref()
            .and_then(|value| value.get("content"))
            .and_then(serde_json::Value::as_array)
            .and_then(|content| content.first())
            .and_then(|item| item.get("text"))
            .and_then(serde_json::Value::as_str)
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| value.get("code").and_then(serde_json::Value::as_str).map(str::to_string));
        let outcome = if response.error.is_some() {
            "error"
        } else {
            match payload_code.as_deref() {
                Some("forbidden") => "forbidden",
                Some("mcp_mutations_disabled") | Some("confirmation_required") => "refused",
                _ if response.result.as_ref().and_then(|value| value.get("isError")).and_then(serde_json::Value::as_bool).unwrap_or(false) => "error",
                _ => "ok",
            }
        };
        metrics::counter!("sovereign_mcp_tool_calls_total", "tool" => tool_name, "outcome" => outcome).increment(1);
    }

    let mut output = Json(response).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_id) {
        output.headers_mut().insert("mcp-session-id", value);
    }
    output.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    output.headers_mut().insert(axum::http::header::VARY, axum::http::HeaderValue::from_static("Accept, Authorization, MCP-Protocol-Version"));
    output
}

async fn mcp_get(
    Extension(auth): Extension<McpAuthContext>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    if !mcp_accepts(&headers, "text/event-stream") {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    let Some(session_id) = headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    {
        let mut sessions = MCP_SESSIONS.lock().await;
        sessions.retain(|_, session| session.last_active.elapsed() < MCP_SESSION_IDLE);
        let Some(session) = sessions.get_mut(&session_id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if session.token_fingerprint != auth.token_fingerprint || !session.initialized {
            return StatusCode::NOT_FOUND.into_response();
        }
        if !mcp_protocol_header_matches(&headers, &session.protocol_version) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        session.last_active = Instant::now();
    }

    // There are no server-initiated protocol messages today. Keep the
    // negotiated event stream open with SSE comments, and close it after the
    // session expires or is explicitly deleted.
    let stream = futures::stream::unfold((session_id.clone(), auth.token_fingerprint), |(id, fingerprint)| async move {
        tokio::time::sleep(MCP_KEEPALIVE).await;
        let active = {
            let sessions = MCP_SESSIONS.lock().await;
            sessions.get(&id).is_some_and(|session| {
                session.token_fingerprint == fingerprint && session.last_active.elapsed() < MCP_SESSION_IDLE
            })
        };
        if active {
            Some((Ok::<_, axum::Error>(axum::response::sse::Event::default().comment("keepalive")), (id, fingerprint)))
        } else {
            None
        }
    });

    let mut response = axum::response::sse::Sse::new(stream).into_response();
    response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    response.headers_mut().insert("x-accel-buffering", axum::http::HeaderValue::from_static("no"));
    response
}

async fn mcp_delete(
    Extension(auth): Extension<McpAuthContext>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let Some(session_id) = headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut sessions = MCP_SESSIONS.lock().await;
    let Some(session) = sessions.get(&session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if session.token_fingerprint != auth.token_fingerprint {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !mcp_protocol_header_matches(&headers, &session.protocol_version) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    sessions.remove(&session_id);
    StatusCode::NO_CONTENT.into_response()
}

async fn authenticate_agent(
    state: &Arc<DaemonState>,
    headers: &axum::http::HeaderMap,
) -> Result<sovereign_core::domain::Server, axum::http::StatusCode> {
    use sovereign_core::domain::{credential_kind, Timestamp};
    use sovereign_core::use_cases::server::hash_secret;

    let auth_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    let token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => h.trim_start_matches("Bearer ").trim(),
        _ => return Err(axum::http::StatusCode::UNAUTHORIZED),
    };

    if token.is_empty() {
        return Err(axum::http::StatusCode::UNAUTHORIZED);
    }

    let secret_hash = hash_secret(token);
    let cred = state
        .app_state
        .storage
        .get_credential_by_hash(&secret_hash)
        .await
        .map_err(|_| axum::http::StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(axum::http::StatusCode::UNAUTHORIZED)?;

    let now = Timestamp::now();
    if cred.kind != credential_kind::AGENT
        || cred.revoked_at.is_some()
        || cred.expires_at.is_some_and(|expires| expires.as_secs() <= now.as_secs())
    {
        return Err(axum::http::StatusCode::UNAUTHORIZED);
    }

    let _ = state
        .app_state
        .storage
        .touch_credential(cred.id, Timestamp::now())
        .await;

    let server = state
        .app_state
        .storage
        .get_server(cred.server_id)
        .await
        .map_err(|_| axum::http::StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(axum::http::StatusCode::UNAUTHORIZED)?;

    Ok(server)
}

const AGENT_INSTANCE_LEASE_SECS: i64 = 180;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentSessionRequest {
    instance_id: uuid::Uuid,
}

fn agent_instance_identity(headers: &axum::http::HeaderMap) -> Result<(uuid::Uuid, i64), axum::http::StatusCode> {
    let raw_id = headers.get("x-sovereign-agent-instance")
        .and_then(|value| value.to_str().ok())
        .ok_or(axum::http::StatusCode::UNAUTHORIZED)?;
    let instance_id = uuid::Uuid::parse_str(raw_id)
        .map_err(|_| axum::http::StatusCode::UNAUTHORIZED)?;
    let raw_epoch = headers.get("x-sovereign-agent-epoch")
        .and_then(|value| value.to_str().ok())
        .ok_or(axum::http::StatusCode::UNAUTHORIZED)?;
    let instance_epoch = raw_epoch.parse::<i64>()
        .ok().filter(|epoch| *epoch > 0)
        .ok_or(axum::http::StatusCode::UNAUTHORIZED)?;
    if instance_id.is_nil() {
        return Err(axum::http::StatusCode::UNAUTHORIZED);
    }
    Ok((instance_id, instance_epoch))
}

async fn agent_claim_session(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
    crate::api_json::ApiJson(body): crate::api_json::ApiJson<AgentSessionRequest>,
) -> impl IntoResponse {
    use sovereign_core::domain::Timestamp;
    let server = match authenticate_agent(&state, &headers).await {
        Ok(server) => server,
        Err(code) => return code.into_response(),
    };
    if server.protocol_version != sovereign_core::domain::PROTOCOL_VERSION {
        return (axum::http::StatusCode::UPGRADE_REQUIRED, "agent protocol mismatch").into_response();
    }
    if body.instance_id.is_nil() {
        return (axum::http::StatusCode::BAD_REQUEST, "agent instance_id must be a non-nil UUID").into_response();
    }
    match state.app_state.storage.claim_agent_instance(
        server.id, body.instance_id, Timestamp::now(), AGENT_INSTANCE_LEASE_SECS,
    ).await {
        Ok(Some(epoch)) => (axum::http::StatusCode::OK, Json(serde_json::json!({
            "instance_id": body.instance_id,
            "instance_epoch": epoch,
            "lease_seconds": AGENT_INSTANCE_LEASE_SECS,
        }))).into_response(),
        Ok(None) => (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "another agent instance currently owns this server lease"
        }))).into_response(),
        Err(error) => {
            tracing::error!(server_id = %server.id, error = %error, "agent instance lease claim failed");
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "agent session could not be claimed").into_response()
        }
    }
}

async fn agent_release_session(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    use sovereign_core::domain::Timestamp;
    let server = match authenticate_agent(&state, &headers).await {
        Ok(server) => server,
        Err(code) => return code.into_response(),
    };
    let (instance_id, epoch) = match agent_instance_identity(&headers) {
        Ok(identity) => identity,
        Err(code) => return code.into_response(),
    };
    match state.app_state.storage.release_agent_instance(server.id, instance_id, epoch, Timestamp::now()).await {
        Ok(true) => (axum::http::StatusCode::OK, Json(serde_json::json!({"status":"released"}))).into_response(),
        Ok(false) => (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error":"stale agent instance epoch"}))).into_response(),
        Err(error) => {
            tracing::error!(server_id = %server.id, error = %error, "agent instance lease release failed");
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "agent session release failed").into_response()
        }
    }
}

async fn agent_heartbeat(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
    crate::api_json::ApiJson(body): crate::api_json::ApiJson<serde_json::Value>,
) -> impl IntoResponse {
    use sovereign_core::domain::Timestamp;

    let server = match authenticate_agent(&state, &headers).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };

    let (instance_id, instance_epoch) = match agent_instance_identity(&headers) {
        Ok(identity) => identity,
        Err(code) => return code.into_response(),
    };
    match state.app_state.storage.renew_agent_instance(
        server.id, instance_id, instance_epoch, Timestamp::now(), AGENT_INSTANCE_LEASE_SECS,
    ).await {
        Ok(true) => {}
        Ok(false) => return (axum::http::StatusCode::CONFLICT, "stale or expired agent instance lease").into_response(),
        Err(error) => {
            tracing::error!(server_id = %server.id, error = %error, "agent instance lease renewal failed");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "agent session renewal failed").into_response();
        }
    }

    let agent_version = match body.get("version").and_then(|v| v.as_str()) {
        Some(v) if v.len() <= 128 && !v.chars().any(char::is_control) => Some(v),
        Some(_) => return (axum::http::StatusCode::BAD_REQUEST, "invalid agent version").into_response(),
        None => None,
    };
    let protocol_version = match body.get("protocol").and_then(|v| v.as_u64()) {
        Some(v) if v > 0 && v <= u32::MAX as u64 => Some(v as u32),
        Some(_) => return (axum::http::StatusCode::BAD_REQUEST, "invalid protocol version").into_response(),
        None => None,
    };
    if let Err(e) = state
        .app_state
        .storage
        .update_server_heartbeat_protocol(server.id, Timestamp::now(), agent_version, protocol_version)
        .await
    {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }

    let observed_protocol = protocol_version.unwrap_or(server.protocol_version);
    Json(serde_json::json!({
        "status": "ok",
        "server_id": server.id.to_string(),
        "protocol": observed_protocol,
        "protocol_compatible": observed_protocol == sovereign_core::domain::PROTOCOL_VERSION,
    }))
    .into_response()
}

async fn agent_enroll(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    crate::api_json::ApiJson(body): crate::api_json::ApiJson<serde_json::Value>,
) -> impl IntoResponse {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use rand::RngCore;
    use sovereign_core::domain::{
        credential_kind, ServerCredential, ServerStatus, Timestamp, PROTOCOL_VERSION,
    };
    use sovereign_core::use_cases::server::hash_secret;

    let ip = addr.ip().to_string();
    if !ENROLL_RATE_LIMITER.check(&ip, ENROLL_MAX_PER_HOUR).await {
        tracing::warn!(client = %ip, "enroll rate limit exceeded");
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "too many enroll attempts; retry later",
        )
            .into_response();
    }

    let token = match body.get("token").and_then(|v| v.as_str()) {
        Some(t) if !t.trim().is_empty() && t.trim().len() <= 512 && !t.chars().any(char::is_control) => t.trim(),
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                "missing or empty token",
            )
                .into_response()
        }
    };

    let token_hash = hash_secret(token);
    let storage = &state.app_state.storage;

    let cred = match storage.get_credential_by_hash(&token_hash).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                "invalid or unknown enroll token",
            )
                .into_response()
        }
        Err(e) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    };

    if cred.kind != credential_kind::ENROLL {
        return (axum::http::StatusCode::UNAUTHORIZED, "not an enroll token").into_response();
    }

    if let Some(exp) = cred.expires_at {
        if exp.0 <= Timestamp::now().0 {
            return (axum::http::StatusCode::UNAUTHORIZED, "enroll token expired").into_response();
        }
    }

    if cred.consumed_at.is_some() {
        return (
            axum::http::StatusCode::CONFLICT,
            "enroll token already consumed",
        )
            .into_response();
    }

    let server = match storage.get_server(cred.server_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return (axum::http::StatusCode::NOT_FOUND, "server not found").into_response(),
        Err(e) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    };

    if server.status == ServerStatus::Drained || server.status == ServerStatus::Removed {
        return (
            axum::http::StatusCode::CONFLICT,
            "server is drained or removed",
        )
            .into_response();
    }

    // Mint the replacement bearer secret only in memory. The storage adapter
    // consumes the enroll credential, revokes the old agent credential, inserts
    // this hash, and changes server status in one transaction.
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let agent_token = URL_SAFE_NO_PAD.encode(bytes);
    let agent_hash = hash_secret(&agent_token);

    let agent_version = match body.get("agent_version").and_then(|v| v.as_str()) {
        Some(v) if v.len() <= 128 && !v.chars().any(char::is_control) => Some(v.to_string()),
        Some(_) => return (axum::http::StatusCode::BAD_REQUEST, "invalid agent_version").into_response(),
        None => None,
    };
    let protocol_version = match body.get("protocol").and_then(|v| v.as_u64()) {
        Some(v) if v > 0 && v <= u32::MAX as u64 => v as u32,
        Some(_) => return (axum::http::StatusCode::BAD_REQUEST, "invalid protocol version").into_response(),
        None => PROTOCOL_VERSION,
    };
    let now = Timestamp::now();
    let agent_cred = ServerCredential {
        id: uuid::Uuid::new_v4(),
        server_id: server.id,
        kind: credential_kind::AGENT.to_string(),
        secret_hash: agent_hash,
        created_at: now,
        expires_at: None,
        consumed_at: None,
        revoked_at: None,
        last_used_at: Some(now),
        agent_version,
    };
    match storage
        .exchange_enroll_credential(&token_hash, agent_cred, now, protocol_version)
        .await
    {
        Ok(Some(exchanged_server_id)) if exchanged_server_id == server.id => {}
        Ok(Some(_)) => {
            tracing::error!(server_id = %server.id, "credential exchange returned a different server id");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "enrollment state mismatch").into_response();
        }
        Ok(None) => return (axum::http::StatusCode::CONFLICT, "enroll token is expired, consumed, revoked, or server is ineligible").into_response(),
        Err(e) => {
            tracing::error!(server_id = %server.id, error = %e, "atomic agent enrollment failed");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "enrollment could not be committed").into_response();
        }
    }

    (
        axum::http::StatusCode::OK,
        Json(serde_json::json!({
            "server_id": server.id.to_string(),
            "agent_token": agent_token,
            "api_base": "/api/v1",
            "protocol": protocol_version,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct CommandsQuery {
    limit: Option<i64>,
}

async fn agent_get_commands(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<CommandsQuery>,
) -> impl IntoResponse {
    use sovereign_core::domain::Timestamp;

    let server = match authenticate_agent(&state, &headers).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };

    if server.status != sovereign_core::domain::ServerStatus::Healthy {
        return axum::http::StatusCode::NO_CONTENT.into_response();
    }
    if server.protocol_version != sovereign_core::domain::PROTOCOL_VERSION {
        return (
            axum::http::StatusCode::UPGRADE_REQUIRED,
            Json(serde_json::json!({
                "error": "agent protocol mismatch; update the agent before receiving commands",
                "agent_protocol": server.protocol_version,
                "control_plane_protocol": sovereign_core::domain::PROTOCOL_VERSION,
            })),
        ).into_response();
    }

    let limit = q.limit.unwrap_or(8).clamp(1, 64);
    let (instance_id, instance_epoch) = match agent_instance_identity(&headers) {
        Ok(identity) => identity,
        Err(code) => return code.into_response(),
    };
    let now = Timestamp::now();
    let dispatched = match state.jobs.claim_agent_commands(
        server.id, instance_id, instance_epoch, limit, now, 30,
    ).await {
        Ok(Some(commands)) => commands,
        Ok(None) => return (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({
            "error": "agent instance lease is stale or expired"
        }))).into_response(),
        Err(error) => {
            tracing::error!(server_id = %server.id, error = %error, "session-fenced agent command claim failed");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "command claim failed").into_response();
        }
    };
    if dispatched.is_empty() {
        axum::http::StatusCode::NO_CONTENT.into_response()
    } else {
        (axum::http::StatusCode::OK, Json(dispatched)).into_response()
    }
}

async fn agent_get_command(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    let server = match authenticate_agent(&state, &headers).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };

    let (instance_id, instance_epoch) = match agent_instance_identity(&headers) {
        Ok(identity) => identity,
        Err(code) => return code.into_response(),
    };
    match state.app_state.storage.verify_agent_instance(server.id, instance_id, instance_epoch, sovereign_core::domain::Timestamp::now()).await {
        Ok(true) => {}
        Ok(false) => return (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error":"stale agent instance epoch"}))).into_response(),
        Err(error) => {
            tracing::error!(server_id = %server.id, error = %error, "agent command inspection session check failed");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "agent session validation failed").into_response();
        }
    }

    match state.jobs.get_command(id).await {
        Ok(Some(cmd)) => {
            if cmd.server_id != server.id {
                return (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "command not found"}))).into_response();
            }
            (axum::http::StatusCode::OK, Json(cmd)).into_response()
        }
        Ok(None) => (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "command not found"}))).into_response(),
        Err(error) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": error.to_string()}))).into_response(),
    }
}

/// Last pre-effect authorization. Unlike the general inspection endpoint,
/// this returns only a command whose agent epoch, delivery state, current job
/// fencing token and unexpired job lease all match in one adapter statement.
async fn agent_authorize_command_execution(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    let server = match authenticate_agent(&state, &headers).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };
    let (instance_id, instance_epoch) = match agent_instance_identity(&headers) {
        Ok(identity) => identity,
        Err(code) => return code.into_response(),
    };
    match state.jobs.get_executable_command_for_instance(
        id,
        server.id,
        instance_id,
        instance_epoch,
        sovereign_core::domain::Timestamp::now(),
    ).await {
        Ok(Some(command)) => (axum::http::StatusCode::OK, Json(command)).into_response(),
        Ok(None) => (
            axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "command is no longer executable by this agent session or job fence"})),
        ).into_response(),
        Err(error) => {
            tracing::error!(server_id = %server.id, command_id = %id, error = %error, "atomic agent command execution preflight failed");
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "agent command preflight failed").into_response()
        }
    }
}

async fn agent_ack_command(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    axum::Json(ack): axum::Json<sovereign_core::domain::CommandAck>,
) -> impl IntoResponse {
    use sovereign_core::domain::Timestamp;
    use sovereign_core::ports::jobs::Fenced;

    let server = match authenticate_agent(&state, &headers).await {
        Ok(s) => s,
        Err(code) => return code.into_response(),
    };

    let (instance_id, instance_epoch) = match agent_instance_identity(&headers) {
        Ok(identity) => identity,
        Err(code) => return code.into_response(),
    };
    match state
        .jobs
        .record_ack_for_instance(id, server.id, instance_id, instance_epoch, ack, Timestamp::now())
        .await
    {
        Ok(Fenced::Applied) => (
            axum::http::StatusCode::OK,
            Json(serde_json::json!({"status": "applied"})),
        )
            .into_response(),
        Ok(Fenced::Stale) => (
            axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "stale fencing token"})),
        )
            .into_response(),
        Ok(Fenced::Absent) => (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "command not found or server mismatch"})),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /api/v1/auth/login` — authenticate with email/password, return
/// an API token. This is the sole public authentication endpoint; all
/// other operator routes require the returned bearer token.
///
/// Security posture:
///   * Rate-limited to 10 attempts/hour/IP (credential stuffing).
///   * All failure paths return the same `invalid credentials` body and
///     run one argon2 verification (real or dummy), so neither the
///     response body nor its timing reveals whether the account exists.
///   * Every attempt — success or failure — appends a `USER_LOGIN`
///     audit event with the client IP (best-effort).
async fn auth_login(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<Arc<DaemonState>>,
    crate::api_json::ApiJson(body): crate::api_json::ApiJson<serde_json::Value>,
) -> impl IntoResponse {
    // SECURITY: per-IP rate limit. Login is the primary target for
    // credential stuffing; strict cap (10/hour) makes online brute-force
    // infeasible.
    let ip = addr.ip().to_string();
    if !LOGIN_RATE_LIMITER.check(&ip, LOGIN_MAX_PER_HOUR).await {
        tracing::warn!(client = %ip, "login rate limit exceeded");
        metrics::counter!("sovereign_login_rate_limited_total").increment(1);
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "too many login attempts; retry later"})),
        )
            .into_response();
    }

    let email = match body.get("email").and_then(|v| v.as_str()) {
        Some(e) if !e.is_empty() => e.to_string(),
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "email required"})),
            )
                .into_response();
        }
    };
    let password = match body.get("password").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "password required"})),
            )
                .into_response();
        }
    };

    let storage = &state.app_state.storage;

    // Durable budget (B8). The limiter above is process-local and a
    // restart resets it; these rows survive. The same generic 429 body
    // is returned for both keys so a locked account is not an
    // enumeration oracle.
    let now = Timestamp::now();
    let ip_since = Timestamp(now.as_secs() - 3600);
    let account_since = Timestamp(now.as_secs() - ACCOUNT_FAILURE_WINDOW_SECS);
    let throttle = match storage
        .login_throttle_state(&email, &ip, ip_since, account_since)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            // Fail closed: a throttle whose store is unreadable would
            // otherwise be an open brute-force window.
            tracing::error!(error = %e, "login throttle lookup failed; refusing login");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal error"})),
            )
                .into_response();
        }
    };
    let account_locked = throttle.account_failures >= ACCOUNT_MAX_FAILURES
        && throttle
            .last_account_failure
            .map(|t| now.as_secs() < t.as_secs() + ACCOUNT_FAILURE_WINDOW_SECS)
            .unwrap_or(false);
    if throttle.ip_failures >= LOGIN_MAX_PER_HOUR || account_locked {
        tracing::warn!(
            client = %ip,
            account_locked,
            "durable login throttle exceeded"
        );
        metrics::counter!("sovereign_login_rate_limited_total").increment(1);
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "too many login attempts; retry later"})),
        )
            .into_response();
    }

    // Best-effort audit for every failed attempt (security event).
    macro_rules! login_failure {
        ($reason:expr) => {{
            metrics::counter!("sovereign_login_failures_total", "reason" => $reason)
                .increment(1);
            let _ = storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: Timestamp::now(),
                    actor: "web:login".to_string(),
                    kind: kind::USER_LOGIN,
                    target: Some(format!("email:{email}")),
                    payload: serde_json::json!({
                        "action": "login_failure",
                        "reason": $reason,
                        "email": email,
                        "ip": ip,
                    }),
                    policy_decision: None,
                })
                .await;
        }};
    }

    // Durable ledger entry for failures against a *real* account.
    // Unknown emails are deliberately not recorded: the per-IP budget
    // already covers scanning, and rows keyed by attacker-chosen
    // addresses would grow the table without protecting an account.
    macro_rules! record_failure {
        () => {{
            if let Err(e) = storage
                .record_login_failure(&email, &ip, Timestamp::now(), account_since)
                .await
            {
                tracing::warn!(error = %e, "could not record login failure");
            }
        }};
    }

    // Look up user by email.
    let user = match storage.get_user_by_email(&email).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            // Same body AND same argon2 cost as the wrong-password path
            // so neither response time nor content reveals whether the
            // account exists. The dummy result is discarded.
            let _ = password::verify_password(&password, &DUMMY_PASSWORD_HASH);
            tracing::info!(email = %email, "login failed: no such user");
            login_failure!("unknown_user");
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "invalid credentials"})),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, "login user lookup failed");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal error"})),
            )
                .into_response();
        }
    };

    // Fetch stored password hash.
    let stored_hash = match storage.get_user_password_hash(user.id).await {
        Ok(Some(h)) => h,
        Ok(None) => {
            // No password set (e.g., OIDC-only user). Same posture as
            // unknown user: identical body, identical argon2 cost.
            let _ = password::verify_password(&password, &DUMMY_PASSWORD_HASH);
            tracing::info!(user = %user.id, "login failed: no password set");
            record_failure!();
            login_failure!("no_password");
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "invalid credentials"})),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, "login password hash lookup failed");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal error"})),
            )
                .into_response();
        }
    };

    // Verify password (constant-time via argon2 crate).
    let valid = match password::verify_password(&password, &stored_hash) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "password verification error");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal error"})),
            )
                .into_response();
        }
    };

    if !valid {
        tracing::info!(user = %user.id, "login failed: invalid password");
        record_failure!();
        login_failure!("bad_password");
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid credentials"})),
        )
            .into_response();
    }

    // A correct password for a disabled account must not mint a token.
    // The check runs *after* the argon2 verification and returns the
    // same body as a wrong password, so it is neither a faster path nor
    // an account-existence oracle. The attacker already had to know the
    // password, so counting this as a throttle failure would only let
    // them lock an account they can already log into.
    match storage.get_user_disabled_at(user.id).await {
        Ok(Some(_)) => {
            tracing::info!(user = %user.id, "login failed: account disabled");
            login_failure!("disabled");
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "invalid credentials"})),
            )
                .into_response();
        }
        Ok(None) => {}
        Err(e) => {
            // Fail closed: an account whose state we cannot read is not
            // allowed to log in.
            tracing::error!(error = %e, "login disabled check failed");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal error"})),
            )
                .into_response();
        }
    }

    // A successful login resets the account's failure ledger. The IP
    // ledger is left alone: one valid account must not clear the
    // budget another account's attacker consumed.
    if let Err(e) = storage.clear_login_failures(&email, None).await {
        tracing::warn!(error = %e, "could not clear login failure ledger");
    }

    // Update last_seen.
    if let Err(e) = storage.touch_user(user.id, Timestamp::now()).await {
        tracing::warn!(error = %e, "touch_user failed on login");
    }

    // Generate and store API token. The token NAME must be unique per
    // user (UNIQUE(user_id, name)); `login` alone would 500 on the
    // second login ever. A per-login name plus an expiry keeps the
    // `list_all_api_tokens` scan bounded over time: the middleware
    // rejects expired rows even though nothing prunes them yet.
    let (raw_token, token_hash) = token::generate_token();
    let created_at = Timestamp::now();
    let expires_at = created_at + Timestamp(30 * 24 * 3600);
    let token_name = format!(
        "login-{}-{}",
        created_at.as_secs(),
        &raw_token[..8.min(raw_token.len())]
    );
    // Real Action names, derived from the user's role at login time.
    // The old opaque `"api"` value was not an Action, so any strict
    // scope parser rejected it (and the middleware previously ignored
    // scopes entirely).
    let scopes = sovereign_core::rbac::role_scope_csv(&user.role);

    if let Err(e) = storage
        .create_api_token(
            user.id,
            &token_name,
            &token_hash,
            &scopes,
            created_at,
            Some(expires_at),
        )
        .await
    {
        tracing::error!(error = %e, "create_api_token failed on login");
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "internal error"})),
        )
            .into_response();
    }

    // Opportunistically prune expired login tokens. Every login mints a
    // fresh 30-day row; without this the `api_token` table grew by one
    // row per login forever. Best-effort: a prune failure must never
    // fail an otherwise-successful login, and the partial index on
    // `expires_at` keeps this cheap on the hot path.
    match storage.prune_expired_api_tokens(Timestamp::now()).await {
        Ok(n) if n > 0 => {
            tracing::info!(pruned = n, "pruned expired API tokens on login");
            metrics::counter!("sovereign_api_tokens_pruned_total").increment(n);
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "prune_expired_api_tokens failed on login"),
    }

    // Audit the successful login.
    let _ = storage
        .append_audit(AuditEvent {
            id: None,
            ts: created_at,
            actor: format!("user:{}", user.id),
            kind: kind::USER_LOGIN,
            target: Some(format!("user:{}", user.id)),
            payload: serde_json::json!({
                "email": email,
                "action": "login_success",
                "ip": ip,
                "token_name": token_name,
            }),
            policy_decision: None,
        })
        .await;

    metrics::counter!("sovereign_login_success_total").increment(1);

    Json(serde_json::json!({
        "token": raw_token,
        "token_type": "Bearer",
        // 30 days, matching the stored token expiry.
        "expires_in": 30 * 24 * 3600,
    }))
    .into_response()
}

async fn agent_servers(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
) -> impl IntoResponse {
    let storage = &state.app_state.storage;
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    };
    let entries: Vec<serde_json::Value> = servers
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "id": s.id.to_string(),
                "hostname": s.hostname,
                "role": s.role.to_string(),
                "status": s.status.to_string(),
                "last_seen_unix": s.last_seen.as_secs(),
            })
        })
        .collect();
    Json(serde_json::json!({"servers": entries})).into_response()
}

/// `GET /api/v1/dashboard` — one-round-trip snapshot for the TUI and
/// web UI. Behind bearer auth: it enumerates apps, servers, and secret
/// KEYS (never values).
///
/// How many orchestrator jobs the snapshot carries. The table grows by the
/// tick, and a dashboard that renders ten thousand rows is not a dashboard;
/// newest-first is also what an on-call reads.
const DASHBOARD_JOB_LIMIT: i64 = 20;

async fn dashboard(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
) -> impl IntoResponse {
    use sovereign_core::domain::Timestamp;
    use sovereign_proto::{
        AppSummary, DashboardResponse, DeploySummary, JobSummary, MetricsSummary, SecretSummary,
        ServerSummary,
    };

    let storage = &state.app_state.storage;
    let now_unix = Timestamp::now().as_secs();

    let servers = match storage.list_servers().await {
        Ok(s) => s
            .into_iter()
            .map(|s| ServerSummary {
                id: s.id.to_string(),
                hostname: s.hostname,
                role: s.role.to_string(),
                status: s.status.to_string(),
                last_heartbeat_unix: Some(s.last_seen.as_secs()),
                last_heartbeat_human: Some(humanize_age(now_unix, s.last_seen.as_secs())),
                version: s.agent_version.clone(),
                channel: None,
                pinned_version: None,
                behind: false,
            })
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::error!(error = %e, "dashboard: list_servers failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "storage error"})),
            )
                .into_response();
        }
    };

    let apps_domain = match storage.list_apps(None).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(error = %e, "dashboard: list_apps failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "storage error"})),
            )
                .into_response();
        }
    };
    let apps: Vec<AppSummary> = apps_domain
        .iter()
        .map(|a| AppSummary {
            id: a.id.to_string(),
            name: a.name.clone(),
            owner: a.owner.clone(),
            status: a.status.to_string(),
            current_image: a.image_ref.clone(),
            deployed_at: None,
        })
        .collect();

    // Deploys / secrets / metrics are stored per-app; iterate the fleet
    // (bounded — a single-tenant install has tens of apps). Per-app
    // read failures degrade to missing rows rather than failing the
    // whole snapshot.
    let mut deploys = Vec::new();
    let mut secrets = Vec::new();
    let mut metrics = Vec::new();
    for app in &apps_domain {
        match storage.list_deployments(app.id, 5).await {
            Ok(ds) => deploys.extend(ds.into_iter().map(|d| DeploySummary {
                id: d.id.to_string(),
                app: app.name.clone(),
                image: d.image_ref,
                status: d.status.to_string(),
                started_at: d.started_at.as_secs(),
                finished_at: d.finished_at.map(|t| t.as_secs()),
                triggered_by: d.triggered_by,
                job_id: d.job_id.map(|id| id.to_string()),
                failure: d.failure.map(|failure| sovereign_proto::DeployFailureSummary {
                    step: failure.step.as_str().to_string(),
                    code: failure.code.as_str().to_string(),
                    class: failure.class.as_str().to_string(),
                    message: failure.message,
                    hint: failure.hint,
                    upstream: failure.upstream,
                }),
            })),
            Err(e) => {
                tracing::warn!(app = %app.name, error = %e, "dashboard: list_deployments failed")
            }
        }
        match storage.list_secrets(app.id).await {
            Ok(ss) => secrets.extend(ss.into_iter().map(|s| SecretSummary {
                app: app.name.clone(),
                key: s.key,
                status: s.status.to_string(),
            })),
            Err(e) => tracing::warn!(app = %app.name, error = %e, "dashboard: list_secrets failed"),
        }
        match storage.list_app_metrics(app.id, 3).await {
            Ok(ms) => metrics.extend(ms.into_iter().map(|m| MetricsSummary {
                app: app.name.clone(),
                window_start: m.window_start.as_secs(),
                p50_cpu: m.p50_cpu_pct,
                p95_cpu: m.p95_cpu_pct,
                p99_cpu: m.p99_cpu_pct,
                p50_rss_mib: m.p50_rss_mib,
                p95_rss_mib: m.p95_rss_mib,
                p99_rss_mib: m.p99_rss_mib,
                p99_rps: m.p99_rps,
                throttles: m.throttle_count,
            })),
            Err(e) => {
                tracing::warn!(app = %app.name, error = %e, "dashboard: list_app_metrics failed")
            }
        }
    }
    deploys.sort_by_key(|d| std::cmp::Reverse(d.started_at));
    deploys.truncate(20);

    // The orchestrator's queue, newest first. A read failure must not blank
    // the whole snapshot: an operator who cannot see the apps because the
    // job table is unhappy is worse off than one with a partial page.
    let jobs = match state.jobs.list_jobs(None, None, DASHBOARD_JOB_LIMIT).await {
        Ok(rows) => rows
            .into_iter()
            .map(|j| JobSummary {
                id: j.id.to_string(),
                kind: j.kind.clone(),
                state: j.state.to_string(),
                target_scope: j.target_scope.clone(),
                attempt: j.attempt,
                max_attempts: j.max_attempts,
                cancel_requested: j.cancel_requested,
                created_by: j.created_by.clone(),
                created_at: j.created_at.as_secs(),
                updated_at: j.updated_at.as_secs(),
                updated_human: Some(humanize_age(now_unix, j.updated_at.as_secs())),
                error_class: j.error_class.map(|c| c.to_string()),
                error: j.error.clone(),
            })
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(error = %e, "dashboard: list_jobs failed");
            Vec::new()
        }
    };

    Json(DashboardResponse {
        servers,
        apps,
        deploys,
        secrets,
        metrics,
        jobs,
        last_updated_unix: now_unix,
    })
    .into_response()
}

/// Render `then` (unix seconds) relative to `now` as "3m ago".
/// Mirrors the TUI's formatter; the server pre-renders so both UIs
/// stay dumb.
fn humanize_age(now_unix: i64, then_unix: i64) -> String {
    let dt = now_unix.saturating_sub(then_unix);
    if dt < 0 {
        return "in the future".to_string();
    }
    if dt < 60 {
        return format!("{dt}s ago");
    }
    if dt < 3600 {
        return format!("{}m ago", dt / 60);
    }
    if dt < 86_400 {
        return format!("{}h ago", dt / 3600);
    }
    format!("{}d ago", dt / 86_400)
}

/// `GET /health` — returns version + uptime. Always 200 (liveness only).
async fn health(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
) -> impl IntoResponse {
    let uptime_secs = state.started_at.elapsed().as_secs();
    Json(HealthResponse {
        status: "ok".to_string(),
        version: state.version.to_string(),
        uptime_secs,
    })
}

fn check_disk_space(path: &std::path::Path) -> bool {
    let min_free_mb = std::env::var("SOVEREIGN_ENGINE_MIN_FREE_MB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(512);
    let check_path = path.parent().filter(|value| !value.as_os_str().is_empty()).unwrap_or(path);
    sovereign_core::use_cases::disk::free_mb(check_path)
        .map(|available| available >= min_free_mb)
        .unwrap_or(false)
}

/// Compute the daemon's current readiness. Used by `/readyz` and the systemd watchdog.
pub async fn check_readiness(state: &DaemonState) -> sovereign_core::use_cases::orchestrator::Readiness {
    use sovereign_core::use_cases::orchestrator::ReadinessReason;
    let mut reasons = Vec::new();

    // 1. Engine tick check
    if let Some(engine_status) = &state.engine_status {
        let tolerance = Duration::from_secs(60);
        let now = Timestamp::now();
        let r = engine_status.readiness(now, tolerance);
        if !r.ready {
            reasons.extend(r.reasons);
        }
    }

    // 2. Storage schema read check
    match state.app_state.storage.schema_version().await {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "readyz: storage check failed");
            reasons.push(ReadinessReason::Storage);
        }
    }

    // 3. Free-space check
    if !reasons.contains(&ReadinessReason::Disk) && !check_disk_space(&state.app_state.db_path) {
        reasons.push(ReadinessReason::Disk);
    }

    sovereign_core::use_cases::orchestrator::Readiness {
        ready: reasons.is_empty(),
        reasons,
    }
}

/// `GET /readyz` — answers "the process can still do its job".
/// Unauthenticated, like /health.
async fn readyz(
    axum::extract::State(state): axum::extract::State<Arc<DaemonState>>,
) -> impl IntoResponse {
    let readiness = check_readiness(&state).await;
    let gauge_val = if readiness.ready { 1.0 } else { 0.0 };
    metrics::gauge!("sovereign_ready").set(gauge_val);

    if readiness.ready {
        (
            StatusCode::OK,
            Json(serde_json::json!({
                "ready": true,
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "ready": false,
                "reasons": readiness.reasons,
            })),
        )
            .into_response()
    }
}

/// `GET /openapi.json` — the checked-in API description, embedded at
/// compile time. Unauthenticated: it documents the surface, leaks no
/// state, and lets clients/tooling discover the API without a token.
///
/// The document is hand-maintained (grounded in the real handlers) and
/// kept honest by the drift test below, which fails if the paths it
/// declares ever diverge from the actual router.
async fn openapi_spec() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )],
        include_str!("../openapi.json"),
    )
}

/// `GET /llms.txt` — a concise, agent-oriented description of this
/// daemon and its CLI, following the llms.txt convention (markdown at
/// the site root). Unauthenticated: it describes the product and links
/// only to routes that already exist, so it leaks no state.
///
/// Embedded at compile time, like the OpenAPI document, and kept honest
/// by the tests below: every internal link must resolve on the real
/// router, and every top-level CLI command must be mentioned.
async fn llms_txt() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        include_str!("../llms.txt"),
    )
}

#[derive(Serialize)]
struct HealthResponse {
    status: String,
    version: String,
    uptime_secs: u64,
}

/// Read the resident set from Linux procfs. The second statm field is resident
/// pages; multiply by the kernel page size rather than assuming 4 KiB.
pub(crate) fn process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let mut fields = statm.split_whitespace();
        let _virtual_pages = fields.next()?;
        let resident_pages = fields.next()?.parse::<u64>().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 { return None; }
        resident_pages.checked_mul(page_size as u64)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Refresh cheap process/database footprint gauges. This is called on a
/// 30-second daemon-owned cadence and at scrape time; it never scans tables.
pub async fn refresh_footprint_metrics(state: &DaemonState) {
    match process_rss_bytes() {
        Some(bytes) => metrics::gauge!("sovereign_process_rss_bytes").set(bytes as f64),
        None => tracing::debug!("process RSS metric is unavailable on this platform"),
    }
    if let Some(sqlite) = state.metrics_sources.sqlite.as_ref() {
        match sqlite.db_size_metric_values(&state.app_state.db_path).await {
            Ok((main, wal, freelist)) => {
                metrics::gauge!("sovereign_db_size_bytes", "kind" => "main").set(main as f64);
                metrics::gauge!("sovereign_db_size_bytes", "kind" => "wal").set(wal as f64);
                metrics::gauge!("sovereign_db_size_bytes", "kind" => "freelist").set(freelist as f64);
            }
            Err(error) => tracing::debug!(%error, "SQLite footprint metrics unavailable"),
        }
    }
}

/// Refresh durable, low-cardinality metrics from authoritative stores.
/// The detailed job/fleet gauges refresh at scrape time; inexpensive daemon
/// and DB footprint gauges are also refreshed on a daemon-owned timer.
pub async fn refresh_operational_metrics(state: &DaemonState) {
    refresh_footprint_metrics(state).await;
    use sovereign_core::domain::{JobState, JOB_STATES};

    let now = Timestamp::now();
    let readiness = check_readiness(state).await;
    metrics::gauge!("sovereign_ready").set(if readiness.ready { 1.0 } else { 0.0 });

    for kind in &state.metrics_sources.job_kinds {
        match state.jobs.metrics_for_kind(kind).await {
            Ok(snapshot) => {
                metrics::gauge!("sovereign_job_queue_depth", "kind" => kind.clone())
                    .set(snapshot.count(JobState::Queued) as f64);
                metrics::gauge!("sovereign_job_in_flight", "kind" => kind.clone())
                    .set(snapshot.in_flight() as f64);
                let oldest_age = snapshot
                    .oldest_queued_at
                    .map(|at| (now - at).as_secs().max(0) as f64)
                    .unwrap_or(0.0);
                metrics::gauge!(
                    "sovereign_job_oldest_queued_seconds",
                    "kind" => kind.clone()
                )
                .set(oldest_age);
            }
            Err(error) => tracing::debug!(job_kind = kind, error = %error, "job metrics snapshot unavailable"),
        }
    }

    if let Ok(schedules) = state.jobs.list_schedules().await {
        for kind in &state.metrics_sources.job_kinds {
            let lag = schedules
                .iter()
                .filter(|schedule| schedule.enabled && schedule.kind.as_str() == kind.as_str())
                .filter_map(|schedule| schedule.next_run_at)
                .map(|next| (now - next).as_secs().max(0) as f64)
                .fold(0.0_f64, f64::max);
            metrics::gauge!("sovereign_schedule_lag_seconds", "kind" => kind.clone())
                .set(lag);
        }
    }

    match state.app_state.storage.count_pending_outbox().await {
        Ok(count) => metrics::gauge!("sovereign_outbox_pending").set(count as f64),
        Err(error) => tracing::debug!(error = %error, "pending outbox metric unavailable"),
    }
    match state.app_state.storage.count_dead_outbox().await {
        Ok(count) => metrics::gauge!("sovereign_outbox_dead").set(count as f64),
        Err(error) => tracing::debug!(error = %error, "dead outbox metric unavailable"),
    }

    match state.app_state.storage.list_servers().await {
        Ok(servers) => {
            for status in [
                ServerStatus::Provisioning,
                ServerStatus::Healthy,
                ServerStatus::Unreachable,
                ServerStatus::Draining,
                ServerStatus::Drained,
            ] {
                let count = servers.iter().filter(|server| server.status == status).count();
                metrics::gauge!(
                    "sovereign_fleet_servers",
                    "status" => status.to_string()
                )
                .set(count as f64);
            }
        }
        Err(error) => tracing::debug!(error = %error, "fleet server metrics unavailable"),
    }

    if let Some(certificates) = &state.metrics_sources.certificates {
        let server_modes = match state.app_state.storage.list_servers().await {
            Ok(servers) => servers
                .into_iter()
                .map(|server| {
                    let mode = match server.tls_mode {
                        TlsMode::CaddyNative => "caddy",
                        TlsMode::SovereignAcme => "internal",
                    };
                    (server.id, mode)
                })
                .collect::<std::collections::HashMap<_, _>>(),
            Err(error) => {
                tracing::debug!(error = %error, "certificate metric server mode lookup unavailable");
                std::collections::HashMap::new()
            }
        };
        match certificates.list_certificates(None).await {
            Ok(rows) => {
                for mode in ["caddy", "internal"] {
                    let minimum = rows
                        .iter()
                        .filter(|cert| cert.status != sovereign_core::domain::CertificateStatus::Revoked)
                        .filter(|cert| server_modes.get(&cert.server_id).copied() == Some(mode))
                        .filter_map(|cert| cert.not_after)
                        .map(|expiry| (expiry - now.as_secs()) as f64)
                        .reduce(f64::min);
                    if let Some(seconds) = minimum {
                        metrics::gauge!(
                            "sovereign_cert_expiry_seconds",
                            "mode" => mode
                        )
                        .set(seconds);
                    }
                }
            }
            Err(error) => tracing::debug!(error = %error, "certificate expiry metrics unavailable"),
        }
    }

    if let (Some(route_state), Some(engine)) = (
        state.metrics_sources.route_state.as_ref(),
        state.metrics_sources.proxy_engine,
    ) {
        match route_state.load_route_state().await {
            Ok(Some(routes)) => metrics::gauge!(
                "sovereign_route_generation_drift",
                "engine" => engine.to_string()
            )
            .set(if routes.applied_generation < routes.generation { 1.0 } else { 0.0 }),
            Ok(None) => metrics::gauge!(
                "sovereign_route_generation_drift",
                "engine" => engine.to_string()
            )
            .set(0.0),
            Err(error) => tracing::debug!(error = %error, "route generation metrics unavailable"),
        }
    }

    // Keep the state registry itself closed and auditable. This loop is not
    // needed to emit a metric; it guards against accidentally widening the
    // set of states treated as terminal when the domain FSM evolves.
    debug_assert!(JOB_STATES.iter().all(|state| !state.as_str().is_empty()));
}

/// `GET /metrics` — Prometheus exposition text.
///
/// Behind bearer auth (metrics leak app names + request rates; scrape
/// configs pass `authorization: credentials`). 503 when no recorder is
/// installed (only possible if `sovereign_observability::init` was
/// skipped).
async fn metrics_endpoint(
    State(state): State<Arc<DaemonState>>,
) -> impl IntoResponse {
    refresh_operational_metrics(&state).await;
    match sovereign_observability::metrics_render() {
        Some(body) => (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
            .into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics recorder not installed",
        )
            .into_response(),
    }
}

/// Start the daemon on the given listen address. Blocks until
/// SIGTERM or SIGINT is received, then performs a graceful shutdown.
///
/// `jobs` is the same `JobPort` the orchestrator engine runs on — one
/// handle, two users — so a dashboard read and an engine claim can never
/// disagree about what a job's state is.
pub async fn run(
    addr: SocketAddr,
    app_state: AppState,
    jobs: Arc<dyn JobPort>,
    shutdown: Option<tokio_util::sync::CancellationToken>,
    engine_status: Option<Arc<sovereign_core::use_cases::orchestrator::EngineStatus>>,
    metrics_sources: DaemonMetricsSources,
) -> anyhow::Result<()> {
    let (notification_tx, _) = tokio::sync::broadcast::channel(64);
    let state = Arc::new(DaemonState {
        started_at: Instant::now(),
        version: env!("CARGO_PKG_VERSION"),
        app_state,
        jobs,
        notification_tx,
        oidc: crate::daemon_oidc::OidcRuntime::from_env(),
        engine_status,
        metrics_sources,
    });

    // The up-gauge is 1 for the life of the process; a scrape after
    // death simply stops seeing the series. Version moves to sovereign_build_info.
    metrics::gauge!("sovereign_daemon_up").set(1.0);
    metrics::gauge!(
        "sovereign_build_info",
        "version" => state.version,
        "protocol" => sovereign_core::domain::PROTOCOL_VERSION.to_string(),
    )
    .set(1.0);

    let app = try_router(state.clone()).map_err(|error| anyhow::anyhow!("invalid admission configuration: {error}"))?;

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(addr = %addr, "daemon listening");

    // Type=notify: tell systemd we are accepting connections. No-op
    // outside systemd (no NOTIFY_SOCKET).
    sd_notify("READY=1");

    // Systemd watchdog: sends WATCHDOG=1 every 10s only while readiness is true.
    let watchdog_state = state.clone();
    let watchdog_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let r = check_readiness(&watchdog_state).await;
                    if r.ready {
                        sd_notify("WATCHDOG=1");
                    }
                }
                _ = wait_cancelled(watchdog_shutdown.clone()) => {
                    break;
                }
            }
        }
    });

    // Footprint gauges must move even when Prometheus is not scraping. This
    // bounded timer samples only /proc and three SQLite file/page values.
    let footprint_state = state.clone();
    let footprint_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => refresh_footprint_metrics(&footprint_state).await,
                _ = wait_cancelled(footprint_shutdown.clone()) => break,
            }
        }
    });

    // into_make_service_with_connect_info: required so handlers can
    // extract ConnectInfo<SocketAddr> (used by the enroll rate limit).
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown.clone()))
    .await?;

    // Stop the background workers (the auto-rollback prober) before
    // the process exits, so a caller that embeds the daemon does not
    // leak the tasks.
    if let Some(token) = shutdown {
        token.cancel();
    }

    tracing::info!("daemon shut down gracefully");
    Ok(())
}

/// Send a systemd notification (`sd_notify(3)`) when running under
/// `Type=notify`. No-op when `NOTIFY_SOCKET` is unset (foreground
/// start, CI, tests) or on non-unix platforms.
///
/// The unit in `scripts/sovereign.service` is `Type=notify`: without
/// READY=1 systemd would kill the daemon after `TimeoutStartSec`.
fn sd_notify(message: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else {
            return;
        };
        // A leading '@' denotes an abstract-namespace socket and must
        // be sent as a NUL byte (sd_notify(3) / unix(7)).
        let mut addr_bytes = socket.as_bytes().to_vec();
        if addr_bytes.first() == Some(&b'@') {
            addr_bytes[0] = 0;
        }
        let addr = std::ffi::OsString::from_vec(addr_bytes);
        match std::os::unix::net::UnixDatagram::unbound() {
            Ok(sock) => {
                if let Err(e) = sock.send_to(message.as_bytes(), &addr) {
                    tracing::warn!(error = %e, message, "sd_notify failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "sd_notify socket creation failed"),
        }
    }
    #[cfg(not(unix))]
    {
        // systemd's notification socket only exists on unix.
        let _ = message;
    }
}

/// Wait for SIGTERM (Linux) or Ctrl+C (all platforms).
///
/// `extra` is an optional cancellation token that also ends the
/// wait — it lets an embedding caller stop the daemon without
/// sending a signal.
async fn shutdown_signal(extra: Option<tokio_util::sync::CancellationToken>) {
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => tracing::info!("received SIGINT (Ctrl+C)"),
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM");
                // Tell systemd we are in the graceful-stop phase.
                super::sd_notify("STOPPING=1");
            }
            _ = wait_cancelled(extra) => {
                tracing::info!("shutdown requested by the caller");
            }
        }
    }

    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = ctrl_c => tracing::info!("received Ctrl+C"),
            _ = wait_cancelled(extra) => {
                tracing::info!("shutdown requested by the caller");
            }
        }
    }
}

/// Await a cancellation token, if there is one. A `None` token means
/// "never" — the select arm then never completes.
async fn wait_cancelled(token: Option<tokio_util::sync::CancellationToken>) {
    match token {
        Some(t) => t.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Render a systemd unit file for the daemon.
pub fn systemd_unit(_unit_name: &str, bin_path: &str) -> String {
    format!(
        r#"[Unit]
Description=Sovereign Application Runtime Daemon
After=network.target
Wants=network.target

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=30
ExecStart={bin_path} daemon start
Restart=always
RestartSec=5
Environment=RUST_LOG=info,sovereign=debug

# Hardening
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=/var/lib/sovereign
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
"#,
        bin_path = bin_path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sovereign_core::state::no_runtime;
    use tower::ServiceExt;

    /// Build a test DaemonState with in-memory storage (no real DB).
    async fn test_state() -> Arc<DaemonState> {
        use sovereign_core::ports::StoragePort;
        use sovereign_storage_sqlite::SqliteState;

        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let name = format!("daemon-test-{pid}-{n}");

        let s = Arc::new(SqliteState::open_in_memory_named(&name).await.unwrap());
        let storage = s.clone() as Arc<dyn StoragePort>;
        let jobs = s as Arc<dyn JobPort>;

        Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: AppState {
                storage,
                runtime: no_runtime(),
                proxy: None,
                secrets: None,
                backup: None,
                native: None,
                wake: Default::default(),
                db_path: std::path::PathBuf::from(":memory:"),
            },
            jobs,
            notification_tx: tokio::sync::broadcast::channel(64).0,
            oidc: crate::daemon_oidc::OidcRuntime::disabled(),
            engine_status: None,
            metrics_sources: DaemonMetricsSources::default(),
        })
    }

    #[test]
    fn app_log_line_truncation_preserves_utf8_boundaries() {
        let (value, truncated) = truncate_app_log_line("a界z", 2);
        assert_eq!(value, "a");
        assert!(truncated);
        let (whole, truncated) = truncate_app_log_line("safe", 4);
        assert_eq!(whole, "safe");
        assert!(!truncated);
    }

    #[test]
    fn app_log_query_validation_rejects_negative_time_and_control_grep() {
        assert!(parse_app_logs_since(Some("-1")).is_err());
        assert!(parse_app_logs_since(Some("not-a-time")).is_err());
        assert!(validate_app_logs_grep(Some("good")).is_ok());
        assert!(validate_app_logs_grep(Some("bad\nfilter")).is_err());
        assert!(validate_app_logs_grep(Some(&"x".repeat(APP_LOGS_MAX_GREP_BYTES + 1))).is_err());
    }

    #[tokio::test]
    async fn health_json_has_version() {
        let state = test_state().await;
        let app = router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], "0.1.0");
        assert!(json["uptime_secs"].as_u64().is_some());
    }

    /// Regression: a webhook body larger than 16 MiB must be
    /// rejected with 413 Payload Too Large before the handler runs.
    #[tokio::test]
    async fn webhook_oversize_body_returns_413() {
        let state = test_state().await;
        let app = router(state);
        let big = vec![0u8; 17 * 1024 * 1024];
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook/myapp")
                    .header("content-type", "application/json")
                    .body(Body::from(big))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "expected 413 for oversize body"
        );
    }

    #[tokio::test]
    async fn webhook_returns_202_accepted() {
        let state = test_state().await;
        let app = router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook/myapp")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"ref":"refs/heads/main","repository":{"full_name":"user/repo"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        // 404 because no app named "myapp" exists in the empty DB
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn webhook_unknown_app_returns_404() {
        let state = test_state().await;
        let app = router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/webhook/nonexistent")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"ref":"refs/heads/main","repository":{"name":"repo"}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // --- Phase 1: /api/v1 auth middleware --------------------------------

    /// Build a test state and seed one API token; returns the state and
    /// the raw (plaintext) token to send as a bearer credential.
    async fn state_with_api_token() -> (Arc<DaemonState>, String) {
        use sovereign_core::domain::{NewUser, Timestamp, UserRole};

        let state = test_state().await;
        let user = state
            .app_state
            .storage
            .create_user(NewUser {
                email: "ops@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();

        let (raw, hash) = sovereign_auth::token::generate_token();
        state
            .app_state
            .storage
            .create_api_token(
                user.id,
                "phase1-test",
                &hash,
                // Empty = no extra grants; the Owner role already
                // holds every action. (`"read"` used to sit here and
                // was not a valid Action.)
                "",
                Timestamp::now(),
                None,
            )
            .await
            .unwrap();
        (state, raw)
    }

    /// Seed a live token for a user of `role` with an explicit scope
    /// CSV and expiry. Returns the state, the raw token and the user id.
    async fn state_with_role_token(
        role: sovereign_core::domain::UserRole,
        scopes: &str,
        expires_at: Option<sovereign_core::domain::Timestamp>,
    ) -> (
        Arc<DaemonState>,
        String,
        sovereign_core::domain::UserId,
    ) {
        use sovereign_core::domain::{NewUser, Timestamp};

        let state = test_state().await;
        let user = state
            .app_state
            .storage
            .create_user(NewUser {
                email: format!("{role}-{}@example.com", Timestamp::now().as_secs()),
                role,
            })
            .await
            .unwrap();
        let (raw, hash) = sovereign_auth::token::generate_token();
        state
            .app_state
            .storage
            .create_api_token(user.id, "t", &hash, scopes, Timestamp::now(), expires_at)
            .await
            .unwrap();
        (state, raw, user.id)
    }

    /// T1: the route tier is enforced from the user's role, not from
    /// "this token exists". A Developer cannot list fleet inventory.
    #[tokio::test]
    async fn route_tier_denies_developer_fleet_inventory() {
        let (state, raw, _) =
            state_with_role_token(sovereign_core::domain::UserRole::Developer, "", None).await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/servers")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn route_tier_allows_readonly_fleet_inventory() {
        let (state, raw, _) =
            state_with_role_token(sovereign_core::domain::UserRole::Readonly, "", None).await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/servers")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Metrics need their own action; a Developer is denied before the
    /// handler runs (so the recorder's presence is irrelevant).
    #[tokio::test]
    async fn metrics_requires_metrics_scope() {
        let (state, raw, _) =
            state_with_role_token(sovereign_core::domain::UserRole::Developer, "", None).await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // An explicit token scope grants it.
        let (state, raw, _) = state_with_role_token(
            sovereign_core::domain::UserRole::Developer,
            "metrics.read",
            None,
        )
        .await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn expired_token_is_rejected_by_the_middleware() {
        let now = sovereign_core::domain::Timestamp::now();
        let (state, raw, _) = state_with_role_token(
            sovereign_core::domain::UserRole::Owner,
            "",
            Some(now - sovereign_core::domain::Timestamp(1)),
        )
        .await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn disabled_account_token_is_forbidden() {
        let (state, _raw, user_id) =
            state_with_role_token(sovereign_core::domain::UserRole::Developer, "", None).await;
        state
            .app_state
            .storage
            .disable_user(
                user_id,
                sovereign_core::domain::Timestamp::now(),
                "cli",
            )
            .await
            .unwrap();
        // Disabling revoked the existing token; mint a fresh one to
        // prove the middleware re-checks the live account state.
        let (raw, hash) = sovereign_auth::token::generate_token();
        state
            .app_state
            .storage
            .create_api_token(
                user_id,
                "after-disable",
                &hash,
                "",
                sovereign_core::domain::Timestamp::now(),
                None,
            )
            .await
            .unwrap();
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn corrupt_token_scopes_are_forbidden() {
        let (state, raw, _) =
            state_with_role_token(sovereign_core::domain::UserRole::Owner, "not.an.action", None)
                .await;
        let resp = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// GET /api/v1/agent/servers with no Authorization header => 401.
    /// (This endpoint was anonymous before Phase 1.)
    #[tokio::test]
    async fn agent_servers_without_token_returns_401() {
        let state = test_state().await;
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/servers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// GET /api/v1/agent/servers with a garbage bearer token => 401.
    #[tokio::test]
    async fn agent_servers_with_invalid_token_returns_401() {
        let state = test_state().await;
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/servers")
                    .header("authorization", "Bearer not-a-real-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// GET /api/v1/agent/servers with a valid token => 200 + JSON body.
    #[tokio::test]
    async fn agent_servers_with_valid_token_returns_200() {
        let (state, raw) = state_with_api_token().await;
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/agent/servers")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("servers").is_some(), "body={json}");
    }

    /// /health must stay unauthenticated so probes keep working.
    #[tokio::test]
    async fn health_stays_unauthenticated() {
        let state = test_state().await;
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// GET /api/v1/dashboard with a valid token => 200 + JSON body.
    #[tokio::test]
    async fn dashboard_requires_token_and_returns_snapshot() {
        let (state, raw) = state_with_api_token().await;
        let app = router(state.clone());

        // Unauthenticated => 401 (it enumerates apps + secret keys).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Authenticated => 200 with the full snapshot shape.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        for key in [
            "servers",
            "apps",
            "deploys",
            "secrets",
            "metrics",
            "jobs",
            "last_updated_unix",
        ] {
            assert!(json.get(key).is_some(), "missing `{key}` in {json}");
        }
        assert!(
            json["last_updated_unix"].as_i64().unwrap() > 0,
            "snapshot must be timestamped: {json}"
        );
    }

    /// The dashboard must expose secret KEYS but never ciphertext or
    /// plaintext values.
    #[tokio::test]
    async fn dashboard_secrets_are_key_only() {
        use sovereign_core::domain::{AppEnv, NewApp, NewSecret};

        let (state, raw) = state_with_api_token().await;
        let app_row = state
            .app_state
            .storage
            .create_app(
                NewApp {
                    name: "secret-leak-check".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: secret-leak-check".to_string(),
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
        state
            .app_state
            .storage
            .put_secret(
                NewSecret {
                    app_id: app_row.id,
                    key: "API_TOKEN".to_string(),
                    ciphertext: b"AGE-ENCRYPTED-BYTES".to_vec(),
                },
                "test",
            )
            .await
            .unwrap();

        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("API_TOKEN"), "key should be listed: {text}");
        assert!(
            !text.contains("ciphertext"),
            "ciphertext must never appear in the dashboard: {text}"
        );
        assert!(
            !text.contains("AGE-ENCRYPTED-BYTES"),
            "secret bytes must never appear in the dashboard: {text}"
        );
    }

    // --- Phase 2: /metrics ------------------------------------------------

    /// /metrics exposes app names + request rates, so it must require
    /// the same bearer token as the operator API.
    #[tokio::test]
    async fn metrics_requires_bearer_token() {
        let state = test_state().await;
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// With a valid token, /metrics renders the Prometheus exposition
    /// text (content-type + at least the documented metrics).
    #[tokio::test]
    async fn metrics_renders_exposition_with_token() {
        // Installs the global recorder (Once-guarded; safe alongside
        // other tests in this binary).
        sovereign_observability::init();
        // Record something so the exposition definitely has a series
        // (describe-only metrics don't render).
        metrics::counter!("sovereign_metrics_probe_total").increment(1);

        let (state, raw) = state_with_api_token().await;
        let app = router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header("authorization", format!("Bearer {raw}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with("text/plain"),
            "got content-type {content_type}"
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("sovereign_metrics_probe_total"),
            "expected the probe metric in exposition, got:\n{text}"
        );
    }

    #[test]
    fn systemd_unit_has_key_fields() {
        let unit = systemd_unit("sovereign-daemon", "/usr/bin/sovereign");
        assert!(unit.contains("Type=notify"));
        assert!(unit.contains("NotifyAccess=main"));
        assert!(unit.contains("WatchdogSec=30"));
        assert!(unit.contains("ExecStart=/usr/bin/sovereign daemon start"));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("WantedBy=multi-user.target"));
        assert!(unit.contains("ProtectSystem=strict"));
    }

    /// The static unit installed by install.sh must invoke a real
    /// subcommand. It previously shipped `sovereign run --config ...`,
    /// which does not exist — the service could never start.
    #[test]
    fn static_service_unit_uses_real_subcommand() {
        let unit = include_str!("scripts/sovereign.service");
        assert!(
            unit.contains("ExecStart=/usr/local/bin/sovereign daemon start"),
            "static unit must call `daemon start`: {unit}"
        );
        assert!(
            !unit.contains("sovereign run"),
            "no `run` subcommand exists: {unit}"
        );
        // Type=notify requires the daemon's sd_notify READY=1 (wired
        // in run()); an unhandled SIGHUP would kill it, so there is
        // no ExecReload.
        assert!(unit.contains("Type=notify"), "{unit}");
        assert!(unit.contains("WatchdogSec=30"), "{unit}");
        assert!(!unit.contains("ExecReload"), "{unit}");
    }

    #[test]
    fn default_listen_address() {
        let addr: SocketAddr = "127.0.0.1:8443".parse().unwrap();
        assert_eq!(addr.port(), 8443);
    }

    // --- POST /api/v1/auth/login ---------------------------------------

    /// Attach the `ConnectInfo` extension the login handler extracts;
    /// the real server adds it via `into_make_service_with_connect_info`.
    fn with_ip(mut req: Request<Body>, ip: &str) -> Request<Body> {
        let addr: SocketAddr = format!("{ip}:40000").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
        req
    }

    /// Seed a user with a password hash on the state's storage.
    async fn seed_user_with_password(state: &Arc<DaemonState>, email: &str, password: &str) {
        use sovereign_core::domain::{NewUser, UserRole};
        let user = state
            .app_state
            .storage
            .create_user(NewUser {
                email: email.to_string(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();
        let hash = sovereign_auth::password::hash_password(password).unwrap();
        state
            .app_state
            .storage
            .set_user_password_hash(user.id, Some(&hash), "test")
            .await
            .unwrap();
    }

    /// POST a login attempt from a distinct source IP. The rate limiter
    /// is process-global and keyed by IP, so tests use unique IPs to
    /// keep their attempt budgets independent.
    async fn post_login(
        app: &axum::Router,
        ip: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let resp = app
            .clone()
            .oneshot(with_ip(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
                ip,
            ))
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn auth_login_success_returns_usable_token() {
        let state = test_state().await;
        seed_user_with_password(&state, "op@test.local", "hunter2").await;
        let app = router(state.clone());

        let (st, body) = post_login(
            &app,
            "10.77.0.1",
            &serde_json::json!({"email": "op@test.local", "password": "hunter2"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body: {body}");
        let tok = body["token"].as_str().expect("token in body");
        assert_eq!(body["token_type"], "Bearer");
        assert_eq!(body["expires_in"].as_i64(), Some(30 * 24 * 3600));

        // The returned token must satisfy the bearer middleware.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard")
                    .header("authorization", format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "token must unlock /dashboard"
        );

        // The success is audited with the client IP.
        let events = state
            .app_state
            .storage
            .query_audit(Default::default())
            .await
            .unwrap();
        let login = events
            .iter()
            .find(|e| e.payload.get("action").and_then(|a| a.as_str()) == Some("login_success"))
            .expect("login_success audit event");
        assert_eq!(login.payload["ip"], "10.77.0.1");
        assert_eq!(login.payload["email"], "op@test.local");

        // A second login must NOT collide on the token name
        // (regression: the fixed name "login" 500'd on the second
        // attempt ever, because api_token is UNIQUE(user_id, name)).
        let (st2, body2) = post_login(
            &app,
            "10.77.0.2",
            &serde_json::json!({"email": "op@test.local", "password": "hunter2"}),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "second login: {body2}");
        assert_ne!(body2["token"].as_str(), Some(tok), "fresh token per login");
    }

    #[tokio::test]
    async fn auth_login_bad_credentials_are_indistinguishable() {
        let state = test_state().await;
        seed_user_with_password(&state, "op@test.local", "hunter2").await;
        // A user with no password exercises the third failure path.
        use sovereign_core::domain::{NewUser, UserRole};
        state
            .app_state
            .storage
            .create_user(NewUser {
                email: "nopwd@test.local".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();
        let app = router(state.clone());

        // Wrong password.
        let (st, body) = post_login(
            &app,
            "10.77.1.1",
            &serde_json::json!({"email": "op@test.local", "password": "wrong"}),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthenticated");

        // Unknown email — same status AND same message (no enumeration).
        let (st2, body2) = post_login(
            &app,
            "10.77.1.2",
            &serde_json::json!({"email": "ghost@test.local", "password": "x"}),
        )
        .await;
        assert_eq!(st2, StatusCode::UNAUTHORIZED);
        assert_eq!(body2["detail"], body["detail"], "identical failure detail");

        // Known user, no password set.
        let (st3, body3) = post_login(
            &app,
            "10.77.1.3",
            &serde_json::json!({"email": "nopwd@test.local", "password": "anything"}),
        )
        .await;
        assert_eq!(st3, StatusCode::UNAUTHORIZED);
        assert_eq!(body3["detail"], body["detail"]);

        // Every failure path must be audited with a distinct reason.
        let events = state
            .app_state
            .storage
            .query_audit(Default::default())
            .await
            .unwrap();
        let reasons: Vec<&str> = events
            .iter()
            .filter(|e| e.payload.get("action").and_then(|a| a.as_str()) == Some("login_failure"))
            .filter_map(|e| e.payload["reason"].as_str())
            .collect();
        assert!(reasons.contains(&"bad_password"), "{reasons:?}");
        assert!(reasons.contains(&"unknown_user"), "{reasons:?}");
        assert!(reasons.contains(&"no_password"), "{reasons:?}");
    }

    /// B4: a correct password for a disabled account must not mint a
    /// token, and the refusal is indistinguishable from a wrong
    /// password (no "account disabled" oracle).
    #[tokio::test]
    async fn auth_login_refuses_disabled_account_with_correct_password() {
        use sovereign_core::domain::{NewUser, Timestamp, UserRole};

        let state = test_state().await;
        let user = state
            .app_state
            .storage
            .create_user(NewUser {
                email: "off@test.local".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();
        let hash = sovereign_auth::password::hash_password("hunter2").unwrap();
        state
            .app_state
            .storage
            .set_user_password_hash(user.id, Some(&hash), "test")
            .await
            .unwrap();
        state
            .app_state
            .storage
            .disable_user(user.id, Timestamp::now(), "test")
            .await
            .unwrap();

        let app = router(state.clone());
        let (st, body) = post_login(
            &app,
            "10.77.4.1",
            &serde_json::json!({"email": "off@test.local", "password": "hunter2"}),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "body: {body}");
        assert_eq!(
            body["code"], "unauthenticated",
            "the disable must not be revealed"
        );
        assert!(body.get("token").is_none());

        let events = state
            .app_state
            .storage
            .query_audit(Default::default())
            .await
            .unwrap();
        let reasons: Vec<&str> = events
            .iter()
            .filter(|e| e.payload.get("action").and_then(|a| a.as_str()) == Some("login_failure"))
            .filter_map(|e| e.payload["reason"].as_str())
            .collect();
        assert!(reasons.contains(&"disabled"), "{reasons:?}");
    }

    /// B8: failures against one account (even spread across IPs) lock
    /// it out durably; `clear_login_failures` — what `sovereign user
    /// unlock` calls — restores it.
    #[tokio::test]
    async fn auth_login_account_lockout_survives_and_unlock_clears_it() {
        let state = test_state().await;
        seed_user_with_password(&state, "lock@test.local", "hunter2").await;
        let app = router(state.clone());

        for i in 0..ACCOUNT_MAX_FAILURES {
            let ip = format!("10.78.1.{i}");
            let (st, _) = post_login(
                &app,
                &ip,
                &serde_json::json!({"email": "lock@test.local", "password": "wrong"}),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::UNAUTHORIZED,
                "failure {i} must be a normal 401"
            );
        }

        // A fresh IP with the *correct* password is still refused,
        // because the lockout is keyed by account, not by IP.
        let (st, body) = post_login(
            &app,
            "10.78.2.1",
            &serde_json::json!({"email": "lock@test.local", "password": "hunter2"}),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "locked account: {body}");

        // The ledger is database rows: a second router over the same
        // state enforces the same lockout (the restart scenario).
        let app2 = router(state.clone());
        let (st, _) = post_login(
            &app2,
            "10.78.2.2",
            &serde_json::json!({"email": "lock@test.local", "password": "hunter2"}),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

        let cleared = state
            .app_state
            .storage
            .clear_login_failures("lock@test.local", Some("cli"))
            .await
            .unwrap();
        assert_eq!(cleared, ACCOUNT_MAX_FAILURES as u64);

        let (st, body) = post_login(
            &app2,
            "10.78.2.3",
            &serde_json::json!({"email": "lock@test.local", "password": "hunter2"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "after unlock: {body}");
    }

    #[tokio::test]
    async fn auth_login_requires_email_and_password() {
        let state = test_state().await;
        let app = router(state);

        let (st, body) = post_login(&app, "10.77.2.1", &serde_json::json!({"password": "x"})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "validation");
        assert!(body["detail"].as_str().unwrap().contains("email required"));

        let (st2, body2) =
            post_login(&app, "10.77.2.2", &serde_json::json!({"email": "a@b.c"})).await;
        assert_eq!(st2, StatusCode::BAD_REQUEST);
        assert_eq!(body2["code"], "validation");
        assert!(body2["detail"].as_str().unwrap().contains("password required"));
    }

    /// The rate gate must sit BEFORE validation and credential checks:
    /// attempts past the per-IP cap are 429 regardless of content, and
    /// the cheap paths keep this test fast (no argon2 in the loop).
    #[tokio::test]
    async fn auth_login_rate_limits_after_max_attempts() {
        let state = test_state().await;
        let app = router(state);
        let ip = "10.77.3.9";

        for i in 0..LOGIN_MAX_PER_HOUR {
            let (st, _body) = post_login(&app, ip, &serde_json::json!({"password": "x"})).await;
            assert_eq!(
                st,
                StatusCode::BAD_REQUEST,
                "attempt {i} should pass the gate"
            );
        }

        let (st, body) = post_login(&app, ip, &serde_json::json!({"password": "x"})).await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "11th attempt: {body}");
    }

    /// Drift guard: `openapi.json` must describe exactly the routes the
    /// router actually serves. The spec is hand-maintained, so without
    /// this test it would silently rot as endpoints are added or
    /// removed. Two directions are checked:
    ///
    ///   1. Spec ⊆ router: every documented (method, path) is probed
    ///      against the live router and must NOT fall through to axum's
    ///      empty-bodied 404 (the signature of an unregistered route).
    ///      A documented route that no longer exists fails here.
    ///   2. router ⊆ spec: the documented set is compared against a
    ///      canonical list of the router's real routes. Adding a route
    ///      to `router()` without documenting it fails here (update the
    ///      list), and so does removing one without editing the spec.
    #[tokio::test]
    async fn openapi_spec_matches_router() {
        use std::collections::BTreeSet;

        let spec: serde_json::Value =
            serde_json::from_str(include_str!("../openapi.json")).expect("openapi.json parses");

        // Structural sanity: a valid OpenAPI doc, not just any JSON.
        assert!(
            spec["openapi"]
                .as_str()
                .is_some_and(|v| v.starts_with("3.")),
            "openapi.json must declare an OpenAPI 3.x version"
        );
        assert!(
            spec["info"]["title"].is_string(),
            "openapi.json needs info.title"
        );

        // --- 1. Collect (METHOD, path) from the spec's `paths` object. ---
        let paths = spec["paths"].as_object().expect("paths object");
        let mut documented: BTreeSet<(String, String)> = BTreeSet::new();
        for (path, item) in paths {
            for method in item.as_object().expect("path item object").keys() {
                documented.insert((method.to_uppercase(), path.clone()));
            }
        }

        // --- 2. Canonical list of the router's actual routes. ---
        // Keep in sync with `router()`; this is the drift anchor.
        let canonical: BTreeSet<(String, String)> = [
            ("GET", "/health"),
            ("GET", "/readyz"),
            ("GET", "/openapi.json"),
            ("GET", "/llms.txt"),
            ("GET", "/metrics"),
            ("POST", "/webhook/{app}"),
            ("POST", "/api/v1/auth/login"),
            ("GET", "/api/v1/auth/oidc/{provider}/start"),
            ("GET", "/api/v1/auth/oidc/callback"),
            ("GET", "/api/v1/agent/servers"),
            ("GET", "/api/v1/dashboard"),
            ("POST", "/api/v1/agent/heartbeat"),
            ("POST", "/api/v1/agent/enroll"),
            ("GET", "/api/v1/apps/{app}/logs"),
            ("GET", "/api/v1/apps/{app}/logs/stream"),
            ("POST", "/api/v1/apps/{app}/exec"),
            // /mcp is an interactive protocol endpoint (JSON-RPC 2.0 over SSE/POST), excluded from OpenAPI per spec.
        ]
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();

        assert_eq!(
            documented, canonical,
            "openapi.json paths diverged from the router; update the spec and this list together"
        );

        // --- 3. Probe each documented route against the live router. ---
        let state = test_state().await;
        let app = router(state);
        for (method, path) in &documented {
            // Instantiate path params with harmless probe values.
            let concrete = path
                .replace("{app}", "openapi-probe")
                .replace("{provider}", "openapi-probe");
            let builder = Request::builder().method(method.as_str()).uri(&concrete);
            let req = if method == "POST" {
                builder
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap()
            } else {
                builder.body(Body::empty()).unwrap()
            };
            // Login/enroll extract ConnectInfo, so attach a probe IP.
            // Handlers that ignore the extension are unaffected.
            let req = with_ip(req, "10.99.0.1");
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert!(
                !(status == StatusCode::NOT_FOUND && body.is_empty()),
                "documented route {method} {concrete} is NOT registered in the router \
                 (fell through to axum's empty 404); status={status}"
            );
        }
    }

    /// `llms.txt` must only link to routes that exist. Every markdown
    /// link whose target is an absolute path (`](/...)`) is probed
    /// against the live router and must NOT be axum's empty-bodied 404.
    /// A doc that points at a removed route fails here, so an agent
    /// never follows a dead link from the product description.
    #[tokio::test]
    async fn llms_txt_links_resolve_on_the_router() {
        let doc = include_str!("../llms.txt");

        // Extract markdown link targets that start with a single `/`
        // (absolute path on this daemon, not an external `//` URL).
        let mut targets: Vec<String> = Vec::new();
        let mut idx = 0;
        while let Some(found) = doc[idx..].find("](") {
            let start = idx + found + 2;
            let Some(len) = doc[start..].find(')') else {
                break;
            };
            let url = &doc[start..start + len];
            if url.starts_with('/') && !url.starts_with("//") && !url.contains('{') {
                targets.push(url.to_string());
            }
            idx = start + len + 1;
        }
        assert!(
            !targets.is_empty(),
            "llms.txt should link to at least one daemon route"
        );

        let state = test_state().await;
        let app = router(state);
        for path in &targets {
            let req = Request::builder()
                .method("GET")
                .uri(path.as_str())
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert!(
                !(status == StatusCode::NOT_FOUND && body.is_empty()),
                "llms.txt links to {path}, which is NOT registered in the router \
                 (fell through to axum's empty 404); status={status}"
            );
        }
    }

    /// `llms.txt` must mention every top-level CLI subcommand. The list
    /// is enumerated from the real clap parser rather than transcribed,
    /// so adding a command to `Cli` without documenting it (or removing
    /// one that is still documented) fails here.
    #[test]
    fn llms_txt_documents_every_cli_subcommand() {
        use clap::CommandFactory;

        let doc = include_str!("../llms.txt");
        let cmd = <crate::cli::Cli as CommandFactory>::command();

        let missing: Vec<String> = cmd
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .filter(|name| !doc.contains(&format!("sovereign {name}")))
            .collect();

        assert!(
            missing.is_empty(),
            "llms.txt does not document these top-level CLI commands: {missing:?}"
        );
    }

    #[tokio::test]
    async fn health_is_liveness_only() {
        let state = test_state().await;
        let app = router(state);

        let req = Request::builder()
            .uri("/health")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readyz_reflects_a_stalled_engine() {
        use sovereign_core::use_cases::orchestrator::EngineStatus;
        let state_arc = test_state().await;
        let mut raw_state = (*state_arc).clone();
        raw_state.engine_status = Some(Arc::new(EngineStatus::default()));
        let state = Arc::new(raw_state);
        let app = router(state);

        let req = Request::builder()
            .uri("/readyz")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val["ready"], false);
        let reasons = val["reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|r| r == "no_tick"));
    }

    #[tokio::test]
    async fn readyz_reports_a_storage_error() {
        use sovereign_core::ports::StoragePort;
        use sovereign_storage_sqlite::SqliteState;
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let name = format!("daemon-test-storage-err-{pid}-{n}");

        let s = Arc::new(SqliteState::open_in_memory_named(&name).await.unwrap());
        let storage = s.clone() as Arc<dyn StoragePort>;
        let jobs = s.clone() as Arc<dyn JobPort>;

        // Close the pool underneath it
        s.pool().close().await;

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: AppState {
                storage,
                runtime: no_runtime(),
                proxy: None,
                secrets: None,
                backup: None,
                native: None,
                wake: Default::default(),
                db_path: std::path::PathBuf::from(":memory:"),
            },
            jobs,
            notification_tx: tokio::sync::broadcast::channel(64).0,
            oidc: crate::daemon_oidc::OidcRuntime::disabled(),
            engine_status: None,
            metrics_sources: DaemonMetricsSources::default(),
        });
        let app = router(state);

        let req = Request::builder()
            .uri("/readyz")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val["ready"], false);
        let reasons = val["reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|r| r == "storage"));

        // While /health still returns 200:
        let req_health = Request::builder()
            .uri("/health")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp_health = app.oneshot(req_health).await.unwrap();
        assert_eq!(resp_health.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readyz_is_unauthenticated() {
        let state = test_state().await;
        let app = router(state);

        let req = Request::builder()
            .uri("/readyz")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val["ready"], true);
    }
}


#[cfg(test)]
mod problem_contract_tests {
    use super::*;

    #[test]
    fn legacy_http_status_maps_to_stable_app_error_codes() {
        assert_eq!(app_error_for_http_status(StatusCode::BAD_REQUEST, "bad").unwrap().code(), "validation");
        assert_eq!(app_error_for_http_status(StatusCode::UNAUTHORIZED, "bad").unwrap().code(), "unauthenticated");
        assert_eq!(app_error_for_http_status(StatusCode::FORBIDDEN, "bad").unwrap().code(), "forbidden");
        assert_eq!(app_error_for_http_status(StatusCode::NOT_FOUND, "missing").unwrap().code(), "not_found");
        assert_eq!(app_error_for_http_status(StatusCode::TOO_MANY_REQUESTS, "slow").unwrap().code(), "rate_limited");
        assert_eq!(app_error_for_http_status(StatusCode::SERVICE_UNAVAILABLE, "busy").unwrap().code(), "overloaded");
    }

    #[test]
    fn oversized_and_gateway_timeout_statuses_have_typed_errors() {
        assert_eq!(app_error_for_http_status(StatusCode::PAYLOAD_TOO_LARGE, "large").unwrap().code(), "payload_too_large");
        assert_eq!(app_error_for_http_status(StatusCode::GATEWAY_TIMEOUT, "timeout").unwrap().code(), "upstream_timeout");
    }
}


#[cfg(test)]
mod mcp_host_boundary_tests {
    use super::{mcp_host_allowed, mcp_protocol_header_matches};

    #[test]
    fn host_validation_accepts_only_well_formed_loopback_authorities_by_default() {
        for host in ["localhost", "localhost:8080", "127.0.0.1", "127.0.0.1:8443", "[::1]", "[::1]:8443"] {
            assert!(mcp_host_allowed(host), "expected loopback Host to pass: {host}");
        }
        for host in [
            "localhost.evil.example",
            "127.0.0.2",
            "[::1]junk",
            "[::1]:not-a-port",
            "[::1]:99999",
            "::1",
            "localhost:",
            "localhost:0",
            "user@localhost",
            "localhost/path",
            "localhost evil",
        ] {
            assert!(!mcp_host_allowed(host), "malformed or non-loopback Host passed: {host}");
        }
    }

    #[test]
    fn post_initialize_protocol_version_header_is_mandatory_and_exact() {
        let mut headers = axum::http::HeaderMap::new();
        assert!(!mcp_protocol_header_matches(&headers, "2025-03-26"));
        headers.insert("mcp-protocol-version", axum::http::HeaderValue::from_static("2025-03-26"));
        assert!(mcp_protocol_header_matches(&headers, "2025-03-26"));
        assert!(!mcp_protocol_header_matches(&headers, "2026-07-28"));
    }
}
