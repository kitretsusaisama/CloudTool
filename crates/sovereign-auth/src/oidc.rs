// S3.7 / V0.6: minimal OIDC relying party (RP) — authorization code flow.
//
// `oidc.rs` holds everything that is pure protocol logic: provider
// descriptors (Google, GitHub), PKCE (RFC 7636, S256), CSRF state
// generation/validation, the authorize-URL and token-exchange builders,
// response parsing, identity resolution and the account-link decision.
// All network I/O goes through the [`OidcTransport`] port so this crate
// stays dependency-light and every step is unit-testable against a fake.
//
// The daemon (`crates/sovereign/src/daemon_oidc.rs`) wires the transport
// (reqwest), the pending-session map and the HTTP handlers on top of
// this module; it mints the actual API token using `token::generate_token`
// exactly like the password path in `auth_login`.//
// Security posture (V0.6, documented limits):
//   * Google uses PKCE `S256` + `state`.
//   * GitHub OAuth apps do NOT support PKCE; their flow relies on
//     `state` CSRF protection plus the confidential-client secret
//     exchanged server-side directly with GitHub over TLS.
//   * Only provider-verified emails are accepted: Google requires
//     `email_verified == true`, GitHub requires a `verified` flag on the
//     primary email. An unverified email can never claim an account.
//   * Identity comes from the provider's userinfo endpoint (fetched
//     server-side over TLS right after the code exchange — the same
//     channel the `access_token` came from). For OIDC providers the
//     `id_token` is also verified (JWKS signature, `iss`, `aud`,
//     `nonce`, `exp` — see [`crate::id_token`]) and its `sub` must
//     match the userinfo `sub`. GitHub is OAuth, not OIDC, and has no
//     ID token.
//   * Users are never JIT-provisioned by SSO. The account must exist
//     (created by CLI or password bootstrap) and either be already
//     bound to the subject or have the same, unbound, verified email.

use std::time::Instant;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Everything that can go wrong while completing an OIDC login. The
/// daemon maps these onto HTTP status + audit `login_failure` reasons;
/// the message strings here are the on-call's first diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OidcError {
    /// Provider requested but credentials are not set in the
    /// environment (see [`Config::from_env`]).
    #[error("OIDC provider `{0}` is not configured (set its client id + secret env vars)")]
    NotConfigured(&'static str),
    /// The provider returned an error parameter on the callback
    /// (e.g. the user aborted, or the request was tampered with).
    #[error("provider rejected the login: {0}")]
    ProviderDenied(String),
    /// Missing / mismatched `state` parameter — likely CSRF or a stale
    /// browser tab.
    #[error("invalid OIDC state parameter (possible CSRF or expired login)")]
    BadState,
    /// The redirect did not carry a `code` parameter.
    #[error("OIDC callback is missing the authorization code")]
    MissingCode,
    /// The token endpoint exchange failed (HTTP-level or provider
    /// error payload).
    #[error("OIDC token exchange failed: {0}")]
    Exchange(String),
    /// Identity could not be resolved (missing/unverified email...).
    #[error("OIDC identity rejected: {0}")]
    Identity(String),
    /// A response payload had an unexpected shape.
    #[error("unexpected provider payload: {0}")]
    Payload(String),
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

/// The two V0.6 providers. Endpoint sets are stable, well-known URLs
/// published by each provider; adding Authentik/Keycloak/Okta/Entra ID
/// in V1 means adding a descriptor (or discovery), not new flow code —
/// every step below is generic already.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    Google,
    GitHub,
}

impl Provider {
    /// Parse a provider from its CLI/path segment form. Inverse of
    /// [`Provider::as_str`].
    pub fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "google" => Some(Provider::Google),
            "github" => Some(Provider::GitHub),
            _ => None,
        }
    }

    /// Canonical path-segment form.
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Google => "google",
            Provider::GitHub => "github",
        }
    }

    pub fn authorize_url(self) -> &'static str {
        match self {
            Provider::Google => "https://accounts.google.com/o/oauth2/v2/auth",
            Provider::GitHub => "https://github.com/login/oauth/authorize",
        }
    }

    pub fn token_url(self) -> &'static str {
        match self {
            Provider::Google => "https://oauth2.googleapis.com/token",
            Provider::GitHub => "https://github.com/login/oauth/access_token",
        }
    }

    /// Google: standard OIDC userinfo. GitHub: the `/user` profile.
    pub fn userinfo_url(self) -> &'static str {
        match self {
            Provider::Google => "https://openidconnect.googleapis.com/v1/userinfo",
            Provider::GitHub => "https://api.github.com/user",
        }
    }

    /// GitHub only: verified-emails lookup (`/user/emails`).
    pub fn emails_url(self) -> Option<&'static str> {
        match self {
            Provider::Google => None,
            Provider::GitHub => Some("https://api.github.com/user/emails"),
        }
    }

    /// Scopes requested on the authorize URL.
    pub fn scopes(self) -> &'static str {
        match self {
            Provider::Google => "openid email profile",
            Provider::GitHub => "read:user user:email",
        }
    }

    /// GitHub OAuth apps predate PKCE and do not accept
    /// `code_challenge`; only Google enforces it in V0.6.
    pub fn uses_pkce(self) -> bool {
        matches!(self, Provider::Google)
    }

    /// Whether this provider's userinfo payload is a full OIDC
    /// identity (`sub` + `email` + `email_verified`) or a plain
    /// profile needing the /user/emails follow-up.
    pub(crate) fn is_oidc_userinfo(self) -> bool {
        matches!(self, Provider::Google)
    }

    /// OIDC issuer (`iss`) for providers that issue ID tokens.
    /// GitHub is OAuth 2.0 only and returns `None`.
    pub fn issuer(self) -> Option<&'static str> {
        match self {
            Provider::Google => Some("https://accounts.google.com"),
            Provider::GitHub => None,
        }
    }

    /// Public JWKS endpoint used to verify ID-token signatures.
    pub fn jwks_url(self) -> Option<&'static str> {
        match self {
            Provider::Google => Some("https://www.googleapis.com/oauth2/v3/certs"),
            Provider::GitHub => None,
        }
    }

    /// True when the provider issues OIDC ID tokens that must be
    /// validated (Google today).
    pub fn uses_oidc(self) -> bool {
        self.issuer().is_some()
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Credentials for one provider, from the operator's environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

/// All provider credentials. A provider is configured only when BOTH
/// its client id and secret are present; half-set credentials are an
/// operator mistake and are treated (with a warning) as unconfigured
/// rather than a runtime surprise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub google: Option<ClientCredentials>,
    pub github: Option<ClientCredentials>,
}

