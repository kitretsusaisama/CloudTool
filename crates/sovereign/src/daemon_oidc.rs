// S3.7 / V0.6: OIDC login endpoints for the daemon.
//
// Pairs with `auth_login` (email/password) in `daemon.rs`:
//
//   GET /api/v1/auth/oidc/{provider}/start
//       -> 302 redirect to the provider's consent screen
//   GET /api/v1/auth/oidc/callback?code=..&state=..
//       -> the same `{"token": ..}` shape as the password login
//
// Both routes sit in the daemon's PUBLIC auth group (no bearer token):
// a browser cannot hold a token yet — this flow is what creates one.
//
// Flow state lives only inside this process: `OidcRuntime.pending`
// maps the one-time `state` token to the PKCE verifier + redirect URI
// (10-minute TTL, single use, capped at 128 concurrent attempts to
// bound memory). After the provider consents, the daemon exchanges the
// code server-side (via the `OidcTransport` port over a TLS reqwest
// client), resolves the verified identity, links it to the account
// (`user.oidc_subject`, unique per subject since migration 0023) and
// mints a 30-day API token exactly like `auth_login` does.
//
// Accounts are never JIT-provisioned: the linking rules (and their
// refusals — unverified email, conflicting existing binding, disabled
// account, unknown account) live in `sovereign_auth::oidc` and are
// unit-tested there; the handler only maps outcomes onto status codes,
// audit events and metrics.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Redirect, Response};
use sovereign_auth::oidc::{self, CallbackParams, Config, LinkOutcome, OidcError, OidcTransport};
use sovereign_core::domain::{kind, AuditEvent, Timestamp, User};

use crate::daemon::{DaemonState, LOGIN_MAX_PER_HOUR, LOGIN_RATE_LIMITER};

/// How long a started-but-never-completed OIDC login stays pending.
/// Providers expire their own authorization codes within minutes; a
/// longer window only widens the replay surface for a leaked state.
const OIDC_PENDING_TTL: Duration = Duration::from_secs(600);

/// Maximum started-but-unfinished logins. Prevents an unauthenticated
/// loop of `/start` requests from ballooning process memory; each
/// entry is a few hundred bytes.
const OIDC_PENDING_CAP: usize = 128;

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

/// Per-daemon OIDC configuration + pending-login storage. Built once
/// at daemon start (`from_env`, production) or per-test (injected
/// config + fake transport).
pub struct OidcRuntime {
    config: Config,
    transport: Arc<dyn OidcTransport>,
    /// Absolute base of this daemon (`https://host`); the callback
    /// redirect URI is `{base}/api/v1/auth/oidc/callback`.
    public_base_url: Option<String>,
    /// state -> pending login. Keyed by the one-time state token.
    pending: Mutex<HashMap<String, oidc::PendingLogin>>,
}

/// Why a login could not even be started (pre-consent failures).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("OIDC provider `{0}` is not configured (set its client id + secret env vars)")]
    NotConfigured(&'static str),
    #[error("no public base URL configured (set SOVEREIGN_PUBLIC_BASE_URL)")]
    NoBaseUrl,
    #[error("too many pending OIDC logins; retry shortly")]
    TooManyPending,
    #[error("malformed login request: {0}")]
    Malformed(String),
}

impl From<OidcError> for StartError {
    fn from(e: OidcError) -> Self {
        match e {
            OidcError::NotConfigured(p) => StartError::NotConfigured(p),
            OidcError::Payload(m) => StartError::Malformed(m),
            other => StartError::Malformed(other.to_string()),
        }
    }
}

impl OidcRuntime {
    pub fn new(
        config: Config,
        transport: Arc<dyn OidcTransport>,
        public_base_url: Option<String>,
    ) -> Arc<OidcRuntime> {
        Arc::new(OidcRuntime {
            config,
            transport,
            public_base_url,
            pending: Mutex::new(HashMap::new()),
        })
    }

    /// Production wiring: env-var credentials (`SOVEREIGN_OIDC_*`),
    /// the TLS reqwest transport and `SOVEREIGN_PUBLIC_BASE_URL`.
    pub fn from_env() -> Arc<OidcRuntime> {
        let base = std::env::var("SOVEREIGN_PUBLIC_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        OidcRuntime::new(Config::from_env(), Arc::new(ReqwestTransport::new()), base)
    }

    /// Deterministic wiring for tests that do not exercise OIDC —
    /// no credentials, no env reads.
    #[cfg(test)]
    pub fn disabled() -> Arc<OidcRuntime> {
        OidcRuntime::new(Config::default(), Arc::new(NullTransport), None)
    }

    /// Begin a login: build the authorize URL and register the pending
    /// state (prunes expired entries first; refuses when the cap is
    /// hit so `/start` can NEVER be a memory bomb).
    pub fn start(&self, provider: oidc::Provider) -> Result<oidc::Login, StartError> {
        // Prune abandoned logins opportunistically.
        self.pending
            .lock()
            .expect("oidc pending map poisoned")
            .retain(|_, p| p.created_at.elapsed() < OIDC_PENDING_TTL);

        let creds = self
            .config
            .credentials(provider)
            .map_err(|_| StartError::NotConfigured(provider.as_str()))?;
        let base = self
            .public_base_url
            .as_deref()
            .ok_or(StartError::NoBaseUrl)?;
        let redirect_uri = format!("{base}/api/v1/auth/oidc/callback");
        let login = oidc::begin_login(provider, creds, &redirect_uri)?;

        let mut pending = self.pending.lock().expect("oidc pending map poisoned");
        if pending.len() >= OIDC_PENDING_CAP {
            tracing::warn!(
                pending = pending.len(),
                "OIDC pending cap reached; refusing new login start"
            );
            return Err(StartError::TooManyPending);
        }
        let state = login.pending.state.clone();
        pending.insert(state, login.pending.clone());
        Ok(login)
    }

    /// Consume a pending login exactly once. Expired entries count as
    /// unknown states (the caller reports a bad state). One-shot by
    /// construction: the entry is removed BEFORE any network work, so
    /// a state can never complete twice.
    pub fn take_pending(&self, state: &str) -> Option<oidc::PendingLogin> {
        let mut pending = self.pending.lock().expect("oidc pending map poisoned");
        let entry = pending.remove(state)?;
        if entry.created_at.elapsed() >= OIDC_PENDING_TTL {
            tracing::warn!("OIDC pending login expired");
            return None;
        }
        Some(entry)
    }

    /// Pending login count (tests).
    #[cfg(test)]
    pub fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .expect("oidc pending map poisoned")
            .len()
    }
}