impl Config {
    /// Build from arbitrary env lookups (test-injectable).
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Config {
        let mk = |prefix: &'static str| {
            let id = lookup(&format!("SOVEREIGN_OIDC_{prefix}_CLIENT_ID"));
            let secret = lookup(&format!("SOVEREIGN_OIDC_{prefix}_CLIENT_SECRET"));
            let id = id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let secret = secret
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            match (id, secret) {
                (Some(client_id), Some(client_secret)) => Some(ClientCredentials {
                    client_id,
                    client_secret,
                }),
                (None, None) => None,
                (Some(_), None) | (None, Some(_)) => {
                    tracing::warn!(
                        provider = prefix,
                        "OIDC credentials half-configured: both the client id and \
                         client secret env vars must be set; provider disabled"
                    );
                    None
                }
            }
        };
        Config {
            google: mk("GOOGLE"),
            github: mk("GITHUB"),
        }
    }

    /// Build from the process environment:
    /// `SOVEREIGN_OIDC_GOOGLE_CLIENT_ID` / `_CLIENT_SECRET` and
    /// `SOVEREIGN_OIDC_GITHUB_CLIENT_ID` / `_CLIENT_SECRET`.
    pub fn from_env() -> Config {
        Config::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Credentials for a provider, or [`OidcError::NotConfigured`].
    pub fn credentials(&self, provider: Provider) -> Result<&ClientCredentials, OidcError> {
        match provider {
            Provider::Google => self.google.as_ref(),
            Provider::GitHub => self.github.as_ref(),
        }
        .ok_or(OidcError::NotConfigured(provider.as_str()))
    }
}

// ---------------------------------------------------------------------------
// PKCE (RFC 7636) + CSRF state
// ---------------------------------------------------------------------------

/// A PKCE verifier/challenge pair (method `S256`).
///
/// The verifier is 32 random bytes, base64url-no-pad encoded (43
/// chars) — the RFC 7636 minimum length, and every base64url character
/// is in the allowed unreserved set, so no further encoding is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    /// `BASE64URL(SHA256(verifier))` — what the authorize URL carries.
    pub challenge: String,
}

impl Pkce {
    /// Compute the `S256` challenge from a verifier. Separated from
    /// [`Pkce::new`] so tests can pin exact RFC 7636 vectors.
    pub fn challenge_for(verifier: &str) -> String {
        let digest = Sha256::digest(verifier.as_bytes());
        URL_SAFE_NO_PAD.encode(digest)
    }

    /// Generate a fresh verifier + matching challenge.
    pub fn new() -> Pkce {
        let mut buf = [0u8; 32];
        OsRng.fill_bytes(&mut buf);
        let verifier = URL_SAFE_NO_PAD.encode(buf);
        let challenge = Pkce::challenge_for(&verifier);
        Pkce {
            verifier,
            challenge,
        }
    }
}

impl Default for Pkce {
    fn default() -> Self {
        Pkce::new()
    }
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

/// Generate a fresh one-time CSRF `state` token (32 bytes of OS
/// entropy, base64url). Consumed exactly once on the callback.
pub fn generate_state() -> String {
    random_token()
}

// ---------------------------------------------------------------------------
// Encoding helpers (no external URL crate)
// ---------------------------------------------------------------------------

/// Percent-encode a query *value*: every byte outside the RFC 3986
/// unreserved set is escaped, including `+` (which would decode as a
/// space) and `:`/`/` in redirect URLs.
fn form_urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                let hex = [HEX[(b >> 4) as usize], HEX[(b & 0x0F) as usize]];
                out.push('%');
                // The two hex bytes are ASCII by construction.
                out.push_str(std::str::from_utf8(&hex).expect("hex bytes are ASCII"));
            }
        }
    }
    out
}

/// Percent-decode a query component (`+` means space, classic
/// form-encoding). Malformed `%` sequences decode literally rather
/// than failing: the state comparison (not the decode) is the gate.
fn form_urldecode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hi = (bytes[i + 1] as char).to_digit(16).unwrap_or(0) as u8;
                let lo = (bytes[i + 2] as char).to_digit(16).unwrap_or(0) as u8;
                out.push(hi * 0x10 + lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Constant-time `state` comparison. Length differences make the
/// comparison fail silently in constant time — no early exit.
fn state_matches(expected: &str, received: &str) -> bool {
    bool::from(expected.as_bytes().ct_eq(received.as_bytes()))
}

// ---------------------------------------------------------------------------
// Begin login
// ---------------------------------------------------------------------------

/// The provider-side response to a `LoginRequest`: a [`PendingLogin`]
/// to keep in memory until the callback arrives, plus the URL the
/// browser must be redirected to.
#[derive(Debug, Clone)]
pub struct Login {
    pub pending: PendingLogin,
    /// Fully built authorization URL to redirect the browser to.
    pub authorize_url: String,
}

/// Everything carried from `start` to `callback` within one login
/// attempt. Kept in-process (never in a cookie/DB) — it contains the
/// PKCE verifier secret.
#[derive(Debug, Clone)]
pub struct PendingLogin {
    pub provider: Provider,
    /// One-time CSRF token; the callback must echo it exactly.
    pub state: String,
    /// One-time OIDC `nonce`, echoed in the ID token. Bound to this
    /// login so a captured provider response cannot be replayed for a
    /// different one.
    pub nonce: Option<String>,
    pub pkce: Option<Pkce>,
    /// Redirect URI announced at `start`; the token exchange MUST use
    /// byte-identically the same value.
    pub redirect_uri: String,
    pub created_at: Instant,
}

/// Build a new login attempt for `redirect_uri` (absolute
/// `http(s)://.../api/v1/auth/oidc/callback`). Returns the pending
/// state to store plus the complete authorize URL.
pub fn begin_login(
    provider: Provider,
    credentials: &ClientCredentials,
    redirect_uri: &str,
) -> Result<Login, OidcError> {
    if credentials.client_id.is_empty() || credentials.client_secret.is_empty() {
        return Err(OidcError::NotConfigured(provider.as_str()));
    }
    if !(redirect_uri.starts_with("http://") || redirect_uri.starts_with("https://")) {
        return Err(OidcError::Payload(format!(
            "redirect_uri must be an absolute http(s) URL, got `{redirect_uri}`"
        )));
    }

    let state = generate_state();
    let nonce = provider.uses_oidc().then(generate_state);
    let pkce = provider.uses_pkce().then(Pkce::new);

    let authorize_url = build_authorize_url(
        provider.authorize_url(),
        &credentials.client_id,
        redirect_uri,
        &state,
        nonce.as_deref(),
        pkce.as_ref().map(|p| p.challenge.as_str()),
        provider.scopes(),
    );

    Ok(Login {
        pending: PendingLogin {
            provider,
            state,
            nonce,
            pkce,
            redirect_uri: redirect_uri.to_string(),
            created_at: Instant::now(),
        },
        authorize_url,
    })
}

/// Compose the authorization URL. Query values are percent-encoded;
/// the space in scopes becomes `%20` (form-encoding), which every
/// provider accepts.
pub fn build_authorize_url(
    authorize_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: Option<&str>,
    code_challenge: Option<&str>,
    scopes: &str,
) -> String {
    let mut url = String::with_capacity(authorize_endpoint.len() + 256);
    url.push_str(authorize_endpoint);
    url.push_str("?response_type=code");
    let _ = std::fmt::Write::write_fmt(
        &mut url,
        format_args!("&client_id={}", form_urlencode(client_id)),
    );
    let _ = std::fmt::Write::write_fmt(
        &mut url,
        format_args!("&redirect_uri={}", form_urlencode(redirect_uri)),
    );
    let _ = std::fmt::Write::write_fmt(&mut url, format_args!("&scope={}", form_urlencode(scopes)));
    let _ = std::fmt::Write::write_fmt(&mut url, format_args!("&state={}", form_urlencode(state)));
    if let Some(nonce) = nonce {
        let _ = std::fmt::Write::write_fmt(&mut url, format_args!("&nonce={}", form_urlencode(nonce)));
    }
    if let Some(challenge) = code_challenge {
        url.push_str("&code_challenge_method=S256");
        let _ = std::fmt::Write::write_fmt(
            &mut url,
            format_args!("&code_challenge={}", form_urlencode(challenge)),
        );
    }
    url
}

// ---------------------------------------------------------------------------
// Callback parsing + validation
// ---------------------------------------------------------------------------

/// Query parameters of an OIDC redirect callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: String,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

impl CallbackParams {
    /// Parse the raw query string of the callback request.
    pub fn parse(query: &str) -> CallbackParams {
        let mut code = None;
        let mut state = String::new();
        let mut error = None;
        let mut error_description = None;
        for pair in query.split('&') {
            let (key, value) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            match form_urldecode(key).as_str() {
                "code" => code = Some(form_urldecode(value)),
                "state" => state = form_urldecode(value),
                "error" => error = Some(form_urldecode(value)),
                "error_description" => error_description = Some(form_urldecode(value)),
                _ => {}
            }
        }
        CallbackParams {
            code,
            state,
            error,
            error_description,
        }
    }
}

/// Validate the callback against the pending login; returns the
/// authorization code. Errors, in decision order:
///   1. provider-reported `error` (user aborted, redirect mismatch...)
///   2. constant-time `state` match (CSRF gate)
///   3. `code` presence
pub fn validate_callback(
    params: &CallbackParams,
    expected_state: &str,
) -> Result<String, OidcError> {
    if let Some(err) = &params.error {
        let desc = params
            .error_description
            .as_deref()
            .unwrap_or("no description given");
        return Err(OidcError::ProviderDenied(format!("{err}: {desc}")));
    }
    if params.state.is_empty() || !state_matches(expected_state, &params.state) {
        return Err(OidcError::BadState);
    }
    params
        .code
        .clone()
        .filter(|c| !c.is_empty())
        .ok_or(OidcError::MissingCode)
}

// ---------------------------------------------------------------------------
// Token exchange
// ---------------------------------------------------------------------------

/// Build the token-endpoint request body (form pairs). `code_verifier`
/// is `Some` only for PKCE providers. The client secret travels in the
/// body (`client_secret_post`) — the transport POSTs it directly to
/// the provider over TLS and must never log the form.
pub fn build_token_exchange(
    provider: Provider,
    credentials: &ClientCredentials,
    redirect_uri: &str,
    code: &str,
    pkce: Option<&Pkce>,
) -> Vec<(String, String)> {
    let mut form = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), code.to_string()),
        ("redirect_uri".to_string(), redirect_uri.to_string()),
        ("client_id".to_string(), credentials.client_id.clone()),
        (
            "client_secret".to_string(),
            credentials.client_secret.clone(),
        ),
    ];
    if provider.uses_pkce() {
        if let Some(pkce) = pkce {
            form.push(("code_verifier".to_string(), pkce.verifier.clone()));
        }
    }
    form
}

/// The useful part of a token-endpoint response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    /// Present for OIDC providers; required and validated by
    /// [`complete_login`].
    pub id_token: Option<String>,
}