// ---------------------------------------------------------------------------
// Transport implementation (reqwest)
// ---------------------------------------------------------------------------

/// TLS-backed transport. Single pooled client with 15-second
/// connect/response timeouts: provider endpoints are fast and stable,
/// and an OIDC login must not hang a browser tab for minutes.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> ReqwestTransport {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(15))
            .build()
            .expect("statically valid reqwest client configuration");
        ReqwestTransport { client }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        ReqwestTransport::new()
    }
}

async fn parse_json_response(
    resp: reqwest::Response,
    context: &str,
) -> Result<serde_json::Value, OidcError> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| OidcError::Exchange(format!("{context}: body read failed: {e}")))?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        OidcError::Exchange(format!("{context}: non-JSON payload (HTTP {status}): {e}"))
    })?;
    if !status.is_success() {
        // Failure bodies are provider diagnostics; success bodies
        // (which carry the access token) never reach this log/message.
        return Err(OidcError::Exchange(format!(
            "{context}: HTTP {status}: {text}"
        )));
    }
    Ok(json)
}

#[async_trait::async_trait]
impl OidcTransport for ReqwestTransport {
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<serde_json::Value, OidcError> {
        // REQUEST NOTE: the form carries the client secret and PKCE
        // verifier; the client must never log it.
        // Accept JSON so GitHub's token endpoint answers with JSON
        // rather than its default form encoding.
        let resp = self
            .client
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(form)
            .send()
            .await
            .map_err(|e| OidcError::Exchange(format!("token endpoint unreachable: {e}")))?;
        parse_json_response(resp, "token exchange").await
    }

    async fn get_json(
        &self,
        url: &str,
        bearer: &str,
        accept: Option<&str>,
    ) -> Result<serde_json::Value, OidcError> {
        let resp = self
            .client
            .get(url)
            .bearer_auth(bearer)
            .header(
                reqwest::header::ACCEPT,
                accept.unwrap_or("application/json"),
            )
            .header(reqwest::header::USER_AGENT, "sovereign-paas")
            .send()
            .await
            .map_err(|e| OidcError::Exchange(format!("userinfo endpoint unreachable: {e}")))?;
        parse_json_response(resp, "userinfo fetch").await
    }

    /// JWKS fetch: no credentials. The key set is public, and the
    /// access token we hold is for the provider's API host, not
    /// necessarily the same host serving the certs.
    async fn get_json_public(
        &self,
        url: &str,
        accept: Option<&str>,
    ) -> Result<serde_json::Value, OidcError> {
        let resp = self
            .client
            .get(url)
            .header(
                reqwest::header::ACCEPT,
                accept.unwrap_or("application/json"),
            )
            .header(reqwest::header::USER_AGENT, "sovereign-paas")
            .send()
            .await
            .map_err(|e| OidcError::Exchange(format!("JWKS endpoint unreachable: {e}")))?;
        parse_json_response(resp, "JWKS fetch").await
    }
}

/// Transport that is never called (wired into the "OIDC disabled"
/// runtime used by tests that do not exercise the flow).
#[cfg(test)]
struct NullTransport;

#[cfg(test)]
#[async_trait::async_trait]
impl OidcTransport for NullTransport {
    async fn post_form(
        &self,
        _url: &str,
        _form: &[(String, String)],
    ) -> Result<serde_json::Value, OidcError> {
        Err(OidcError::NotConfigured("null"))
    }