/// Parse a token-endpoint JSON payload. Provider error payloads
/// (`{"error": "...", "error_description": "..."}`) fold into
/// [`OidcError::Exchange`]; an empty/absent `access_token` is a
/// payload shape problem ([`OidcError::Payload`]).
pub fn parse_token_response(json: &serde_json::Value) -> Result<TokenResponse, OidcError> {
    let obj = match json.as_object() {
        Some(o) => o,
        None => {
            return Err(OidcError::Payload(
                "token response is not a JSON object".into(),
            ))
        }
    };
    if let Some(err) = obj.get("error").and_then(|v| v.as_str()) {
        let desc = obj
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Err(OidcError::Exchange(format!("{err}: {desc}")));
    }
    match obj.get("access_token").and_then(|v| v.as_str()) {
        Some(t) if !t.is_empty() => Ok(TokenResponse {
            access_token: t.to_string(),
            id_token: obj
                .get("id_token")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }),
        Some(_) => Err(OidcError::Payload("empty access_token".into())),
        None => Err(OidcError::Payload("missing access_token".into())),
    }
}

// ---------------------------------------------------------------------------
// Identity resolution
// ---------------------------------------------------------------------------

/// A verified identity from a provider. Invariant: `email_verified`
/// is true — the resolver rejects anything else, so downstream code
/// can trust the email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub provider: Provider,
    /// Provider's stable principal id (`sub` for OIDC, numeric id for
    /// GitHub). Opaque; never an email.
    pub subject: String,
    pub email: String,
    /// Always true post-resolution; kept for audit payloads.
    pub email_verified: bool,
}

impl Identity {
    /// Storage key for `user.oidc_subject`: `<provider>:<subject>`.
    /// The provider prefix keeps the namespace merged if a user ever
    /// links two providers.
    pub fn subject_key(&self) -> String {
        subject_key(self.provider, &self.subject)
    }
}

/// Format a subject key (the stored form of an OIDC binding).
pub fn subject_key(provider: Provider, subject: &str) -> String {
    format!("{}:{subject}", provider.as_str())
}

/// Resolve a Google OIDC userinfo payload (`sub`, `email`,
/// `email_verified`). Rejects missing email or `email_verified=false`.
pub fn resolve_google_identity(userinfo: &serde_json::Value) -> Result<Identity, OidcError> {
    let obj = userinfo
        .as_object()
        .ok_or_else(|| OidcError::Payload("userinfo is not a JSON object".into()))?;
    let subject = obj
        .get("sub")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OidcError::Identity("userinfo is missing `sub`".into()))?;
    let email = obj
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OidcError::Identity("userinfo is missing `email`".into()))?;
    let verified = obj
        .get("email_verified")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !verified {
        return Err(OidcError::Identity(format!(
            "email `{email}` is not verified by the provider; refusing to bind it"
        )));
    }
    Ok(Identity {
        provider: Provider::Google,
        subject: subject.to_string(),
        email: email.to_string(),
        email_verified: true,
    })
}

/// Resolve a GitHub identity from `/user` + `/user/emails`. GitHub is
/// OAuth (not OIDC): the profile has a numeric `id` (no `sub`) and the
/// verified email lives in `/user/emails`, so both payloads are
/// required. The primary email wins; it must be provider-verified.
pub fn resolve_github_identity(
    user: &serde_json::Value,
    emails: &serde_json::Value,
) -> Result<Identity, OidcError> {
    let user_obj = user
        .as_object()
        .ok_or_else(|| OidcError::Payload("github user payload is not an object".into()))?;
    let subject = match user_obj.get("id") {
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => {
            return Err(OidcError::Identity(
                "github user payload is missing `id`".into(),
            ))
        }
    };

    let entries = emails
        .as_array()
        .ok_or_else(|| OidcError::Payload("github emails payload is not an array".into()))?;

    let pick = entries
        .iter()
        // Only objects with usable email + verified fields.
        .filter_map(|e| {
            let email = e.get("email").and_then(|v| v.as_str())?;
            let verified = e.get("verified").and_then(|v| v.as_bool())?;
            let primary = e.get("primary").and_then(|v| v.as_bool()).unwrap_or(false);
            Some((primary, email.to_string(), verified))
        })
        .collect::<Vec<_>>();

    // Never bind an unverified email: prefer the primary when it is
    // verified, else fall back to any verified email, else refuse.
    let chosen = pick
        .iter()
        .find(|(primary, _, verified)| *primary && *verified)
        .or_else(|| pick.iter().find(|(_, _, verified)| *verified));
    let (_, email, _) = chosen.ok_or_else(|| {
        OidcError::Identity(
            "github account has no verified email; refusing to bind (grant the user:email scope)"
                .into(),
        )
    })?;

    Ok(Identity {
        provider: Provider::GitHub,
        subject,
        email: email.clone(),
        email_verified: true,
    })
}

// ---------------------------------------------------------------------------
// Account linking decision
// ---------------------------------------------------------------------------

/// Minimal view of a user for the link decision (id width kept as
/// `String` so the auth crate does not need domain types).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub id: String,
    pub email: String,
    pub subject: Option<String>,
    pub disabled: bool,
}

/// The outcome of the link decision. The handler maps each variant to
/// a token mint, an audit event or a refusal reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOutcome {
    /// Subject already bound to an enabled user: straight login.
    Login,
    /// Subject unbound; an enabled, unbound user exists with the
    /// verified email: bind the subject now.
    Bind,
    /// The email belongs to a user already bound to a DIFFERENT
    /// subject: refuse (never auto-relink; an operator must fix it by
    /// disabling the stale binding).
    EmailConflict,
    /// The matched account is soft-disabled.
    Disabled,
    /// No account matches subject or email: refuse (no JIT signup).
    NoAccount,
}

/// Decide how (or if) a verified identity may proceed. Kept pure so
/// every branch is unit-testable; the daemon audits `bind`/`conflict`
/// outcomes with the outcome name.
pub fn decide_link(by_subject: Option<Principal>, by_email: Option<Principal>) -> LinkOutcome {
    // 1. Subject already bound?
    if let Some(p) = by_subject {
        return if p.disabled {
            LinkOutcome::Disabled
        } else {
            LinkOutcome::Login
        };
    }
    // 2. Email match?
    if let Some(p) = by_email {
        if p.disabled {
            return LinkOutcome::Disabled;
        }
        return if p.subject.is_some() {
            LinkOutcome::EmailConflict
        } else {
            LinkOutcome::Bind
        };
    }
    // 3. Nothing to log into.
    LinkOutcome::NoAccount
}

// ---------------------------------------------------------------------------
// Transport port + end-to-end completion
// ---------------------------------------------------------------------------

/// The only I/O the OIDC flow performs, as a port so the auth crate
/// stays pure. Implementations must use TLS-verified HTTP clients and
/// MUST NOT log request forms (token exchanges carry the client
/// secret and the PKCE verifier).
#[async_trait::async_trait]
pub trait OidcTransport: Send + Sync {
    /// POST `application/x-www-form-urlencoded`, parse JSON body.
    async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
    ) -> Result<serde_json::Value, OidcError>;

    /// GET with an `Authorization: Bearer` header, parse JSON body.
    /// `accept` optionally overrides the `Accept` header (GitHub's
    /// versioned media type).
    async fn get_json(
        &self,
        url: &str,
        bearer: &str,
        accept: Option<&str>,
    ) -> Result<serde_json::Value, OidcError>;

    /// GET a public document (the provider JWKS) with no credentials.
    ///
    /// The default delegates to [`OidcTransport::get_json`] so test
    /// fakes keep working; real transports override it to avoid
    /// sending the access token to a different host.
    async fn get_json_public(
        &self,
        url: &str,
        accept: Option<&str>,
    ) -> Result<serde_json::Value, OidcError> {
        self.get_json(url, "", accept).await
    }
}