    async fn get_json(
        &self,
        _url: &str,
        _bearer: &str,
        _accept: Option<&str>,
    ) -> Result<serde_json::Value, OidcError> {
        Err(OidcError::NotConfigured("null"))
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/v1/auth/oidc/{provider}/start` — begin an SSO login.
/// 302-redirects the browser to the provider's consent screen.
///
/// Unauthenticated by design: nobody has a token yet. The pending cap
/// bounds the abuse surface; per-IP login rate limiting applies on the
/// callback, where the actual account decisions are made.
pub async fn oidc_start(
    Path(provider): Path<String>,
    State(state): State<Arc<DaemonState>>,
) -> Response {
    let provider = match oidc::Provider::parse(&provider) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": format!(
                        "unknown OIDC provider `{provider}` (supported: google, github)"
                    )
                })),
            )
                .into_response();
        }
    };

    match state.oidc.start(provider) {
        Ok(login) => {
            metrics::counter!("sovereign_oidc_start_total", "provider" => provider.as_str())
                .increment(1);
            tracing::info!(provider = provider.as_str(), "OIDC login started");
            // 303 See Other: safe for GET logins (never re-POST) and
            // handled by every browser; the Location carries the
            // provider's authorize URL.
            Redirect::to(&login.authorize_url).into_response()
        }
        Err(StartError::NotConfigured(p)) => {
            let upper = p.to_ascii_uppercase();
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!(
                        "OIDC provider `{p}` is not configured; set \
                         SOVEREIGN_OIDC_{upper}_CLIENT_ID and \
                         SOVEREIGN_OIDC_{upper}_CLIENT_SECRET"
                    )
                })),
            )
                .into_response()
        }
        Err(StartError::NoBaseUrl) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error":
                    "OIDC login needs the daemon's public URL; set SOVEREIGN_PUBLIC_BASE_URL"
            })),
        )
            .into_response(),
        Err(StartError::TooManyPending) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "too many pending OIDC logins; retry later"})),
        )
            .into_response(),
        Err(StartError::Malformed(m)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": m})),
        )
            .into_response(),
    }
}

/// `GET /api/v1/auth/oidc/callback` — the provider redirects here with
/// the authorization code. On success the response mirrors `auth_login`:
/// `{"token": ..., "token_type": "Bearer", "expires_in": ...}`.
pub async fn oidc_callback(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let ip = addr.ip().to_string();

    // Same 10/hour/IP cap as the password login: an anonymous peer can
    // hammer the callback, but each attempt costs a rate-limit slot.
    if !LOGIN_RATE_LIMITER.check(&ip, LOGIN_MAX_PER_HOUR).await {
        tracing::warn!(client = %ip, "OIDC callback rate limit exceeded");
        metrics::counter!("sovereign_oidc_rate_limited_total").increment(1);
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "too many login attempts; retry later"})),
        )
            .into_response();
    }

    let params = CallbackParams {
        code: query.get("code").cloned(),
        state: query.get("state").cloned().unwrap_or_default(),
        error: query.get("error").cloned(),
        error_description: query.get("error_description").cloned(),
    };

    // One-shot consumption FIRST: a state can never complete twice,
    // even under concurrent double-click replays.
    let pending = match state.oidc.take_pending(&params.state) {
        Some(p) => p,
        None => {
            return oidc_failure(
                &state,
                "unknown",
                &ip,
                None,
                "bad_state",
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "error": "invalid OIDC state (possible CSRF or expired login)"
                    })),
                ),
            )
            .await;
        }
    };
    let provider = pending.provider;

    // If the provider itself reported an error (user aborted consent,
    // redirect mismatch), surface it without touching any account.
    if let Some(err) = &params.error {
        let desc = params.error_description.as_deref().unwrap_or("");
        return oidc_failure(
            &state,
            provider.as_str(),
            &ip,
            None,
            &format!("provider_error:{err}"),
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "provider rejected the login",
                    "detail": desc,
                })),
            ),
        )
        .await;
    }

    // EXCHANGE + IDENTITY: every failure below is audited with its
    // reason; nothing partial is ever persisted.
    let creds = match state.oidc.config.credentials(provider) {
        Ok(c) => c.clone(),
        Err(e) => {
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                None,
                "not_configured",
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e.to_string()})),
                ),
            )
            .await;
        }
    };
    let identity = match oidc::complete_login(
        state.oidc.transport.as_ref(),
        &creds,
        &pending,
        &params,
    )
    .await
    {
        Ok(id) => id,
        Err(OidcError::BadState) => {
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                None,
                "bad_state",
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "error": "invalid OIDC state (possible CSRF or expired login)"
                    })),
                ),
            )
            .await;
        }
        Err(e @ OidcError::ProviderDenied(_) | e @ OidcError::Identity(_)) => {
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                None,
                &format!("identity_refused:{e}"),
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "identity refused"})),
                ),
            )
            .await;
        }
        Err(e @ OidcError::Exchange(_)) => {
            tracing::error!(error = %e, "OIDC token exchange failed");
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                None,
                "exchange_failed",
                (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({
                        "error": "OIDC provider unreachable or hostile response"
                    })),
                ),
            )
            .await;
        }
        // Anything else (missing code, malformed payloads) — the
        // provider sent something Sovereign does not accept.
        Err(e) => {
            tracing::error!(error = %e, "OIDC unexpected provider response");
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                None,
                "bad_payload",
                (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"error": "unexpected provider response"})),
                ),
            )
            .await;
        }
    };

    let storage = &state.app_state.storage;
    let subject_key = identity.subject_key();

    // Candidate lookups: the subject's row and the verified email's row.
    let by_subject = match storage.get_user_by_oidc_subject(&subject_key).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = %e, "OIDC subject lookup failed");
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                Some(&identity.email),
                "storage_error",
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "internal error"})),
                ),
            )
            .await;
        }
    };
    let by_email = match storage.get_user_by_email(&identity.email).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = %e, "OIDC email lookup failed");
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                Some(&identity.email),
                "storage_error",
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "internal error"})),
                ),
            )
            .await;
        }
    };

    // `User` rows don't carry `disabled_at` — read it per candidate.
    // A storage error here fails CLOSED (refuse login), never open.
    let sub_disabled = match &by_subject {
        Some(u) => match storage.get_user_disabled_at(u.id).await {
            Ok(ts) => ts.is_some(),
            Err(e) => {
                tracing::error!(error = %e, "OIDC disabled check failed");
                return oidc_failure(
                    &state,
                    provider.as_str(),
                    &ip,
                    Some(&identity.email),
                    "storage_error",
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": "internal error"})),
                    ),
                )
                .await;
            }
        },
        None => false,
    };
    let email_disabled = match &by_email {
        Some(u) => match storage.get_user_disabled_at(u.id).await {
            Ok(ts) => ts.is_some(),
            Err(e) => {
                tracing::error!(error = %e, "OIDC disabled check failed");
                return oidc_failure(
                    &state,
                    provider.as_str(),
                    &ip,
                    Some(&identity.email),
                    "storage_error",
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": "internal error"})),
                    ),
                )
                .await;
            }
        },
        None => false,
    };

    // The email row's CURRENT binding decides Bind vs EmailConflict.
    let email_subject = match &by_email {
        Some(u) => match storage.get_user_oidc_subject(u.id).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "OIDC binding read failed");
                return oidc_failure(
                    &state,
                    provider.as_str(),
                    &ip,
                    Some(&identity.email),
                    "storage_error",
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": "internal error"})),
                    ),
                )
                .await;
            }
        },
        None => None,
    };

    let outcome = oidc::decide_link(
        by_subject.as_ref().map(|u| oidc::Principal {
            id: u.id.to_string(),
            email: u.email.clone(),
            subject: Some(subject_key.clone()),
            disabled: sub_disabled,
        }),
        by_email.as_ref().map(|u| oidc::Principal {
            id: u.id.to_string(),
            email: u.email.clone(),
            subject: email_subject,
            disabled: email_disabled,
        }),
    );

    let user: User = match outcome {
        LinkOutcome::Login => by_subject
            .clone()
            .or_else(|| by_email.clone())
            .expect("Login outcome implies the subject row exists"),
        LinkOutcome::Bind => {
            // `set_user_oidc_subject` is audited (bind_oidc) inside the
            // same transaction; a UNIQUE violation here means another
            // login bound the subject between the two statements.
            let u = by_email.as_ref().expect("Bind implies an email row");
            match storage
                .set_user_oidc_subject(
                    u.id,
                    Some(&subject_key),
                    &format!("oidc:{}", provider.as_str()),
                )
                .await
            {
                Ok(()) => u.clone(),
                Err(e) => {
                    tracing::error!(error = %e, "OIDC bind failed");
                    return oidc_failure(
                        &state,
                        provider.as_str(),
                        &ip,
                        Some(&identity.email),
                        "bind_conflict",
                        (
                            StatusCode::CONFLICT,
                            Json(serde_json::json!({
                                "error": "account already linked or conflicting binding"
                            })),
                        ),
                    )
                    .await;
                }
            }
        }
        LinkOutcome::EmailConflict => {
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                Some(&identity.email),
                "email_conflict",
                (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "error":
                            "email belongs to an account already linked with another login"
                    })),
                ),
            )
            .await;
        }
        LinkOutcome::Disabled => {
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                Some(&identity.email),
                "user_disabled",
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "invalid credentials"})),
                ),
            )
            .await;
        }
        LinkOutcome::NoAccount => {
            // No JIT provisioning: accounts are created by CLI or
            // password bootstrap; SSO can only claim an existing one.
            return oidc_failure(
                &state,
                provider.as_str(),
                &ip,
                Some(&identity.email),
                "no_account",
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "error": "no account for this identity; ask the operator to create one"
                    })),
                ),
            )
            .await;
        }
    };

    // Update last_seen (best effort, same as `auth_login`).
    if let Err(e) = storage.touch_user(user.id, Timestamp::now()).await {
        tracing::warn!(error = %e, "touch_user failed on OIDC login");
    }

    // Mint the API token — name/expiry/scopes identical to `auth_login`.
    let (raw_token, token_hash) = sovereign_auth::token::generate_token();
    let created_at = Timestamp::now();
    let expires_at = created_at + Timestamp(30 * 24 * 3600);
    let token_name = format!(
        "oidc-{}-{}-{}",
        provider.as_str(),
        created_at.as_secs(),
        &raw_token[..8.min(raw_token.len())]
    );
    // Real Action names, derived from the user's role (see auth_login);
    // the old `"api"` literal was not a valid Action.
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
        tracing::error!(error = %e, "create_api_token failed on OIDC login");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "internal error"})),
        )
            .into_response();
    }

    // Opportunistic prune of expired tokens, same as `auth_login`.
    if let Ok(n) = storage.prune_expired_api_tokens(Timestamp::now()).await {
        if n > 0 {
            metrics::counter!("sovereign_api_tokens_pruned_total").increment(n);
        }
    }

    // Success audit.
    let _ = storage
        .append_audit(AuditEvent {
            id: None,
            ts: created_at,
            actor: format!("user:{}", user.id),
            kind: kind::USER_LOGIN,
            target: Some(format!("user:{}", user.id)),
            payload: serde_json::json!({
                "email": identity.email,
                "action": "login_success",
                "provider": provider.as_str(),
                "ip": ip,
                "token_name": token_name,
            }),
            policy_decision: None,
        })
        .await;

    metrics::counter!(
        "sovereign_oidc_login_success_total",
        "provider" => provider.as_str()
    )
    .increment(1);
    tracing::info!(
        user = %user.id,
        provider = provider.as_str(),
        "OIDC login success"
    );

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "token": raw_token,
            "token_type": "Bearer",
            "expires_in": 30 * 24 * 3600,
        })),
    )
        .into_response()
}

/// Persist a failure audit event, bump the failure metric and return
/// the prepared response. Failures are NEVER silent: every refusal is
/// both queryable (`audit_event`) and countable (Prometheus).
async fn oidc_failure(
    state: &Arc<DaemonState>,
    provider: &str,
    ip: &str,
    email: Option<&str>,
    reason: &str,
    response: (StatusCode, Json<serde_json::Value>),
) -> Response {
    let storage = &state.app_state.storage;
    let _ = storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: "web:oidc".to_string(),
            kind: kind::USER_LOGIN,
            target: email.map(|e| format!("email:{e}")),
            payload: serde_json::json!({
                "action": "login_failure",
                "provider": provider,
                "reason": reason,
                "email": email,
                "ip": ip,
            }),
            policy_decision: None,
        })
        .await;
    metrics::counter!("sovereign_oidc_login_failure_total", "reason" => reason.to_string())
        .increment(1);
    tracing::info!(provider, reason, "OIDC login failure");
    response.into_response()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode as St};
    use sovereign_auth::oidc::ClientCredentials;
    use sovereign_auth::test_id_token::TestSigner;
    use sovereign_core::domain::{NewUser, UserRole};
    use sovereign_core::ports::StoragePort;
    use sovereign_core::state::{no_runtime, AppState};
    use sovereign_storage_sqlite::SqliteState;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    /// Canned provider payloads. Every URL the flow touches gets an
    /// answer, so the fake is provider-agnostic. OIDC providers get a
    /// signer: the token endpoint mints an RS256 ID token and the
    /// `certs` URL serves its JWKS, exactly like the real vendor.
    struct FakeTransport {
        token: Option<serde_json::Value>,
        userinfo: Option<serde_json::Value>,
        user: Option<serde_json::Value>,
        emails: Option<serde_json::Value>,
        signer: Option<TestSigner>,
        /// Armed from the authorize redirect's `nonce` before the
        /// callback, the way the provider would echo it back.
        nonce: std::sync::Mutex<Option<String>>,
    }

    impl FakeTransport {
        fn google(email_verified: bool) -> Arc<Self> {
            Arc::new(FakeTransport {
                token: Some(serde_json::json!({"access_token": "fake-acc-token"})),
                userinfo: Some(serde_json::json!({
                    "sub": "g-sub-1",
                    "email": "op@example.com",
                    "email_verified": email_verified
                })),
                user: None,
                emails: None,
                signer: Some(TestSigner::new("daemon-test-kid")),
                nonce: std::sync::Mutex::new(None),
            })
        }

        fn github(primary_verified: bool) -> Arc<Self> {
            Arc::new(FakeTransport {
                token: Some(serde_json::json!({"access_token": "fake-acc-token"})),
                userinfo: None,
                user: Some(serde_json::json!({"id": 771_920, "login": "op"})),
                emails: Some(serde_json::json!([
                    {"email": "op@example.com", "primary": true, "verified": primary_verified}
                ])),
                signer: None,
                nonce: std::sync::Mutex::new(None),
            })
        }

        fn arm_nonce(&self, nonce: &str) {
            *self.nonce.lock().unwrap() = Some(nonce.to_string());
        }
    }

    fn lookup(value: &Option<serde_json::Value>) -> serde_json::Value {
        value
            .clone()
            .expect("fake transport should have canned data for this endpoint")
    }

    fn epoch() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    #[async_trait::async_trait]
    impl OidcTransport for FakeTransport {
        async fn post_form(
            &self,
            _url: &str,
            form: &[(String, String)],
        ) -> Result<serde_json::Value, OidcError> {
            // The transport contract: never leak the client secret.
            assert!(
                form.iter().any(|(k, v)| k == "client_id" && !v.is_empty()),
                "exchange must carry client_id"
            );
            let mut token = self.token.as_ref().expect("token endpoint canned").clone();
            if let Some(signer) = &self.signer {
                let client_id = form
                    .iter()
                    .find(|(k, _)| k == "client_id")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let userinfo = self.userinfo.clone().unwrap_or_default();
                let sub = userinfo
                    .get("sub")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let now = epoch();
                let claims = serde_json::json!({
                    "iss": "https://accounts.google.com",
                    "aud": client_id,
                    "sub": sub,
                    "nonce": self.nonce.lock().unwrap().clone().unwrap_or_default(),
                    "iat": now - 60,
                    "exp": now + 600,
                    "email": userinfo.get("email").cloned(),
                    "email_verified": userinfo.get("email_verified").cloned(),
                });
                token["id_token"] = serde_json::json!(signer.sign(&claims));
            }
            Ok(token)
        }

        async fn get_json(
            &self,
            url: &str,
            _bearer: &str,
            _accept: Option<&str>,
        ) -> Result<serde_json::Value, OidcError> {
            if url.contains("certs") {
                return self
                    .signer
                    .as_ref()
                    .map(|s| s.jwks())
                    .ok_or_else(|| OidcError::Payload("no jwks canned".into()));
            }
            if url.contains("api.github.com/user/emails") {
                return Ok(lookup(&self.emails));
            }
            if url.contains("api.github.com/user") {
                return Ok(lookup(&self.user));
            }
            Ok(lookup(&self.userinfo))
        }
    }

    /// The rate limiter is process-global and keyed by IP; each test
    /// uses a distinct source IP so budgets stay independent.
    fn unique_ip(tag: u8) -> String {
        format!("10.78.{tag}.7")
    }

    /// DaemonState with the OIDC runtime wired to a fake transport.
    async fn oidc_state(
        config: Config,
        transport: Arc<dyn OidcTransport>,
        base: Option<&str>,
    ) -> Arc<DaemonState> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pool = Arc::new(
            SqliteState::open_in_memory_named(&format!("daemon-oidc-{n}"))
                .await
                .unwrap(),
        );
        let storage = pool.clone() as Arc<dyn StoragePort>;

        Arc::new(DaemonState {
            started_at: std::time::Instant::now(),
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
            jobs: pool as Arc<dyn sovereign_core::ports::JobPort>,
            notification_tx: tokio::sync::broadcast::channel(64).0,
            oidc: OidcRuntime::new(config, transport, base.map(String::from)),
            engine_status: None,
        })
    }

    /// Fully configured runtime (both providers) + fake transport.
    async fn configured_state(
        transport: Arc<dyn OidcTransport>,
        base: Option<&str>,
    ) -> Arc<DaemonState> {
        let creds = ClientCredentials {
            client_id: "stub-client-id".into(),
            client_secret: "stub-client-secret".into(),
        };
        oidc_state(
            Config {
                google: Some(creds.clone()),
                github: Some(creds),
            },
            transport,
            base,
        )
        .await
    }

    async fn seed_user(state: &Arc<DaemonState>, email: &str) -> sovereign_core::domain::UserId {
        state
            .app_state
            .storage
            .create_user(NewUser {
                email: email.to_string(),
                role: UserRole::Owner,
            })
            .await
            .unwrap()
            .id
    }

    async fn get(
        app: &axum::Router,
        ip: &str,
        uri: &str,
    ) -> (St, serde_json::Value, Option<String>) {
        let addr: SocketAddr = format!("{ip}:40001").parse().unwrap();
        let mut req = Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
        let resp = app.clone().oneshot(req).await.unwrap();
        let location = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json, location)
    }

    /// Extract the `state` query parameter from an authorize URL.
    /// (Values are base64url chars — no decoding needed.)
    fn state_of(authorize_url: &str) -> String {
        let start = authorize_url.split("state=").nth(1).unwrap_or_default();
        start.split('&').next().unwrap_or_default().to_string()
    }

    /// Extract the `nonce` the provider must echo in the ID token.
    fn nonce_of(authorize_url: &str) -> String {
        let start = authorize_url.split("nonce=").nth(1).unwrap_or_default();
        start.split('&').next().unwrap_or_default().to_string()
    }

    /// Start a fresh login and arm the fake with the nonce taken from
    /// the redirect, returning the state to echo on the callback.
    async fn start_and_arm(
        app: &axum::Router,
        fake: &FakeTransport,
        ip: &str,
        provider: &str,
    ) -> String {
        let (_, _, location) = get(app, ip, &format!("/api/v1/auth/oidc/{provider}/start")).await;
        let url = location.expect("start must redirect");
        let nonce = nonce_of(&url);
        if !nonce.is_empty() {
            fake.arm_nonce(&nonce);
        }
        state_of(&url)
    }

    const BASE: &str = "https://sov.test";

    #[tokio::test]
    async fn start_redirects_to_the_provider_with_state_and_pkce() {
        let state = configured_state(FakeTransport::google(true), Some(BASE)).await;
        let app = crate::daemon::router(state.clone());

        let (st, _, location) = get(&app, &unique_ip(1), "/api/v1/auth/oidc/google/start").await;
        assert_eq!(st, St::SEE_OTHER);
        let url = location.expect("start must redirect");
        assert!(
            url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
            "got {url}"
        );
        assert!(
            url.contains("code_challenge_method=S256"),
            "google uses PKCE"
        );
        assert!(url.contains("client_id=stub-client-id"));
        // Exactly one pending login was registered.
        assert_eq!(state.oidc.pending_len(), 1);
    }

    #[tokio::test]
    async fn start_unknown_provider_is_404() {
        let state = configured_state(FakeTransport::google(true), Some(BASE)).await;
        let app = crate::daemon::router(state);
        let (st, body, _) = get(&app, &unique_ip(2), "/api/v1/auth/oidc/okta/start").await;
        assert_eq!(st, St::NOT_FOUND);
        assert!(
            body.to_string().contains("unknown OIDC provider"),
            "got {body}"
        );
    }

    #[tokio::test]
    async fn start_unconfigured_provider_is_400() {
        let state = oidc_state(Config::default(), Arc::new(ReqwestTransport::new()), None).await;
        let app = crate::daemon::router(state);
        let (st, body, _) = get(&app, &unique_ip(3), "/api/v1/auth/oidc/google/start").await;
        assert_eq!(st, St::BAD_REQUEST);
        assert!(body.to_string().contains("not configured"), "got {body}");
    }

    #[tokio::test]
    async fn start_without_base_url_is_400() {
        let state = configured_state(FakeTransport::google(true), None).await;
        let app = crate::daemon::router(state);
        let (st, body, _) = get(&app, &unique_ip(4), "/api/v1/auth/oidc/github/start").await;
        assert_eq!(st, St::BAD_REQUEST);
        assert!(
            body.to_string().contains("SOVEREIGN_PUBLIC_BASE_URL"),
            "got {body}"
        );
    }

    #[tokio::test]
    async fn pending_cap_refuses_new_logins() {
        let state = configured_state(FakeTransport::google(true), Some(BASE)).await;
        // Fill to the cap.
        for _ in 0..OIDC_PENDING_CAP {
            state.oidc.start(oidc::Provider::GitHub).unwrap();
        }
        let err = state.oidc.start(oidc::Provider::GitHub).unwrap_err();
        assert!(matches!(err, StartError::TooManyPending));
    }

    /// Full happy path (google): start -> callback -> token minted and
    /// the verified email's unbound user gets the subject bound.
    #[tokio::test]
    async fn callback_google_binds_unbound_email_user_and_mints_token() {
        let fake = FakeTransport::google(true);
        let state = configured_state(fake.clone(), Some(BASE)).await;
        let user_id = seed_user(&state, "op@example.com").await;
        let app = crate::daemon::router(state.clone());

        let s = start_and_arm(&app, &fake, &unique_ip(5), "google").await;
        let (st, body, _) = get(
            &app,
            &unique_ip(5),
            &format!("/api/v1/auth/oidc/callback?code=the-code&state={s}"),
        )
        .await;

        assert_eq!(st, St::OK, "body: {body}");
        let token = body["token"].as_str().expect("token in response");
        assert_eq!(body["token_type"], "Bearer");

        let storage = &state.app_state.storage;
        // Subject bound.
        assert_eq!(
            storage
                .get_user_oidc_subject(user_id)
                .await
                .unwrap()
                .as_deref(),
            Some("google:g-sub-1")
        );
        // Exactly one fresh 30-day token named for the OIDC flow.
        assert!(!token.is_empty());
        let tokens = storage.list_api_tokens(user_id).await.unwrap();
        assert_eq!(tokens.len(), 1);
        assert!(tokens[0].name.starts_with("oidc-google-"));
        assert!(tokens[0].expires_at.is_some());
        // login_success audited.
        let events = storage.query_audit(Default::default()).await.unwrap();
        assert!(
            events
                .iter()
                .any(
                    |e| e.payload.get("action").and_then(|v| v.as_str()) == Some("login_success")
                        && e.payload["provider"] == "google"
                ),
            "audit: {events:?}"
        );
    }

    /// Full happy path (github): subject comes from the numeric id and
    /// the VERIFIED primary email binds the account.
    #[tokio::test]
    async fn callback_github_binds_verified_primary_email() {
        let state = configured_state(FakeTransport::github(true), Some(BASE)).await;
        let user_id = seed_user(&state, "op@example.com").await;
        let app = crate::daemon::router(state.clone());

        let (_, _, location) = get(&app, &unique_ip(6), "/api/v1/auth/oidc/github/start").await;
        let s = state_of(&location.expect("redirect"));
        let (st, _, _) = get(
            &app,
            &unique_ip(6),
            &format!("/api/v1/auth/oidc/callback?code=c&state={s}"),
        )
        .await;
        assert_eq!(st, St::OK);

        assert_eq!(
            state
                .app_state
                .storage
                .get_user_oidc_subject(user_id)
                .await
                .unwrap()
                .as_deref(),
            Some("github:771920")
        );
    }

    #[tokio::test]
    async fn callback_rejects_unverified_google_email() {
        let fake = FakeTransport::google(false);
        let state = configured_state(fake.clone(), Some(BASE)).await;
        let user_id = seed_user(&state, "op@example.com").await;
        let app = crate::daemon::router(state.clone());

        let s = start_and_arm(&app, &fake, &unique_ip(7), "google").await;
        // NOTE: the rate limiter is per-IP; same test IP is fine.
        let (st, body, _) = get(
            &app,
            &unique_ip(7),
            &format!("/api/v1/auth/oidc/callback?code=c&state={s}"),
        )
        .await;
        assert_eq!(st, St::UNAUTHORIZED, "body: {body}");

        // The user must remain unbound (fail closed).
        assert!(state
            .app_state
            .storage
            .get_user_oidc_subject(user_id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn callback_replay_is_rejected() {
        let fake = FakeTransport::google(true);
        let state = configured_state(fake.clone(), Some(BASE)).await;
        seed_user(&state, "op@example.com").await;
        let app = crate::daemon::router(state.clone());

        let s = start_and_arm(&app, &fake, &unique_ip(8), "google").await;
        let url = format!("/api/v1/auth/oidc/callback?code=c&state={s}");

        let (st1, _, _) = get(&app, &unique_ip(8), &url).await;
        assert_eq!(st1, St::OK);
        // The same state can never complete again.
        let (st2, body2, _) = get(&app, &unique_ip(8), &url).await;
        assert_eq!(st2, St::UNAUTHORIZED, "body: {body2}");
    }

    #[tokio::test]
    async fn callback_bad_state_is_rejected() {
        let state = configured_state(FakeTransport::google(true), Some(BASE)).await;
        seed_user(&state, "op@example.com").await;
        let app = crate::daemon::router(state);
        let (st, _, _) = get(
            &app,
            &unique_ip(9),
            "/api/v1/auth/oidc/callback?code=c&state=ATTACKER-PICKED-STATE",
        )
        .await;
        assert_eq!(st, St::UNAUTHORIZED);
    }

    /// The email belongs to an account already bound to a DIFFERENT
    /// subject: refuse with 409 and leave the existing binding intact.
    #[tokio::test]
    async fn callback_refuses_email_conflict() {
        let fake = FakeTransport::google(true);
        let state = configured_state(fake.clone(), Some(BASE)).await;
        let user_id = seed_user(&state, "op@example.com").await;
        state
            .app_state
            .storage
            .set_user_oidc_subject(user_id, Some("github:legit-holder"), "test")
            .await
            .unwrap();
        let app = crate::daemon::router(state.clone());

        let s = start_and_arm(&app, &fake, &unique_ip(10), "google").await;
        let (st, body, _) = get(
            &app,
            &unique_ip(10),
            &format!("/api/v1/auth/oidc/callback?code=c&state={s}"),
        )
        .await;
        assert_eq!(st, St::CONFLICT, "body: {body}");

        // The legitimate binding survives.
        assert_eq!(
            state
                .app_state
                .storage
                .get_user_oidc_subject(user_id)
                .await
                .unwrap()
                .as_deref(),
            Some("github:legit-holder")
        );
    }

    #[tokio::test]
    async fn callback_refuses_disabled_account() {
        let state = configured_state(FakeTransport::github(true), Some(BASE)).await;
        let user_id = seed_user(&state, "op@example.com").await;
        // Last-owner protection: keep one active Owner so the target
        // account can actually be disabled.
        state
            .app_state
            .storage
            .create_user(NewUser {
                email: "second-owner@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();
        state
            .app_state
            .storage
            .disable_user(user_id, sovereign_core::domain::Timestamp::now(), "test")
            .await
            .unwrap();
        let app = crate::daemon::router(state.clone());

        let (_, _, location) = get(&app, &unique_ip(11), "/api/v1/auth/oidc/github/start").await;
        let s = state_of(&location.expect("redirect"));
        let (st, _, _) = get(
            &app,
            &unique_ip(11),
            &format!("/api/v1/auth/oidc/callback?code=c&state={s}"),
        )
        .await;
        assert_eq!(st, St::UNAUTHORIZED);
        assert!(
            state
                .app_state
                .storage
                .get_user_oidc_subject(user_id)
                .await
                .unwrap()
                .is_none(),
            "disabled account must not gain a binding"
        );
    }

    #[tokio::test]
    async fn callback_refuses_unknown_account() {
        let fake = FakeTransport::google(true);
        let state = configured_state(fake.clone(), Some(BASE)).await;
        let app = crate::daemon::router(state);

        let s = start_and_arm(&app, &fake, &unique_ip(12), "google").await;
        let (st, body, _) = get(
            &app,
            &unique_ip(12),
            &format!("/api/v1/auth/oidc/callback?code=c&state={s}"),
        )
        .await;
        assert_eq!(st, St::UNAUTHORIZED, "body: {body}");
        assert!(
            body.to_string().contains("no account"),
            "must say why: {body}"
        );
    }

    /// A provider-side denial (`error=access_denied`) is a clean 400 —
    /// no identity resolution, no account mutation.
    #[tokio::test]
    async fn callback_surfaced_provider_error_is_clean_400() {
        let state = configured_state(FakeTransport::google(true), Some(BASE)).await;
        let app = crate::daemon::router(state.clone());

        let (_, _, location) = get(&app, &unique_ip(13), "/api/v1/auth/oidc/github/start").await;
        let s = state_of(&location.expect("redirect"));
        let (st, body, _) = get(
            &app,
            &unique_ip(13),
            &format!(
                "/api/v1/auth/oidc/callback?state={s}&error=access_denied&error_description=user+aborted"
            ),
        )
        .await;
        assert_eq!(st, St::BAD_REQUEST, "body: {body}");
        assert!(body.to_string().contains("provider rejected"), "got {body}");
    }

    /// take_pending is one-shot even at runtime level, and an absent
    /// state is unknown.
    #[tokio::test]
    async fn take_pending_is_single_use() {
        let state = configured_state(FakeTransport::google(true), Some(BASE)).await;
        let login = state.oidc.start(oidc::Provider::Google).unwrap();
        assert!(
            state.oidc.take_pending(&login.pending.state).is_some(),
            "first take wins"
        );
        assert!(
            state.oidc.take_pending(&login.pending.state).is_none(),
            "second take loses"
        );
        assert!(state.oidc.take_pending("no-such-state").is_none());
    }
}