/// Seconds since the Unix epoch (the clock ID-token validation uses).
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The complete post-callback protocol: validate the callback, exchange
/// the code, fetch and resolve the verified identity. Separated from the
/// daemon so the whole chain is testable against a fake transport.
pub async fn complete_login(
    transport: &dyn OidcTransport,
    credentials: &ClientCredentials,
    pending: &PendingLogin,
    params: &CallbackParams,
) -> Result<Identity, OidcError> {
    let code = validate_callback(params, &pending.state)?;

    let form = build_token_exchange(
        pending.provider,
        credentials,
        &pending.redirect_uri,
        &code,
        pending.pkce.as_ref(),
    );
    let token_json = transport
        .post_form(pending.provider.token_url(), &form)
        .await?;
    let token = parse_token_response(&token_json)?;

    let provider = pending.provider;

    // OIDC Core 3.1.3.7: verify the signed ID token before trusting
    // anything else the response says. Missing token, issuer, nonce or
    // signature is a failed login, not a fallback to userinfo.
    let id_claims = if provider.uses_oidc() {
        let jwt = token.id_token.as_deref().ok_or_else(|| {
            OidcError::Identity(format!(
                "{} token response is missing `id_token`",
                provider.as_str()
            ))
        })?;
        let nonce = pending.nonce.as_deref().ok_or_else(|| {
            OidcError::Identity("pending login has no nonce to validate".into())
        })?;
        let issuer = provider
            .issuer()
            .ok_or_else(|| OidcError::Payload("provider has no OIDC issuer".into()))?;
        let jwks_url = provider
            .jwks_url()
            .ok_or_else(|| OidcError::Payload("provider has no JWKS endpoint".into()))?;
        let jwks = transport.get_json_public(jwks_url, None).await?;
        Some(crate::id_token::validate_id_token(
            jwt,
            &jwks,
            issuer,
            &credentials.client_id,
            nonce,
            now_unix(),
        )?)
    } else {
        None
    };

    let identity = if provider.is_oidc_userinfo() {
        let userinfo = transport
            .get_json(provider.userinfo_url(), &token.access_token, None)
            .await?;
        resolve_google_identity(&userinfo)?
    } else {
        let accept = "application/vnd.github+json";
        let user = transport
            .get_json(provider.userinfo_url(), &token.access_token, Some(accept))
            .await?;
        let emails_url = provider
            .emails_url()
            .ok_or_else(|| OidcError::Payload("provider has no emails endpoint".into()))?;
        let emails = transport
            .get_json(emails_url, &token.access_token, Some(accept))
            .await?;
        resolve_github_identity(&user, &emails)?
    };

    // The signed token and the userinfo call must name the same
    // principal; a mismatch means one of the two responses did not
    // belong to this login.
    if let Some(claims) = &id_claims {
        if claims.sub != identity.subject {
            return Err(OidcError::Identity(
                "id_token subject does not match the userinfo subject".into(),
            ));
        }
    }

    if identity.provider != provider {
        return Err(OidcError::Payload(
            "identity provider mismatch after resolution".into(),
        ));
    }
    Ok(identity)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    // --- PKCE -----------------------------------------------------------

    /// RFC 7636 appendix B vector, method S256.
    #[test]
    fn pkce_s256_rfc_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = Pkce::challenge_for(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn pkce_generated_pair_is_consistent() {
        let pkce = Pkce::new();
        // 43 chars: base64url of 32 bytes, no padding.
        assert_eq!(pkce.verifier.len(), 43);
        // Base64url alphabet only (unreserved subset of RFC 7636).
        assert!(
            pkce.verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "verifier must only use base64url chars: {}",
            pkce.verifier
        );
        assert_eq!(pkce.challenge, Pkce::challenge_for(&pkce.verifier));
        // A fresh pair differs from a stored one.
        assert_ne!(Pkce::new().verifier, pkce.verifier);
    }

    #[test]
    fn state_tokens_are_43_chars_and_unique() {
        let a = generate_state();
        let b = generate_state();
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
    }

    // --- encoding ---------------------------------------------------------

    #[test]
    fn form_urlencode_escapes_everything_unsafe() {
        assert_eq!(form_urlencode("a b"), "a%20b");
        assert_eq!(form_urlencode("a+b"), "a%2Bb");
        assert_eq!(
            form_urlencode("http://127.0.0.1:8080/cb"),
            "http%3A%2F%2F127.0.0.1%3A8080%2Fcb"
        );
        assert_eq!(
            form_urlencode("openid email profile"),
            "openid%20email%20profile"
        );
        assert_eq!(
            form_urlencode("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn form_urldecode_roundtrips() {
        assert_eq!(form_urldecode("a%20b"), "a b");
        assert_eq!(form_urldecode("a+b"), "a b");
        assert_eq!(
            form_urldecode("http%3A%2F%2F127.0.0.1%3A8080%2Fcb"),
            "http://127.0.0.1:8080/cb"
        );
        // Malformed escapes decode literally (no panic).
        assert_eq!(form_urldecode("100%"), "100%");
        assert_eq!(form_urldecode("%ZZ"), "%ZZ");
    }

    // --- authorize URL ----------------------------------------------------

    #[test]
    fn authorize_url_google_carries_pkce() {
        let url = build_authorize_url(
            Provider::Google.authorize_url(),
            "client-id-1",
            "https://sov.example.com/api/v1/auth/oidc/callback",
            "state-1",
            Some("nonce-1"),
            Some("challenge-1"),
            Provider::Google.scopes(),
        );
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=client-id-1"));
        assert!(url.contains(
            format!(
                "redirect_uri={}",
                form_urlencode("https://sov.example.com/api/v1/auth/oidc/callback")
            )
            .as_str()
        ));
        assert!(url.contains("scope=openid%20email%20profile"));
        assert!(url.contains("state=state-1"));
        assert!(url.contains("nonce=nonce-1"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("code_challenge=challenge-1"));
    }

    #[test]
    fn authorize_url_github_has_no_challenge() {
        let url = build_authorize_url(
            Provider::GitHub.authorize_url(),
            "gh-id",
            "https://sov.example.com/api/v1/auth/oidc/callback",
            "state-2",
            None,
            None,
            Provider::GitHub.scopes(),
        );
        assert!(url.starts_with("https://github.com/login/oauth/authorize?"));
        assert!(url.contains("scope=read%3Auser%20user%3Aemail"));
        assert!(!url.contains("code_challenge"));
        assert!(!url.contains("nonce="));
    }

    // --- begin_login ------------------------------------------------------

    #[test]
    fn begin_login_google_builds_pkce_pending() {
        let creds = ClientCredentials {
            client_id: "g-id".into(),
            client_secret: "g-secret".into(),
        };
        let login = begin_login(Provider::Google, &creds, "https://sov.example.com/cb").unwrap();
        let pending = &login.pending;
        assert_eq!(pending.provider, Provider::Google);
        assert!(pending.pkce.is_some(), "google must use PKCE");
        assert_eq!(pending.redirect_uri, "https://sov.example.com/cb");
        assert!(pending.nonce.is_some(), "google must send a nonce");
        assert!(login.authorize_url.contains("code_challenge="));
        assert!(login.authorize_url.contains("nonce="));
    }

    #[test]
    fn begin_login_github_has_no_pkce() {
        let creds = ClientCredentials {
            client_id: "gh-id".into(),
            client_secret: "gh-secret".into(),
        };
        let login = begin_login(Provider::GitHub, &creds, "https://sov.example.com/cb").unwrap();
        assert!(login.pending.pkce.is_none());
        assert!(login.pending.nonce.is_none(), "github is not OIDC");
        assert!(!login.authorize_url.contains("code_challenge"));
    }

    #[test]
    fn begin_login_rejects_bad_inputs() {
        let creds = ClientCredentials {
            client_id: "id".into(),
            client_secret: "s".into(),
        };
        // Not an absolute URL.
        assert!(matches!(
            begin_login(Provider::Google, &creds, "/relative/path"),
            Err(OidcError::Payload(_))
        ));
        // Empty credentials.
        let empty = ClientCredentials {
            client_id: String::new(),
            client_secret: String::new(),
        };
        assert!(matches!(
            begin_login(Provider::GitHub, &empty, "https://x.test/cb"),
            Err(OidcError::NotConfigured("github"))
        ));
    }

    // --- config -----------------------------------------------------------

    #[test]
    fn config_requires_both_credential_vars() {
        let half = |k: &str| match k {
            "SOVEREIGN_OIDC_GOOGLE_CLIENT_ID" => Some("g-id".to_string()),
            _ => None,
        };
        assert!(Config::from_lookup(&half).google.is_none());

        let both = |k: &str| match k {
            "SOVEREIGN_OIDC_GOOGLE_CLIENT_ID" => Some("g-id".to_string()),
            "SOVEREIGN_OIDC_GOOGLE_CLIENT_SECRET" => Some("g-sec".to_string()),
            _ => None,
        };
        let cfg = Config::from_lookup(&both);
        assert_eq!(cfg.credentials(Provider::Google).unwrap().client_id, "g-id");
        assert!(matches!(
            cfg.credentials(Provider::GitHub),
            Err(OidcError::NotConfigured("github"))
        ));
    }

    // --- callback validation ------------------------------------------------

    #[test]
    fn callback_parses_encoded_params() {
        let p = CallbackParams::parse("code=a%20b&state=S%2FT&junk=1");
        assert_eq!(p.code.as_deref(), Some("a b"));
        assert_eq!(p.state, "S/T");
        assert!(p.error.is_none());
    }

    #[test]
    fn callback_with_error_param_is_rejected_before_state() {
        let p =
            CallbackParams::parse("error=access_denied&error_description=user%20aborted&state=st");
        let err = validate_callback(&p, "st").unwrap_err();
        assert!(
            err.to_string().contains("access_denied: user aborted"),
            "got {err}"
        );
    }

    #[test]
    fn callback_state_must_match_exactly() {
        let p = CallbackParams::parse("code=c&state=expected");
        validate_callback(&p, "expected").unwrap();

        // Wrong state.
        let p = CallbackParams::parse("code=c&state=Pexpected");
        assert!(matches!(
            validate_callback(&p, "expected"),
            Err(OidcError::BadState)
        ));

        // Missing state.
        let p = CallbackParams::parse("code=c");
        assert!(matches!(
            validate_callback(&p, "expected"),
            Err(OidcError::BadState)
        ));
    }

    #[test]
    fn callback_missing_code_is_rejected() {
        let p = CallbackParams::parse("state=expected");
        assert!(matches!(
            validate_callback(&p, "expected"),
            Err(OidcError::MissingCode)
        ));
        // Empty code is also missing.
        let p = CallbackParams::parse("state=expected&code=");
        assert!(matches!(
            validate_callback(&p, "expected"),
            Err(OidcError::MissingCode)
        ));
    }

    // --- token exchange -----------------------------------------------------

    #[test]
    fn token_exchange_form_has_pkce_for_google() {
        let creds = ClientCredentials {
            client_id: "id".into(),
            client_secret: "secret".into(),
        };
        let pkce = Pkce::new();
        let form = build_token_exchange(
            Provider::Google,
            &creds,
            "https://cb",
            "the-code",
            Some(&pkce),
        );
        assert!(form.contains(&("grant_type".into(), "authorization_code".into())));
        assert!(form.contains(&("code".into(), "the-code".into())));
        assert!(form.contains(&("client_secret".into(), "secret".into())));
        assert!(form.contains(&("code_verifier".into(), pkce.verifier.clone())));
    }

    #[test]
    fn token_exchange_form_github_has_no_verifier() {
        let creds = ClientCredentials {
            client_id: "id".into(),
            client_secret: "secret".into(),
        };
        let form = build_token_exchange(
            Provider::GitHub,
            &creds,
            "https://cb",
            "the-code",
            Some(&Pkce::new()),
        );
        assert!(!form.iter().any(|(k, _)| k == "code_verifier"));
    }

    #[test]
    fn parse_token_response_variants() {
        assert_eq!(
            parse_token_response(&json!({"access_token": "t1", "token_type": "Bearer"}))
                .unwrap()
                .access_token,
            "t1"
        );
        // Provider error payload.
        let e = parse_token_response(&json!({
            "error": "invalid_grant",
            "error_description": "code expired"
        }))
        .unwrap_err();
        assert!(
            e.to_string().contains("invalid_grant: code expired"),
            "got {e}"
        );
        // Shape problems.
        assert!(parse_token_response(&json!({"token_type": "Bearer"})).is_err());
        assert!(parse_token_response(&json!("not-an-object")).is_err());
        assert!(parse_token_response(&json!({"access_token": ""})).is_err());
    }

    // --- identity resolution --------------------------------------------------

    #[test]
    fn google_identity_happy_path() {
        let id = resolve_google_identity(&json!({
            "sub": "110858662416025",
            "email": "op@example.com",
            "email_verified": true,
            "name": "Op"
        }))
        .unwrap();
        assert_eq!(id.provider, Provider::Google);
        assert_eq!(id.subject, "110858662416025");
        assert_eq!(id.email, "op@example.com");
        assert!(id.email_verified);
        assert_eq!(id.subject_key(), "google:110858662416025");
    }

    #[test]
    fn google_identity_rejects_unverified_email() {
        let e = resolve_google_identity(&json!({
            "sub": "s1",
            "email": "op@example.com",
            "email_verified": false
        }))
        .unwrap_err();
        assert!(e.to_string().contains("not verified"), "got {e}");
    }

    #[test]
    fn google_identity_rejects_missing_fields() {
        assert!(
            resolve_google_identity(&json!({"email": "a@b.c", "email_verified": true})).is_err()
        );
        assert!(resolve_google_identity(&json!({"sub": "s"})).is_err());
        assert!(resolve_google_identity(&json!([])).is_err());
        // email_verified absent -> NOT assumed true.
        assert!(resolve_google_identity(&json!({"sub": "s", "email": "a@b.c"})).is_err());
    }

    #[test]
    fn github_identity_picks_verified_primary_email() {
        let id = resolve_github_identity(
            &json!({"id": 771_920, "login": "op", "email": "stale@example.com"}),
            &json!([
                {"email": "stale@example.com", "primary": false, "verified": true},
                {"email": "op@example.com", "primary": true, "verified": true}
            ]),
        )
        .unwrap();
        assert_eq!(id.provider, Provider::GitHub);
        assert_eq!(id.subject, "771920");
        // The VERIFIED primary wins over the profile email.
        assert_eq!(id.email, "op@example.com");
        assert_eq!(id.subject_key(), "github:771920");
    }

    #[test]
    fn github_identity_requires_a_verified_email() {
        // All unverified -> refuse.
        let e = resolve_github_identity(
            &json!({"id": 1}),
            &json!([{"email": "a@b.c", "primary": true, "verified": false}]),
        )
        .unwrap_err();
        assert!(e.to_string().contains("no verified email"), "got {e}");
        // Unverified primary but verified non-primary -> the verified one wins.
        let id = resolve_github_identity(
            &json!({"id": 1}),
            &json!([
                {"email": "a@b.c", "primary": true, "verified": false},
                {"email": "b@b.c", "primary": false, "verified": true}
            ]),
        )
        .unwrap();
        assert_eq!(id.email, "b@b.c");
        // No emails at all -> refuse.
        assert!(resolve_github_identity(&json!({"id": 1}), &json!([])).is_err());
    }

    // --- link decision ---------------------------------------------------------

    fn principal(id: &str, email: &str, subject: Option<&str>, disabled: bool) -> Principal {
        Principal {
            id: id.into(),
            email: email.into(),
            subject: subject.map(String::from),
            disabled,
        }
    }

    #[test]
    fn link_already_bound_and_enabled_logs_in() {
        let outcome = decide_link(
            Some(principal("u1", "op@example.com", Some("google:1"), false)),
            Some(principal("u1", "op@example.com", Some("google:1"), false)),
        );
        assert_eq!(outcome, LinkOutcome::Login);
    }

    #[test]
    fn link_bound_and_disabled_is_refused() {
        let outcome = decide_link(
            Some(principal("u1", "op@example.com", Some("google:1"), true)),
            None,
        );
        assert_eq!(outcome, LinkOutcome::Disabled);
    }

    #[test]
    fn link_unbound_email_match_binds() {
        let outcome = decide_link(None, Some(principal("u2", "op@example.com", None, false)));
        assert_eq!(outcome, LinkOutcome::Bind);
    }

    #[test]
    fn link_email_bound_to_other_subject_conflicts() {
        let outcome = decide_link(
            None,
            Some(principal("u2", "op@example.com", Some("github:9"), false)),
        );
        assert_eq!(outcome, LinkOutcome::EmailConflict);
    }

    #[test]
    fn link_email_disabled_and_no_account() {
        let outcome = decide_link(None, Some(principal("u3", "x@y.z", None, true)));
        assert_eq!(outcome, LinkOutcome::Disabled);
        // No hits at all.
        assert_eq!(decide_link(None, None), LinkOutcome::NoAccount);
    }

    // --- complete_login with a fake transport -----------------------------------

    const TEST_NONCE: &str = "nonce-1";

    #[derive(Default)]
    struct FakeTransport {
        token: Option<serde_json::Value>,
        userinfo: Option<serde_json::Value>,
        user: Option<serde_json::Value>,
        emails: Option<serde_json::Value>,
        fail_exchange: bool,
        /// When set, `post_form` signs an RS256 ID token whose `aud` is
        /// the client id in the exchange form, and `get_json` serves
        /// this key's JWKS.
        signer: Option<crate::test_id_token::TestSigner>,
        nonce: Option<String>,
    }

    impl FakeTransport {
        fn google(token: &str, userinfo: serde_json::Value) -> Self {
            FakeTransport {
                token: Some(json!({"access_token": token})),
                userinfo: Some(userinfo),
                signer: Some(crate::test_id_token::TestSigner::new("test-kid")),
                nonce: Some(TEST_NONCE.to_string()),
                ..Default::default()
            }
        }
        fn github(token: &str, user: serde_json::Value, emails: serde_json::Value) -> Self {
            FakeTransport {
                token: Some(json!({"access_token": token})),
                user: Some(user),
                emails: Some(emails),
                ..Default::default()
            }
        }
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
            if self.fail_exchange {
                return Err(OidcError::Exchange("fake transport failure".into()));
            }
            let mut token = self
                .token
                .clone()
                .ok_or_else(|| OidcError::Exchange("no token canned".into()))?;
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
                    .unwrap_or("sub")
                    .to_string();
                let now = epoch();
                let claims = json!({
                    "iss": "https://accounts.google.com",
                    "aud": client_id,
                    "sub": sub,
                    "nonce": self.nonce.clone().unwrap_or_default(),
                    "iat": now - 60,
                    "exp": now + 600,
                    "email": userinfo.get("email").cloned(),
                    "email_verified": userinfo.get("email_verified").cloned(),
                });
                token["id_token"] = json!(signer.sign(&claims));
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
                return self
                    .emails
                    .clone()
                    .ok_or_else(|| OidcError::Payload("no emails canned".into()));
            }
            self.userinfo
                .clone()
                .or(self.user.clone())
                .ok_or_else(|| OidcError::Payload(format!("no userinfo canned for {url}")))
        }
    }

    fn pending(provider: Provider) -> PendingLogin {
        PendingLogin {
            provider,
            state: "expected-state".into(),
            nonce: provider.uses_oidc().then(|| TEST_NONCE.to_string()),
            pkce: provider.uses_pkce().then(Pkce::new),
            redirect_uri: "https://sov.test/cb".into(),
            created_at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn complete_login_google_happy_path() {
        let transport = FakeTransport::google(
            "acc-1",
            json!({"sub": "g-sub-1", "email": "op@example.com", "email_verified": true}),
        );
        let params = CallbackParams::parse("state=expected-state&code=the-code");
        let identity = complete_login(
            &transport,
            &ClientCredentials {
                client_id: "id".into(),
                client_secret: "s".into(),
            },
            &pending(Provider::Google),
            &params,
        )
        .await
        .unwrap();
        assert_eq!(identity.subject_key(), "google:g-sub-1");
        assert_eq!(identity.email, "op@example.com");
    }

    #[tokio::test]
    async fn complete_login_github_happy_path() {
        let transport = FakeTransport::github(
            "acc-2",
            json!({"id": 42, "login": "op"}),
            json!([{"email": "op@example.com", "primary": true, "verified": true}]),
        );
        let params = CallbackParams::parse("state=expected-state&code=c");
        let identity = complete_login(
            &transport,
            &ClientCredentials {
                client_id: "id".into(),
                client_secret: "s".into(),
            },
            &pending(Provider::GitHub),
            &params,
        )
        .await
        .unwrap();
        assert_eq!(identity.subject_key(), "github:42");
    }

    #[tokio::test]
    async fn complete_login_bad_state_never_touches_the_provider() {
        let transport = FakeTransport {
            fail_exchange: true,
            ..Default::default()
        };
        let params = CallbackParams::parse("state=TAMPERED&code=c");
        let e = complete_login(
            &transport,
            &ClientCredentials {
                client_id: "i".into(),
                client_secret: "s".into(),
            },
            &pending(Provider::Google),
            &params,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, OidcError::BadState), "got {e}");
    }

    #[tokio::test]
    async fn complete_login_propagates_exchange_failure() {
        let mut transport = FakeTransport::google("t", json!({}));
        transport.fail_exchange = true;
        let params = CallbackParams::parse("state=expected-state&code=c");
        let e = complete_login(
            &transport,
            &ClientCredentials {
                client_id: "i".into(),
                client_secret: "s".into(),
            },
            &pending(Provider::Google),
            &params,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, OidcError::Exchange(_)), "got {e}");
    }

    #[tokio::test]
    async fn complete_login_rejects_unverified_identity() {
        let transport = FakeTransport::google(
            "acc-3",
            json!({"sub": "s", "email": "op@example.com", "email_verified": false}),
        );
        let params = CallbackParams::parse("state=expected-state&code=c");
        let e = complete_login(
            &transport,
            &ClientCredentials {
                client_id: "i".into(),
                client_secret: "s".into(),
            },
            &pending(Provider::Google),
            &params,
        )
        .await
        .unwrap_err();
        assert!(matches!(e, OidcError::Identity(_)), "got {e}");
    }

    // Arc<dyn OidcTransport> must be usable from the daemon state.
    #[test]
    fn transport_is_object_safe() {
        let t: Arc<dyn OidcTransport> = Arc::new(FakeTransport::default());
        assert!(Arc::strong_count(&t) == 1);
    }
}
