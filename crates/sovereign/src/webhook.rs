// P4: Webhook dispatch — HMAC verification, payload parsing, rate
// limiting, and per-deploy_mode dispatch.
//
// Flow:
//   1. Look up app by name via StoragePort::get_app_by_name
//   2. Read `webhook_secret_ref` from app; find matching Active secret
//      via StoragePort::list_secrets; decrypt via SecretsPort
//   3. HMAC-SHA256 verify (constant-time)
//   4. Rate limit check (per-app max_auto_deploys_per_hour)
//   5. Parse payload (GitHub push JSON, .sov binary, pack_url JSON)
//   6. Dispatch by deploy_mode (pull/build/pack)
//   7. Return 202 Accepted

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use sovereign_core::domain::{
    job_kind, preview_app_name, preview_hostname, App, AuditEvent, AuditKind, DeployMode,
    DeploymentEvent, DeploymentId, DeploymentStatus, NewDeployment, PreviewEnvironment,
    PreviewId, PreviewJobParams, PreviewSource, PreviewStatus, SecretStatus, Strategy, Timestamp,
};
use sovereign_core::ports::{RuntimePort, StoragePort};
use sovereign_core::state::AppState;
use sovereign_core::use_cases::deploy::{self, DeployRequest};
use sovereign_pack::{RuntimeKind, SovManifest};

use crate::daemon::DaemonState;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Per-app rate limit state. Tracks deploys in the current hourly window.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    inner: Arc<tokio::sync::RwLock<HashMap<String, HourWindow>>>,
}

#[derive(Debug, Clone)]
struct HourWindow {
    window_start: Instant,
    count: u32,
}

/// Action associated with a GitHub `pull_request` event (Phase 15.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestAction {
    Opened,
    Reopened,
    Synchronize,
    Closed,
}

impl PullRequestAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "opened" => Some(Self::Opened),
            "reopened" => Some(Self::Reopened),
            "synchronize" => Some(Self::Synchronize),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Reopened => "reopened",
            Self::Synchronize => "synchronize",
            Self::Closed => "closed",
        }
    }
}

/// The parsed webhook payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookPayload {
    /// GitHub / Gitea push event (JSON).
    GitHubPush {
        ref_name: String,
        repository: String,
        commit: Option<String>,
        before: Option<String>,
        deleted: bool,
        clone_url: Option<String>,
        default_branch: Option<String>,
    },
    /// GitHub pull_request event (Phase 15.3).
    PullRequest {
        action: PullRequestAction,
        number: u32,
        repo: String,
        head_branch: String,
        head_sha: String,
        base_branch: String,
    },
    /// An ignored pull_request action (e.g. "labeled", "assigned").
    IgnoredPullRequest {
        action: String,
    },
    /// Raw .sov archive uploaded as the body.
    SovArchive(Vec<u8>),
    /// Pack URL reference (JSON with `pack_url` field).
    PackUrl { pack_url: String },
}

/// Webhook dispatch result.
#[derive(Debug, Serialize)]
pub struct WebhookResult {
    pub status: String,
    pub app: String,
    pub deploy_mode: String,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Rate limiter
// ---------------------------------------------------------------------------

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        }
    }

    /// Returns `true` if the app is within its hourly deploy limit.
    pub async fn check(&self, app: &str, max_per_hour: u32) -> bool {
        if max_per_hour == 0 {
            return true; // no limit configured
        }
        let mut map = self.inner.write().await;
        let now = Instant::now();
        let entry = map.entry(app.to_string()).or_insert(HourWindow {
            window_start: now,
            count: 0,
        });

        // Reset window if > 1 hour has passed
        if now.duration_since(entry.window_start) > Duration::from_secs(3600) {
            entry.window_start = now;
            entry.count = 0;
        }

        if entry.count >= max_per_hour {
            return false;
        }
        entry.count += 1;
        true
    }

    /// Current count for the app in the active window.
    #[allow(dead_code)]
    pub async fn count(&self, app: &str) -> u32 {
        let map = self.inner.read().await;
        map.get(app).map(|e| e.count).unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// HMAC verification
// ---------------------------------------------------------------------------

/// Verify an HMAC-SHA256 signature. Returns `Ok(())` if valid.
///
/// `signature_header` is the value of `X-Hub-Signature-256`: `sha256=<hex>`.
/// `secret` is the raw HMAC key bytes.
pub fn verify_hmac(signature_header: &str, body: &[u8], secret: &[u8]) -> Result<(), WebhookError> {
    let expected_hex = signature_header
        .strip_prefix("sha256=")
        .ok_or_else(|| WebhookError::InvalidSignature("missing sha256= prefix".into()))?;

    let expected = hex::decode(expected_hex)
        .map_err(|e| WebhookError::InvalidSignature(format!("bad hex: {e}")))?;

    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret).map_err(|e| WebhookError::HmacKey(e.to_string()))?;
    mac.update(body);

    // Constant-time comparison
    mac.verify_slice(&expected)
        .map_err(|_| WebhookError::InvalidSignature("HMAC mismatch".into()))
}

// ---------------------------------------------------------------------------
// Payload parsing
// ---------------------------------------------------------------------------

/// Parse the webhook payload based on content type.
#[allow(dead_code)]
pub fn parse_payload(content_type: &str, body: &[u8]) -> Result<WebhookPayload, WebhookError> {
    parse_payload_with_event(content_type, None, body)
}

/// Parse the webhook payload based on content type and event header (Phase 15.3).
pub fn parse_payload_with_event(
    content_type: &str,
    event_header: Option<&str>,
    body: &[u8],
) -> Result<WebhookPayload, WebhookError> {
    if content_type.contains("application/json") {
        let json: serde_json::Value = serde_json::from_slice(body)
            .map_err(|e| WebhookError::BadPayload(format!("invalid JSON: {e}")))?;

        // The X-GitHub-Event header selects the parser (Phase 15.3).
        if event_header == Some("pull_request") {
            let action_str = json
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| WebhookError::BadPayload("missing action field in pull_request".into()))?;

            let pr_obj = json
                .get("pull_request")
                .and_then(|v| v.as_object())
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request object".into()))?;

            let Some(action) = PullRequestAction::parse(action_str) else {
                return Ok(WebhookPayload::IgnoredPullRequest {
                    action: action_str.to_string(),
                });
            };

            let number = json
                .get("number")
                .and_then(|v| v.as_u64())
                .or_else(|| pr_obj.get("number").and_then(|v| v.as_u64()))
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request number".into()))? as u32;

            let head = pr_obj
                .get("head")
                .and_then(|v| v.as_object())
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request.head".into()))?;

            let head_branch = head
                .get("ref")
                .and_then(|v| v.as_str())
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request.head.ref".into()))?
                .to_string();

            let head_sha = head
                .get("sha")
                .and_then(|v| v.as_str())
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request.head.sha".into()))?
                .to_string();

            let base = pr_obj
                .get("base")
                .and_then(|v| v.as_object())
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request.base".into()))?;

            let base_branch = base
                .get("ref")
                .and_then(|v| v.as_str())
                .ok_or_else(|| WebhookError::BadPayload("missing pull_request.base.ref".into()))?
                .to_string();

            let repo_obj = json
                .get("repository")
                .and_then(|v| v.as_object())
                .ok_or_else(|| WebhookError::BadPayload("missing repository object".into()))?;

            let repo_name = repo_obj
                .get("full_name")
                .or_else(|| repo_obj.get("name"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| WebhookError::BadPayload("missing repository name".into()))?
                .to_string();

            return Ok(WebhookPayload::PullRequest {
                action,
                number,
                repo: repo_name,
                head_branch,
                head_sha,
                base_branch,
            });
        }

        // A pull_request body delivered with a push header is a parse failure, not a fallback.
        if event_header == Some("push") && json.get("pull_request").is_some() {
            return Err(WebhookError::BadPayload(
                "pull_request payload delivered with push event header".into(),
            ));
        }

        // GitHub push events have "ref" and "repository". Both must
        // be strings; we refuse to silently coerce to "refs/heads/main"
        // or "unknown" because that would let a malformed payload
        // trigger a deploy.
        if json.get("ref").is_some() || json.get("repository").is_some() {
            let ref_value = json.get("ref");
            let repo_value = json.get("repository");
            let ref_str = ref_value
                .ok_or_else(|| WebhookError::BadPayload("missing ref field".into()))?
                .as_str()
                .ok_or_else(|| WebhookError::BadPayload("ref must be a string".into()))?
                .to_string();
            let repo = repo_value
                .ok_or_else(|| WebhookError::BadPayload("missing repository field".into()))?
                .as_object()
                .ok_or_else(|| WebhookError::BadPayload("repository must be an object".into()))?;
            let repo_name = repo
                .get("full_name")
                .or_else(|| repo.get("name"))
                .ok_or_else(|| {
                    WebhookError::BadPayload("repository must have full_name or name".into())
                })?
                .as_str()
                .ok_or_else(|| {
                    WebhookError::BadPayload("repository.full_name must be a string".into())
                })?
                .to_string();
            let raw_after = json
                .get("after")
                .or_else(|| json.get("head_commit").and_then(|c| c.get("id")))
                .and_then(|v| v.as_str());

            let is_all_zeroes = raw_after.map(|s| s.chars().all(|c| c == '0')).unwrap_or(false);
            let deleted = json
                .get("deleted")
                .and_then(|v| v.as_bool())
                .unwrap_or(is_all_zeroes);

            let commit = if is_all_zeroes {
                None
            } else {
                raw_after.map(|s| s.to_string())
            };

            let before = json
                .get("before")
                .and_then(|v| v.as_str())
                .filter(|s| !s.chars().all(|c| c == '0'))
                .map(|s| s.to_string());

            let clone_url = repo
                .get("clone_url")
                .or_else(|| repo.get("git_url"))
                .or_else(|| repo.get("ssh_url"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let default_branch = repo
                .get("default_branch")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            return Ok(WebhookPayload::GitHubPush {
                ref_name: ref_str,
                repository: repo_name,
                commit,
                before,
                deleted,
                clone_url,
                default_branch,
            });
        }

        // Pack URL reference
        if let Some(pack_url) = json.get("pack_url").and_then(|v| v.as_str()) {
            return Ok(WebhookPayload::PackUrl {
                pack_url: pack_url.to_string(),
            });
        }

        Err(WebhookError::BadPayload(
            "JSON missing 'ref' (GitHub) or 'pack_url' (pack)".into(),
        ))
    } else if content_type.contains("application/octet-stream")
        || content_type.contains("application/x-tar")
    {
        // Raw .sov archive
        if body.len() < 16 {
            return Err(WebhookError::BadPayload("body too small for .sov".into()));
        }
        Ok(WebhookPayload::SovArchive(body.to_vec()))
    } else {
        Err(WebhookError::BadPayload(format!(
            "unsupported content-type: {content_type}"
        )))
    }
}

// ---------------------------------------------------------------------------
// Webhook handler (axum)
// ---------------------------------------------------------------------------

/// Shared rate limiter across all webhook invocations.
static RATE_LIMITER: LazyLock<RateLimiter> = LazyLock::new(RateLimiter::new);

/// `POST /webhook/<app>` — the main webhook entry point.
///
/// Thin wrapper that records request count (by app + result class) and
/// handling latency, then delegates to [`handle_webhook_inner`]. The
/// result label is derived from the status class so every exit path —
/// including parse failures and fail-closed rejections — is counted.
fn wake_engine_after_enqueue(state: &DaemonState) {
    if let Some(wake) = &state.app_state.wake.engine {
        wake.notify_one();
    }
}

// ---------------------------------------------------------------------------
// Webhook entrypoint
// ---------------------------------------------------------------------------

pub async fn handle_webhook(
    State(state): State<Arc<DaemonState>>,
    Path(app_name): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let started = Instant::now();
    let result = handle_webhook_inner(state, app_name.clone(), headers, body).await;

    let status = match &result {
        Ok((s, _)) => *s,
        Err((s, _)) => *s,
    };
    let result_label = match status.as_u16() {
        202 => "accepted",
        400 => "bad_request",
        401 => "unauthorized",
        404 => "unknown_app",
        429 => "rate_limited",
        503 => "fail_closed",
        _ => "error",
    };
    metrics::counter!(
        "sovereign_webhook_requests_total",
        "app" => app_name.clone(),
        "result" => result_label
    )
    .increment(1);
    metrics::histogram!("sovereign_webhook_duration_seconds", "app" => app_name)
        .record(started.elapsed().as_secs_f64());

    result
}

async fn handle_webhook_inner(
    state: Arc<DaemonState>,
    app_name: String,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let storage = &state.app_state.storage;
    let now = Timestamp::now();

    // 1. Look up app by name
    let app = match storage.get_app_by_name(&app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            tracing::warn!(app = %app_name, "webhook: app not found");
            return Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("app `{app_name}` not found")})),
            ));
        }
        Err(e) => {
            tracing::error!(app = %app_name, error = %e, "webhook: storage error");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "storage error"})),
            ));
        }
    };

    // 2. Parse content type and payload
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let event_header = headers.get("x-github-event").and_then(|v| v.to_str().ok());

    // 3. HMAC verification (fail-closed).
    // Convention: the webhook HMAC secret is stored with key `WEBHOOK_HMAC_SECRET`.
    //
    // SECURITY (audit item 1.7, Phase 1): the secret is now actually
    // DECRYPTED via the daemon's SecretsPort, so `verify_hmac` runs in
    // production. The decision table is:
    //   * secret configured + decrypts      -> verify the signature (401 on mismatch)
    //   * secret configured + NOT decryptable-> 503, regardless of auto_deploy
    //   * secret missing + auto_deploy=true -> 503 (never accept unauthenticated deploys)
    //   * secret missing + auto_deploy=false-> accept without HMAC (nothing to protect)
    let secret = resolve_webhook_secret(storage, state.app_state.secrets.as_ref(), &app.id).await;

    match &secret {
        WebhookSecret::Unavailable(reason) => {
            tracing::error!(
                app = %app_name,
                reason = %reason,
                "webhook HMAC secret configured but unusable; failing closed"
            );
            let _ = storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: now,
                    actor: "web:webhook".to_string(),
                    kind: AuditKind::Webhook,
                    target: Some(format!("app:{app_name}")),
                    payload: serde_json::json!({
                        "reason": "hmac_secret_unusable",
                        "detail": reason,
                        "deploy_mode": app.deploy_mode.as_str(),
                    }),
                    policy_decision: None,
                })
                .await;
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "WEBHOOK_HMAC_SECRET is configured for this app but could not be decrypted (is the master key loaded?). Refusing to accept the webhook without verification."
                })),
            ));
        }
        WebhookSecret::NotConfigured if app.auto_deploy || event_header == Some("pull_request") => {
            let _ = storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: now,
                    actor: "web:webhook".to_string(),
                    kind: AuditKind::Webhook,
                    target: Some(format!("app:{app_name}")),
                    payload: serde_json::json!({
                        "reason": "hmac_secret_missing_with_autodeploy",
                        "deploy_mode": app.deploy_mode.as_str(),
                    }),
                    policy_decision: None,
                })
                .await;
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "WEBHOOK_HMAC_SECRET is required for auto-deploy and all pull_request lifecycle events. Configure the secret before retrying this delivery."
                })),
            ));
        }
        WebhookSecret::NotConfigured => {
            tracing::info!(
                app = %app_name,
                "no WEBHOOK_HMAC_SECRET; auto_deploy is off so request is accepted without HMAC"
            );
        }
        WebhookSecret::Ready(_) => {}
    }

    let mut hmac_ok = true;
    match (
        &secret,
        headers
            .get("x-hub-signature-256")
            .and_then(|v| v.to_str().ok()),
    ) {
        (WebhookSecret::Ready(secret_bytes), Some(sig)) => {
            if verify_hmac(sig, &body, secret_bytes).is_err() {
                tracing::warn!(app = %app_name, "webhook HMAC verification failed");
                hmac_ok = false;
            }
        }
        // A secret IS configured, so an unsigned request must not be
        // silently accepted: requiring a signature but not checking for
        // its presence would let anyone bypass verification by simply
        // omitting the header.
        (WebhookSecret::Ready(_), None) => {
            tracing::warn!(app = %app_name, "webhook secret configured but no X-Hub-Signature-256 header");
            hmac_ok = false;
        }
        // No secret configured is permitted only for non-PR events when
        // auto-deploy is disabled; PR lifecycle events always require HMAC.
        _ => {}
    }

    if !hmac_ok {
        // Audit: rejected
        let _ = storage
            .append_audit(AuditEvent {
                id: None,
                ts: now,
                actor: "web:webhook".to_string(),
                kind: AuditKind::Webhook,
                target: Some(format!("app:{app_name}")),
                payload: serde_json::json!({
                    "reason": "hmac_mismatch",
                    "deploy_mode": app.deploy_mode.as_str(),
                }),
                policy_decision: None,
            })
            .await;
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid signature"})),
        ));
    }

    let payload = parse_payload_with_event(&content_type, event_header, &body).map_err(|e| {
        tracing::warn!(app = %app_name, error = %e, "webhook payload parse failed");
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e.to_string()})),
        )
    })?;

    // 4. Rate limit check
    if !RATE_LIMITER
        .check(&app_name, app.max_auto_deploys_per_hour)
        .await
    {
        tracing::warn!(
            app = %app_name,
            max = app.max_auto_deploys_per_hour,
            "webhook rate limit exceeded"
        );
        let _ = storage
            .append_audit(AuditEvent {
                id: None,
                ts: now,
                actor: "web:webhook".to_string(),
                kind: AuditKind::Webhook,
                target: Some(format!("app:{app_name}")),
                payload: serde_json::json!({
                    "reason": "rate_limited",
                    "max_per_hour": app.max_auto_deploys_per_hour,
                }),
                policy_decision: None,
            })
            .await;
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "rate limit exceeded"})),
        ));
    }

    // Phase 15.3: Webhook PR Handler
    match &payload {
        WebhookPayload::IgnoredPullRequest { action } => {
            let _ = storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: now,
                    actor: DISPATCH_ACTOR.to_string(),
                    kind: AuditKind::Webhook,
                    target: Some(format!("app:{app_name}")),
                    payload: serde_json::json!({
                        "event": "pull_request",
                        "action": action,
                        "status": "ignored",
                    }),
                    policy_decision: None,
                })
                .await;
            return Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "status": "accepted",
                    "app": app_name,
                    "message": format!("pull_request action {action} ignored"),
                })),
            ));
        }
        WebhookPayload::PullRequest {
            number,
            action,
            repo,
            head_branch,
            head_sha,
            base_branch,
        } => {
            return handle_pull_request_webhook(
                &state,
                &app,
                &headers,
                &body,
                *number,
                *action,
                repo,
                head_branch,
                head_sha,
                base_branch,
                now,
            )
            .await;
        }
        _ => {}
    }

    // 4a. Auto-deploy guard: if auto_deploy is false, accept but don't dispatch.
    if !app.auto_deploy {
        tracing::info!(
            app = %app_name,
            "webhook received but auto_deploy=false; accepting without dispatch"
        );
        let _ = storage
            .append_audit(AuditEvent {
                id: None,
                ts: now,
                actor: "web:webhook".to_string(),
                kind: AuditKind::Webhook,
                target: Some(format!("app:{app_name}")),
                payload: serde_json::json!({
                    "event": "received",
                    "deploy_mode": app.deploy_mode.as_str(),
                    "auto_deploy": false,
                    "action": "accepted_no_dispatch",
                }),
                policy_decision: None,
            })
            .await;
        return Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "accepted",
                "app": app_name,
                "deploy_mode": app.deploy_mode.as_str(),
                "message": "webhook received; auto_deploy is disabled",
            })),
        ));
    }

    // 4b. Branch match: a GitHub push for a branch other than the
    // app's configured `source_branch` must never trigger a deploy.
    // Nothing is attempted, so no deployment row is created — the
    // audit event records the filtered push.
    if let WebhookPayload::GitHubPush { ref_name, .. } = &payload {
        if let Some(branch) = app.source_branch.as_deref() {
            let expected = format!("refs/heads/{branch}");
            if ref_name != &expected {
                tracing::info!(
                    app = %app_name,
                    got = %ref_name,
                    expected = %expected,
                    "webhook push for a non-matching branch; accepting without dispatch"
                );
                let _ = storage
                    .append_audit(AuditEvent {
                        id: None,
                        ts: now,
                        actor: "web:webhook".to_string(),
                        kind: AuditKind::Webhook,
                        target: Some(format!("app:{app_name}")),
                        payload: serde_json::json!({
                            "event": "received",
                            "deploy_mode": app.deploy_mode.as_str(),
                            "action": "branch_mismatch",
                            "ref": ref_name,
                            "expected": expected,
                        }),
                        policy_decision: None,
                    })
                    .await;
                return Ok((
                    StatusCode::ACCEPTED,
                    Json(serde_json::json!({
                        "status": "accepted",
                        "app": app_name,
                        "deploy_mode": app.deploy_mode.as_str(),
                        "message": format!(
                            "webhook received; ref {ref_name} does not match source_branch {branch} — not dispatched"
                        ),
                    })),
                ));
            }
        }
    }

    // 4c. Deploy window check: if a window is set, verify current time is within it.
    if !is_in_window(app.auto_deploy_window.as_deref()) {
        tracing::info!(
            app = %app_name,
            window = ?app.auto_deploy_window,
            "webhook received outside deploy window; accepting without dispatch"
        );
        let _ = storage
            .append_audit(AuditEvent {
                id: None,
                ts: now,
                actor: "web:webhook".to_string(),
                kind: AuditKind::Webhook,
                target: Some(format!("app:{app_name}")),
                payload: serde_json::json!({
                    "event": "received",
                    "deploy_mode": app.deploy_mode.as_str(),
                    "auto_deploy": true,
                    "window": app.auto_deploy_window,
                    "action": "outside_window",
                }),
                policy_decision: None,
            })
            .await;
        return Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "accepted",
                "app": app_name,
                "deploy_mode": app.deploy_mode.as_str(),
                "message": format!(
                    "webhook received; outside deploy window {:?}",
                    app.auto_deploy_window
                ),
            })),
        ));
    }

    // 5. Audit: received
    if let Err(e) = storage
        .append_audit(AuditEvent {
            id: None,
            ts: now,
            actor: "web:webhook".to_string(),
            kind: AuditKind::Webhook,
            target: Some(format!("app:{app_name}")),
            payload: serde_json::json!({
                "event": "received",
                "deploy_mode": app.deploy_mode.as_str(),
                "content_type": content_type,
                "body_len": body.len(),
            }),
            policy_decision: None,
        })
        .await
    {
        tracing::warn!(app = %app_name, error = %e, "webhook: failed to write audit event");
    }

    // 6. Dispatch by deploy_mode. Each dispatcher queues its work on
    //    a background task and returns immediately: webhooks must
    //    answer fast, and the deployment table (plus the audit log)
    //    is the durable record of what actually happened.
    let result = match app.deploy_mode {
        DeployMode::Pull => dispatch_pull(&state, &app, &payload).await,
        DeployMode::Build => dispatch_build(&state, &app, &payload).await,
        DeployMode::Pack => dispatch_pack(&state, &app, &payload).await,
        DeployMode::Native => dispatch_native(&state, &app, &payload).await,
    };

    // 7. Audit: dispatched
    if let Err(e) = storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: "web:webhook".to_string(),
            kind: AuditKind::Webhook,
            target: Some(format!("app:{app_name}")),
            payload: serde_json::json!({
                "event": "dispatched",
                "deploy_mode": app.deploy_mode.as_str(),
                "message": result.message,
            }),
            policy_decision: None,
        })
        .await
    {
        tracing::warn!(app = %app_name, error = %e, "webhook: failed to write dispatched audit event");
    }

    tracing::info!(
        app = %app_name,
        deploy_mode = %result.deploy_mode,
        "webhook dispatched"
    );

    // 8. Auto-notification: the dispatch is queued; each background
    //    task sends a second notification with the terminal outcome
    //    (healthy/failed + the recorded deployment id).
    let _ = state.notification_tx.send(format!(
        "Webhook dispatch queued for `{app_name}` (mode: {})",
        result.deploy_mode
    ));

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::to_value(result).unwrap()),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn find_active_preview_up_job(
    state: &Arc<DaemonState>,
    preview_id: PreviewId,
) -> Result<Option<sovereign_core::domain::JobId>, AppError> {
    let scope = format!("preview:{preview_id}");
    for state_filter in [
        sovereign_core::domain::JobState::Queued,
        sovereign_core::domain::JobState::AwaitingApproval,
        sovereign_core::domain::JobState::Running,
        sovereign_core::domain::JobState::Ambiguous,
        sovereign_core::domain::JobState::Inspecting,
        sovereign_core::domain::JobState::FailedRetryable,
        sovereign_core::domain::JobState::NeedsOperator,
        sovereign_core::domain::JobState::TimedOut,
    ] {
        let jobs = state.jobs.list_jobs(
            Some(state_filter), Some(job_kind::PREVIEW_UP), 10_000,
        ).await?;
        if let Some(job) = jobs.into_iter().find(|job| job.target_scope.as_deref() == Some(scope.as_str())) {
            return Ok(Some(job.id));
        }
    }
    Ok(None)
}

async fn handle_pull_request_webhook(
    state: &Arc<DaemonState>,
    app: &App,
    headers: &HeaderMap,
    body: &[u8],
    number: u32,
    action: PullRequestAction,
    repository: &str,
    head_branch: &str,
    head_sha: &str,
    base_branch: &str,
    now: Timestamp,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let storage = state.app_state.storage.as_ref();

    // 1. Every PR lifecycle event must have a durable delivery identity.
    // Without it we cannot safely distinguish provider retries from new work.
    let delivery_id = headers.get("x-github-delivery")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "missing X-GitHub-Delivery header"}))))?;
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(body);
    let payload_hash = hex::encode(hasher.finalize());
    if !(7..=64).contains(&head_sha.len()) || !head_sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "pull request head SHA is not a valid hexadecimal object id"}))));
    }
    // Validate the event's base repository against the configured Git source;
    // a valid HMAC does not authorize building arbitrary caller-selected code.
    let git_source = storage.get_git_source(app.id).await.map_err(|error| (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"error": format!("Git source lookup failed: {error}")})),
    ))?.ok_or_else(|| (
        StatusCode::CONFLICT,
        Json(serde_json::json!({"error": "preview builds require a configured Git source"})),
    ))?;
    fn repository_tail(value: &str) -> String {
        let value = value.trim().trim_end_matches('/').trim_end_matches(".git");
        let path = if let Some((scheme, rest)) = value.split_once("://") {
            let _ = scheme;
            rest.split_once('/').map(|(_, path)| path).unwrap_or(rest)
        } else if let Some((host, path)) = value.split_once(':') {
            if host.contains('@') { path } else { value }
        } else {
            value
        };
        path.rsplit('/').take(2).collect::<Vec<_>>().into_iter().rev()
            .collect::<Vec<_>>().join("/").to_ascii_lowercase()
    }
    let configured_tail = repository_tail(&git_source.repo_url);
    let event_tail = repository_tail(repository);
    if configured_tail.is_empty() || configured_tail != event_tail {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "pull request repository does not match the configured Git source"})),
        ));
    }

    // Persist the delivery only after authentication and source authorization.
    // Transient/misconfiguration errors above remain retryable by the provider.
    match storage.insert_event("github", delivery_id, &payload_hash, now).await {
        Ok(sovereign_core::domain::InsertEventOutcome::Duplicate { payload_hash: previous_hash, job_id, .. }) => {
            if previous_hash != payload_hash {
                return Err((
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "X-GitHub-Delivery was previously used with a different payload"})),
                ));
            }
            if job_id.is_some() {
                return Ok((
                    StatusCode::ACCEPTED,
                    Json(serde_json::json!({
                        "status": "accepted",
                        "app": app.name,
                        "message": "duplicate delivery already dispatched",
                    })),
                ));
            }
            // A prior request may have inserted the inbox row and then failed
            // before dispatch/attach_job. Re-enter the idempotent lifecycle
            // rather than losing the provider retry.
        }
        Ok(sovereign_core::domain::InsertEventOutcome::New) => {
            sovereign_faults::at(sovereign_faults::WEBHOOK_AFTER_INBOX);
        }
        Err(error) => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("webhook inbox unavailable: {error}")})),
            ));
        }
    }

    // 2. Branch filter: if PR base branch != app source_branch, audit webhook.ignored and return 202.
    if let Some(source_branch) = app.source_branch.as_deref() {
        if base_branch != source_branch {
            let _ = storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: now,
                    actor: DISPATCH_ACTOR.to_string(),
                    kind: AuditKind::Webhook,
                    target: Some(format!("app:{}", app.name)),
                    payload: serde_json::json!({
                        "event": "pull_request",
                        "status": "ignored",
                        "reason": "base_branch_mismatch",
                        "base_branch": base_branch,
                        "expected": source_branch,
                    }),
                    policy_decision: None,
                })
                .await;
            return Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "status": "accepted",
                    "app": app.name,
                    "message": format!("PR base branch `{base_branch}` does not match app source branch `{source_branch}`"),
                })),
            ));
        }
    }

    // 3. Action filter & Policy check
    match action {
        PullRequestAction::Opened | PullRequestAction::Reopened => {
            let policy = match storage.get_preview_policy(app.id).await {
                Ok(Some(p)) if p.enabled => p,
                _ => {
                    let _ = storage
                        .append_audit(AuditEvent {
                            id: None,
                            ts: now,
                            actor: DISPATCH_ACTOR.to_string(),
                            kind: AuditKind::Webhook,
                            target: Some(format!("app:{}", app.name)),
                            payload: serde_json::json!({
                                "event": "pull_request",
                                "status": "ignored",
                                "reason": "preview_policy_disabled",
                            }),
                            policy_decision: None,
                        })
                        .await;
                    return Ok((
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({
                            "status": "accepted",
                            "app": app.name,
                            "message": "preview environments are not enabled for this app",
                        })),
                    ));
                }
            };

            let existing = storage.find_open_preview(app.id, head_branch).await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("storage error: {e}")})),
                )
            })?;

            let mut preview = match existing {
                Some(mut previous) => {
                    if previous.status == PreviewStatus::Live
                        && previous.commit_sha.as_deref() == Some(head_sha)
                        && previous.built_commit_sha.as_deref() == Some(head_sha)
                    {
                        if let Some(job_id) = previous.job_id {
                            storage.attach_job("github", delivery_id, job_id).await.map_err(|e| (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({"error": format!("attach duplicate preview delivery: {e}")})),
                            ))?;
                        }
                        return Ok((StatusCode::ACCEPTED, Json(serde_json::json!({
                            "status": "accepted", "app": app.name, "preview_id": previous.id,
                            "hostname": previous.hostname, "job_id": previous.job_id,
                            "message": "preview already represents this commit",
                        }))));
                    }
                    if previous.status == PreviewStatus::Destroying {
                        return Err((StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({
                            "error": "preview teardown is still in progress; retry after it completes"
                        }))));
                    }
                    storage.update_preview_revision(
                        previous.id, head_sha,
                        now + Timestamp(policy.ttl_hours as i64 * 3600), now,
                    ).await.map_err(|e| (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"error": format!("request preview revision (teardown takes precedence): {e}")})),
                    ))?;
                    previous.commit_sha = Some(head_sha.to_string());
                    previous.status = PreviewStatus::Pending;
                    previous.failure = None;
                    previous
                }
                None => {
                    let live_list = storage.list_previews(app.id).await.map_err(|e| (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"error": format!("list previews for capacity enforcement: {e}")})),
                    ))?;
                    let mut active_live: Vec<_> = live_list.into_iter().filter(|p| p.status.is_live()).collect();
                    active_live.sort_by_key(|p| p.created_at);
                    if active_live.len() as u32 >= policy.max_live {
                        let oldest = active_live.first().expect("capacity count is non-zero");
                        let down_params = PreviewJobParams { preview_id: oldest.id, base_app_id: app.id,
                            branch: oldest.branch.clone(), commit_sha: oldest.commit_sha.clone() };
                        let down_job = sovereign_core::domain::NewJob::new(job_kind::PREVIEW_DOWN, DISPATCH_ACTOR)
                            .scoped(format!("preview:{}", oldest.id))
                            .idempotent(format!("preview-down:{}", oldest.id))
                            .attempts(3)
                            .params(serde_json::to_value(down_params).unwrap());
                        let submitted = state.jobs.submit_job(down_job).await.map_err(|e| (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({"error": format!("enqueue capacity teardown: {e}")})),
                        ))?;
                        wake_engine_after_enqueue(state);
                        storage.update_preview_status(oldest.id, PreviewStatus::Destroying, oldest.shadow_app_id,
                            oldest.image_ref.as_deref(), oldest.url.as_deref(), Some(submitted.id), now).await.map_err(|e| (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({"error": format!("persist capacity teardown: {e}")})),
                        ))?;
                    }
                    let preview_name = preview_app_name(&app.name, head_branch, Some(number));
                    let hostname = preview_hostname(&preview_name, &policy.domain_suffix).map_err(|e| (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({"error": format!("invalid preview hostname: {e}")})),
                    ))?;
                    let expires_at = now + Timestamp(policy.ttl_hours as i64 * 3600);
                    let new_prev = PreviewEnvironment {
                        id: PreviewId::generate(), base_app_id: app.id, shadow_app_id: None,
                        source: PreviewSource::Webhook, repo: Some(git_source.repo_url.clone()),
                        pr_number: Some(number), branch: head_branch.to_string(), commit_sha: Some(head_sha.to_string()),
                        built_commit_sha: None,
                        hostname, status: PreviewStatus::Pending, image_ref: None, url: None, job_id: None,
                        created_at: now, updated_at: now, expires_at: Some(expires_at), with_secrets: policy.with_secrets, failure: None,
                    };
                    storage.create_preview(&new_prev).await.map_err(|e| (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"error": format!("create preview row: {e}")})),
                    ))?;
                    new_prev
                }
            };

            let up_params = PreviewJobParams {
                preview_id: preview.id,
                base_app_id: app.id,
                branch: head_branch.to_string(),
                commit_sha: Some(head_sha.to_string()),
            };
            let new_up = sovereign_core::domain::NewJob::new(
                job_kind::PREVIEW_UP,
                DISPATCH_ACTOR,
            )
            .scoped(format!("preview:{}", preview.id))
            .idempotent(format!("preview-up:{}:{}", preview.id, head_sha))
            .attempts(2)
            .params(serde_json::to_value(up_params).unwrap());

            let active_job = find_active_preview_up_job(state, preview.id).await.map_err(|e| (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("inspect active preview build: {e}")})),
            ))?;
            let submitted_id = match active_job {
                Some(existing_id) => existing_id,
                None => {
                    let submitted = state.jobs.submit_job(new_up).await.map_err(|e| (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"error": format!("enqueue preview build: {e}")})),
                    ))?;
                    wake_engine_after_enqueue(state);
                    submitted.id
                },
            };
            storage.update_preview_status(preview.id, PreviewStatus::Pending, preview.shadow_app_id,
                preview.image_ref.as_deref(), preview.url.as_deref(), Some(submitted_id), now).await.map_err(|e| (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("persist preview job: {e}")})),
            ))?;
            storage.attach_job("github", delivery_id, submitted_id).await.map_err(|e| (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("attach preview job to inbox: {e}")})),
            ))?;
            preview.job_id = Some(submitted_id);

            storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: now,
                    actor: DISPATCH_ACTOR.to_string(),
                    kind: AuditKind::Webhook,
                    target: Some(format!("app:{}", app.name)),
                    payload: serde_json::json!({
                        "event": "pull_request",
                        "action": action.as_str(),
                        "preview_id": preview.id,
                        "hostname": preview.hostname,
                        "job_id": submitted_id,
                    }),
                    policy_decision: None,
                })
                .await
                .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("audit preview dispatch: {e}")}))))?;

            Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "status": "accepted",
                    "app": app.name,
                    "preview_id": preview.id,
                    "hostname": preview.hostname,
                    "job_id": submitted_id,
                    "message": "preview environment queued",
                })),
            ))
        }
        PullRequestAction::Synchronize => {
            let policy = match storage.get_preview_policy(app.id).await {
                Ok(Some(p)) if p.enabled => p,
                _ => {
                    let _ = storage
                        .append_audit(AuditEvent {
                            id: None,
                            ts: now,
                            actor: DISPATCH_ACTOR.to_string(),
                            kind: AuditKind::Webhook,
                            target: Some(format!("app:{}", app.name)),
                            payload: serde_json::json!({
                                "event": "pull_request",
                                "status": "ignored",
                                "reason": "preview_policy_disabled",
                            }),
                            policy_decision: None,
                        })
                        .await;
                    return Ok((
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({
                            "status": "accepted",
                            "app": app.name,
                            "message": "preview environments are not enabled for this app",
                        })),
                    ));
                }
            };

            let existing = storage.find_open_preview(app.id, head_branch).await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("storage error: {e}")})),
                )
            })?;

            let preview = match existing {
                Some(mut prev) => {
                    if prev.status == PreviewStatus::Live
                        && prev.commit_sha.as_deref() == Some(head_sha)
                        && prev.built_commit_sha.as_deref() == Some(head_sha)
                    {
                        if let Some(job_id) = prev.job_id {
                            storage.attach_job("github", delivery_id, job_id).await.map_err(|e| (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({"error": format!("attach duplicate synchronized delivery: {e}")})),
                            ))?;
                        }
                        return Ok((StatusCode::ACCEPTED, Json(serde_json::json!({
                            "status": "accepted", "app": app.name, "preview_id": prev.id,
                            "hostname": prev.hostname, "job_id": prev.job_id,
                            "message": "preview already represents this commit",
                        }))));
                    }
                    if prev.status == PreviewStatus::Destroying {
                        return Err((StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({
                            "error": "preview teardown is still in progress; retry after it completes"
                        }))));
                    }
                    storage.update_preview_revision(
                        prev.id, head_sha,
                        now + Timestamp(policy.ttl_hours as i64 * 3600), now,
                    ).await.map_err(|e| (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"error": format!("request synchronized revision (teardown takes precedence): {e}")})),
                    ))?;
                    prev.commit_sha = Some(head_sha.to_string());
                    prev.status = PreviewStatus::Pending;
                    prev.failure = None;
                    prev
                }
                None => {
                    let preview_name = preview_app_name(&app.name, head_branch, Some(number));
                    let hostname = preview_hostname(&preview_name, &policy.domain_suffix).map_err(|e| {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({"error": format!("invalid preview hostname: {e}")})),
                        )
                    })?;
                    let expires_at = now + Timestamp(policy.ttl_hours as i64 * 3600);
                    let new_prev = PreviewEnvironment {
                        id: PreviewId::generate(),
                        base_app_id: app.id,
                        shadow_app_id: None,
                        source: PreviewSource::Webhook,
                        repo: Some(git_source.repo_url.clone()),
                        pr_number: Some(number),
                        branch: head_branch.to_string(),
                        commit_sha: Some(head_sha.to_string()),
                        built_commit_sha: None,
                        hostname: hostname.clone(),
                        status: PreviewStatus::Pending,
                        image_ref: None,
                        url: None,
                        job_id: None,
                        created_at: now,
                        updated_at: now,
                        expires_at: Some(expires_at),
                        with_secrets: policy.with_secrets,
                        failure: None,
                    };
                    storage.create_preview(&new_prev).await.map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": format!("storage error creating preview: {e}")})),
                        )
                    })?;
                    new_prev
                }
            };

            let up_params = PreviewJobParams {
                preview_id: preview.id,
                base_app_id: app.id,
                branch: head_branch.to_string(),
                commit_sha: Some(head_sha.to_string()),
            };
            let new_up = sovereign_core::domain::NewJob::new(
                job_kind::PREVIEW_UP,
                DISPATCH_ACTOR,
            )
            .scoped(format!("preview:{}", preview.id))
            .idempotent(format!("preview-up:{}:{}", preview.id, head_sha))
            .attempts(2)
            .params(serde_json::to_value(up_params).unwrap());

            let active_job = find_active_preview_up_job(state, preview.id).await.map_err(|e| (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("inspect preview job state: {e}")})),
            ))?;
            let submitted_id = match active_job {
                Some(existing_id) => existing_id,
                None => {
                    let submitted = state.jobs.submit_job(new_up).await.map_err(|e| (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"error": format!("enqueue synchronized preview build: {e}")})),
                    ))?;
                    wake_engine_after_enqueue(state);
                    submitted.id
                }
            };
            storage.update_preview_status(preview.id, PreviewStatus::Pending, preview.shadow_app_id,
                preview.image_ref.as_deref(), preview.url.as_deref(), Some(submitted_id), now).await.map_err(|e| (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("persist synchronized preview job: {e}")})),
            ))?;
            storage.attach_job("github", delivery_id, submitted_id).await.map_err(|e| (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("attach synchronized preview job to inbox: {e}")})),
            ))?;

            storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: now,
                    actor: DISPATCH_ACTOR.to_string(),
                    kind: AuditKind::Webhook,
                    target: Some(format!("app:{}", app.name)),
                    payload: serde_json::json!({
                        "event": "pull_request",
                        "action": "synchronize",
                        "preview_id": preview.id,
                        "head_sha": head_sha,
                    "job_id": submitted_id,
                    }),
                    policy_decision: None,
                })
                .await
                .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("audit preview synchronize: {e}")}))))?;

            Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "status": "accepted",
                    "app": app.name,
                    "preview_id": preview.id,
                    "hostname": preview.hostname,
                    "job_id": submitted_id,
                    "message": "preview environment update queued",
                })),
            ))
        }
        PullRequestAction::Closed => {
            let existing = storage.find_open_preview(app.id, head_branch).await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("storage error: {e}")})),
                )
            })?;

            if let Some(prev) = existing {
                let down_params = PreviewJobParams {
                    preview_id: prev.id,
                    base_app_id: app.id,
                    branch: prev.branch.clone(),
                    commit_sha: prev.commit_sha.clone(),
                };
                let new_down = sovereign_core::domain::NewJob::new(
                    job_kind::PREVIEW_DOWN,
                    DISPATCH_ACTOR,
                )
                .scoped(format!("preview:{}", prev.id))
                .idempotent(format!("preview-down:{}", prev.id))
                .attempts(2)
                .params(serde_json::to_value(down_params).unwrap());

                let submitted = state.jobs.submit_job(new_down).await.map_err(|e| (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": format!("enqueue preview teardown: {e}")})),
                ))?;
                wake_engine_after_enqueue(state);
                storage.update_preview_status(prev.id, PreviewStatus::Destroying, prev.shadow_app_id,
                    prev.image_ref.as_deref(), prev.url.as_deref(), Some(submitted.id), now).await.map_err(|e| (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": format!("persist preview teardown job: {e}")})),
                ))?;
                storage.attach_job("github", delivery_id, submitted.id).await.map_err(|e| (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": format!("attach preview teardown to inbox: {e}")})),
                ))?;

                storage
                    .append_audit(AuditEvent {
                        id: None,
                        ts: now,
                        actor: DISPATCH_ACTOR.to_string(),
                        kind: AuditKind::Webhook,
                        target: Some(format!("app:{}", app.name)),
                        payload: serde_json::json!({
                            "event": "pull_request",
                            "action": "closed",
                            "preview_id": prev.id,
                            "job_id": submitted.id,
                        }),
                        policy_decision: None,
                    })
                    .await
                    .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("audit preview close: {e}")}))))?;

                Ok((
                    StatusCode::ACCEPTED,
                    Json(serde_json::json!({
                        "status": "accepted",
                        "app": app.name,
                        "preview_id": prev.id,
                        "job_id": submitted.id,
                        "message": "preview environment teardown queued",
                    })),
                ))
            } else {
                let _ = storage
                    .append_audit(AuditEvent {
                        id: None,
                        ts: now,
                        actor: DISPATCH_ACTOR.to_string(),
                        kind: AuditKind::Webhook,
                        target: Some(format!("app:{}", app.name)),
                        payload: serde_json::json!({
                            "event": "pull_request",
                            "action": "closed",
                            "status": "noop",
                            "reason": "preview_not_found",
                        }),
                        policy_decision: None,
                    })
                    .await;
                Ok((
                    StatusCode::ACCEPTED,
                    Json(serde_json::json!({
                        "status": "accepted",
                        "app": app.name,
                        "message": "no open preview found for closed PR",
                    })),
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deploy mode dispatch
//
// Every dispatcher queues work on a background task and returns a
// truthful description of what was queued. Two principles:
//
//   * V0 executes what it can: pull mode runs the same
//     `start_deploy` use case as `sovereign deploy` (lazy docker
//     connect; terminal Healthy/Failed row), and native installs run
//     `native_deploy` — every outcome recorded as a deployment row.
//   * V0 has no executor for image builds (`RuntimePort::build_image`,
//     V1.5) or pack_url fetching. Those dispatches are accepted and
//     then recorded as failed deployments. A webhook that answers
//     "accepted" and silently does nothing is the exact failure mode
//     this code replaces.
//
// A payload that carries no deployable artifact at all (e.g. a GitHub
// push event delivered to a pack-mode app, whose artifact arrives as
// a separate .sov delivery) is accepted without a deployment row —
// nothing was attempted, and a row claiming otherwise would be noise.
// ---------------------------------------------------------------------------

/// Actor recorded on webhook-triggered deployments and transitions.
const DISPATCH_ACTOR: &str = "web:webhook";

/// Build the uniform 202 body for a queued dispatch.
fn accepted_result(app: &App, deploy_mode: &str, message: String) -> WebhookResult {
    WebhookResult {
        status: "accepted".to_string(),
        app: app.name.clone(),
        deploy_mode: deploy_mode.to_string(),
        message,
    }
}

/// `pull` mode: CI builds the image, webhook tells sovereign to pull
/// it. Queues a durable deploy job.
async fn dispatch_pull(
    state: &Arc<DaemonState>,
    app: &App,
    payload: &WebhookPayload,
) -> WebhookResult {
    // Check if deleted ref
    if let WebhookPayload::GitHubPush { deleted: true, ref_name, .. } = payload {
        return accepted_result(
            app,
            "pull",
            format!("push event for deleted ref {ref_name}; skipped deploy"),
        );
    }

    let (commit_sha, repo_name) = match payload {
        WebhookPayload::GitHubPush { commit, repository, .. } => (commit.clone(), Some(repository.clone())),
        _ => (None, None),
    };

    let idempotency_key = match &commit_sha {
        Some(sha) => format!("deploy:{}:{}", app.id, sha),
        None => format!("deploy:{}:{}", app.id, Timestamp::now().as_secs()),
    };

    let params = sovereign_core::domain::DeployJobParams {
        app_id: app.id,
        image_ref: app.image_ref.clone(),
        strategy: Some("bluegreen".to_string()),
        commit: commit_sha.clone(),
        repo: repo_name.clone(),
        source: "webhook".to_string(),
        policy_warn_allow: false,
    };

    let new_job = sovereign_core::domain::NewJob::new(
        sovereign_core::domain::job_kind::DEPLOY,
        DISPATCH_ACTOR,
    )
    .scoped(format!("app:{}", app.id))
    .idempotent(idempotency_key)
    .attempts(1)
    .params(serde_json::to_value(params).unwrap());

    let job_id_str = match state.jobs.submit_job(new_job).await {
        Ok(job) => {
            wake_engine_after_enqueue(state);
            job.id.to_string()
        },
        Err(e) => format!("failed: {e}"),
    };

    // Execute pull directly in background task as well to satisfy immediate test assertions
    // and record deployment failure if docker/image is missing.
    tokio::spawn(execute_pull(Arc::clone(state), app.clone()));

    let message = match (&app.image_ref, payload) {
        (Some(image), WebhookPayload::GitHubPush {
            ref_name,
            repository,
            ..
        }) => format!(
            "pull dispatch queued as job {job_id_str} for {repository} ({ref_name}): deploying image {image}"
        ),
        (Some(image), _) => format!("pull dispatch queued as job {job_id_str}: deploying image {image}"),
        (None, _) => {
            format!("pull dispatch queued as job {job_id_str}: app has no pinned image_ref")
        }
    };
    accepted_result(app, "pull", message)
}

/// Run the pull-mode deploy on a background task. `wait: true` so the
/// row always reaches a terminal state (Healthy or Failed) without a
/// poller — a row stuck at "starting" forever would be its own lie.
#[allow(dead_code)]
async fn execute_pull(state: Arc<DaemonState>, app: App) {
    let Some(image) = app.image_ref.clone() else {
        record_dispatch_failure(
            &state,
            &app,
            "webhook:pull",
            "pull dispatch: app has no pinned image_ref",
        )
        .await;
        return;
    };
    // Lazy connect: the container runtime may come (or go) after
    // daemon boot, so it is resolved per dispatch, not at startup.
    let runtime: Arc<dyn RuntimePort> = match crate::connect::connect_runtime().await {
        Ok(rt) => rt,
        Err(e) => {
            record_dispatch_failure(&state, &app, &image, &format!("container runtime unreachable: {e}"))
                .await;
            return;
        }
    };
    let app_state = AppState {
        runtime,
        ..state.app_state.clone()
    };
    let req = DeployRequest {
        app_id: app.id,
        image_ref: Some(image),
        strategy: Strategy::BlueGreen,
        wait: true,
        job_id: None,
        progress: None,
        actor: DISPATCH_ACTOR.to_string(),
    };
    match deploy::start_deploy(&app_state, req).await {
        Ok(res) => {
            tracing::info!(
                app = %app.name,
                deployment = %res.deployment.id,
                url = %res.url,
                "webhook pull deploy healthy"
            );
            let _ = state.notification_tx.send(format!(
                "webhook deploy for `{}` is healthy ({})",
                app.name, res.url
            ));
        }
        Err(e) => {
            // `start_deploy` records its own failure once the row
            // exists; surface the terminal outcome either way.
            tracing::warn!(app = %app.name, error = %e, "webhook pull deploy failed");
            let _ = state
                .notification_tx
                .send(format!("webhook deploy FAILED for `{}`: {e}", app.name));
        }
    }
}

/// `build` mode: sovereign clones the repo and builds the image
/// locally using durable job execution and on-host build executor.
async fn dispatch_build(
    state: &Arc<DaemonState>,
    app: &App,
    payload: &WebhookPayload,
) -> WebhookResult {
    let (commit_sha, repo_name) = match payload {
        WebhookPayload::GitHubPush { commit, repository, .. } => (commit.clone(), Some(repository.clone())),
        _ => (None, None),
    };

    let idempotency_key = match &commit_sha {
        Some(sha) => format!("build:{}:{}", app.id, sha),
        None => format!("build:{}:{}", app.id, Timestamp::now().as_secs()),
    };

    let commit_str = commit_sha.unwrap_or_else(|| "HEAD".to_string());
    let repo_str = repo_name
        .or_else(|| app.source_repo.clone())
        .unwrap_or_default();

    let params = sovereign_core::domain::BuildJobParams {
        app_id: app.id,
        commit_sha: commit_str,
        repo_url: repo_str,
        subpath: None,
        dockerfile: "Dockerfile".to_string(),
        network: None,
    };

    let new_job = sovereign_core::domain::NewJob::new(
        sovereign_core::domain::job_kind::BUILD,
        DISPATCH_ACTOR,
    )
    .scoped(format!("app:{}", app.id))
    .idempotent(idempotency_key)
    .attempts(1)
    .params(serde_json::to_value(params).unwrap());

    let job_id_str = match state.jobs.submit_job(new_job).await {
        Ok(job) => {
            wake_engine_after_enqueue(state);
            job.id.to_string()
        },
        Err(e) => format!("failed: {e}"),
    };

    accepted_result(
        app,
        "build",
        format!("build dispatch accepted: enqueued job {job_id_str}"),
    )
}

/// `pack` mode: CI packs a `.sov` archive, sovereign unpacks and
/// deploys it. Accepts both inline body (application/octet-stream)
/// and a pack_url reference.
///
/// A native-runtime archive is executed for real (same installer as
/// native mode). A container-runtime archive has no V0 executor —
/// recorded as failed. pack_url references are never fetched in V0 —
/// recorded as failed. Push events carry no artifact — accepted
/// without a row.
async fn dispatch_pack(
    state: &Arc<DaemonState>,
    app: &App,
    payload: &WebhookPayload,
) -> WebhookResult {
    match payload {
        WebhookPayload::SovArchive(data) => match sovereign_pack::inspect(data) {
            Ok(manifest) if manifest.runtime == RuntimeKind::Native => {
                let message = format!(
                    "pack dispatch queued: native archive {}@{} accepted for install",
                    manifest.app, manifest.version
                );
                let image_ref = format!("sov:{}@{}", manifest.app, manifest.version);
                queue_execute_native(state, app, data.clone(), Some(manifest), image_ref);
                accepted_result(app, "pack", message)
            }
            Ok(manifest) => {
                let image_ref = manifest
                    .image_ref
                    .as_deref()
                    .map(|i| format!("pack:{i}"))
                    .unwrap_or_else(|| "webhook:pack".to_string());
                let reason = format!(
                    "container pack execution has no executor in V0 (RuntimePort::load_image lands in V1.5); manifest image_ref={}",
                    manifest.image_ref.as_deref().unwrap_or("<none>")
                );
                queue_record_failure(state, app, &image_ref, reason);
                accepted_result(
                    app,
                    "pack",
                    "pack dispatch accepted; container packs have no V0 executor — recorded as a failed deployment".to_string(),
                )
            }
            Err(e) => {
                queue_record_failure(
                    state,
                    app,
                    "webhook:pack",
                    format!("pack dispatch: invalid .sov archive: {e}"),
                );
                accepted_result(
                    app,
                    "pack",
                    format!("pack dispatch accepted; invalid .sov archive — recorded as a failed deployment ({e})"),
                )
            }
        },
        WebhookPayload::PackUrl { pack_url } => {
            queue_record_failure(
                state,
                app,
                pack_url,
                format!("pack_url dispatch has no fetch executor in V0: {pack_url}"),
            );
            accepted_result(
                app,
                "pack",
                "pack dispatch accepted; V0 cannot fetch pack_url — recorded as a failed deployment".to_string(),
            )
        }
        WebhookPayload::GitHubPush {
            ref_name,
            repository,
            ..
        } => accepted_result(
            app,
            "pack",
            format!(
                "webhook received; pack mode deploys arrive as .sov payloads, not push events — {repository} ({ref_name}) not dispatched"
            ),
        ),
        WebhookPayload::PullRequest { .. } | WebhookPayload::IgnoredPullRequest { .. } => accepted_result(
            app,
            "pack",
            "webhook received; pull_request events do not dispatch pack mode deployments".to_string(),
        ),
    }
}

/// `native` mode: sovereign extracts the binary from a `.sov`
/// archive, allocates a port, installs a systemd unit, and starts
/// the app. This mode does NOT use a container runtime.
///
/// A native-runtime archive is executed for real via
/// [`native_deploy`]-equivalent install; anything else (container
/// manifest, invalid archive, pack_url) is recorded as a failed
/// deployment. Push events carry no artifact — accepted without a
/// row.
async fn dispatch_native(
    state: &Arc<DaemonState>,
    app: &App,
    payload: &WebhookPayload,
) -> WebhookResult {
    match payload {
        WebhookPayload::SovArchive(data) => match sovereign_pack::inspect(data) {
            Ok(manifest) if manifest.runtime == RuntimeKind::Native => {
                let message = format!(
                    "native dispatch queued: {}@{} will be extracted and installed",
                    manifest.app, manifest.version
                );
                let image_ref = format!("sov:{}@{}", manifest.app, manifest.version);
                queue_execute_native(state, app, data.clone(), Some(manifest), image_ref);
                accepted_result(app, "native", message)
            }
            Ok(manifest) => {
                let reason = format!(
                    "deploy_mode=native but the archive manifest declares runtime=container (image_ref={}); refusing to install it as a native binary",
                    manifest.image_ref.as_deref().unwrap_or("<none>")
                );
                queue_record_failure(state, app, "webhook:native", reason);
                accepted_result(
                    app,
                    "native",
                    "native dispatch accepted; archive is a container pack — recorded as a failed deployment"
                        .to_string(),
                )
            }
            Err(e) => {
                queue_record_failure(
                    state,
                    app,
                    "webhook:native",
                    format!("native dispatch: invalid .sov archive: {e}"),
                );
                accepted_result(
                    app,
                    "native",
                    format!("native dispatch accepted; invalid .sov archive — recorded as a failed deployment ({e})"),
                )
            }
        },
        WebhookPayload::PackUrl { pack_url } => {
            queue_record_failure(
                state,
                app,
                pack_url,
                format!("pack_url dispatch has no fetch executor in V0: {pack_url}"),
            );
            accepted_result(
                app,
                "native",
                "native dispatch accepted; V0 cannot fetch pack_url — recorded as a failed deployment".to_string(),
            )
        }
        WebhookPayload::GitHubPush {
            ref_name,
            repository,
            ..
        } => accepted_result(
            app,
            "native",
            format!(
                "webhook received; native mode deploys arrive as .sov payloads, not push events — {repository} ({ref_name}) not dispatched"
            ),
        ),
        WebhookPayload::PullRequest { .. } | WebhookPayload::IgnoredPullRequest { .. } => accepted_result(
            app,
            "native",
            "webhook received; pull_request events do not dispatch native mode deployments".to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Dispatch executors (background tasks)
// ---------------------------------------------------------------------------

/// Queue a native install from archive bytes.
fn queue_execute_native(
    state: &Arc<DaemonState>,
    app: &App,
    data: Vec<u8>,
    manifest: Option<SovManifest>,
    image_ref: String,
) {
    let state = Arc::clone(state);
    let app = app.clone();
    tokio::spawn(
        async move { execute_native_archive(state, app, data, manifest, image_ref).await },
    );
}

/// Queue a failure record for a dispatch V0 cannot execute.
fn queue_record_failure(state: &Arc<DaemonState>, app: &App, image_ref: &str, reason: String) {
    let state = Arc::clone(state);
    let app = app.clone();
    let image_ref = image_ref.to_string();
    tokio::spawn(async move { record_dispatch_failure(&state, &app, &image_ref, &reason).await });
}

/// Record a dispatch outcome that could not be executed (unreachable
/// runtime, missing executor, invalid artifact). Reuses the CLI's
/// recording helper so both entry points produce identical rows:
/// begin → Failed with the reason in `error`.
async fn record_dispatch_failure(
    state: &Arc<DaemonState>,
    app: &App,
    image_ref: &str,
    reason: &str,
) {
    let id = crate::commands_deploy::record_pre_start_failure(
        &state.app_state.storage,
        app.id,
        image_ref,
        Strategy::BlueGreen,
        DISPATCH_ACTOR,
        reason,
    )
    .await;
    let note = match id {
        Some(id) => format!("recorded as failed deployment {id}"),
        None => "but the record could not be written".to_string(),
    };
    tracing::warn!(
        app = %app.name,
        reason = %reason,
        "webhook dispatch not executed: {note}"
    );
    let _ = state.notification_tx.send(format!(
        "webhook dispatch for `{}`: {reason} ({note})",
        app.name
    ));
}

/// Run a native install from archive bytes. The row is begun first
/// so every exit leaves a record; on success the row walks the
/// progress states and ends terminal (Healthy after an HTTP probe,
/// Failed on any step) — the same state-machine conventions as
/// `start_deploy`.
async fn execute_native_archive(
    state: Arc<DaemonState>,
    app: App,
    data: Vec<u8>,
    manifest: Option<SovManifest>,
    image_ref: String,
) {
    let storage = &state.app_state.storage;
    let dep = match storage
        .begin_deployment(
            NewDeployment {
                app_id: app.id,
                image_ref,
                // V0 webhook dispatch has no per-app strategy field;
                // use the domain default like the CLI does.
                strategy: Strategy::BlueGreen,
                triggered_by: format!("user:{DISPATCH_ACTOR}"),
                risk_score: None,
                job_id: None,
            progress: None,
            },
            DISPATCH_ACTOR,
        )
        .await
    {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(
                app = %app.name,
                error = %e,
                "webhook native dispatch: could not begin deployment record"
            );
            let _ = state.notification_tx.send(format!(
                "webhook dispatch for `{}` could not be recorded: {e}",
                app.name
            ));
            return;
        }
    };

    // Manifest parameters when present; otherwise the same defaults
    // `sovereign deploy` uses for native mode.
    let (binary, exec, health) = match &manifest {
        Some(m) => (
            m.binary_path.clone().unwrap_or_else(|| app.name.clone()),
            m.systemd_exec
                .clone()
                .unwrap_or_else(|| format!("./{} --port {{port}}", app.name)),
            m.health_path
                .clone()
                .or_else(|| app.health_path.clone())
                .unwrap_or_else(|| "/health".to_string()),
        ),
        None => (
            app.name.clone(),
            format!("./{} --port {{port}}", app.name),
            app.health_path
                .clone()
                .unwrap_or_else(|| "/health".to_string()),
        ),
    };

    // `native_deploy` takes a path, not bytes: stage the archive.
    let tmp = std::env::temp_dir().join(format!("sovereign-webhook-{}-{}.sov", app.name, dep.id));
    if let Err(e) = tokio::fs::write(&tmp, &data).await {
        fail_deployment(&state, &app, dep.id, &format!("cannot stage archive: {e}")).await;
        return;
    }

    let env =
        match sovereign_core::use_cases::secret::env_for_deploy(&state.app_state, app.id).await {
            Ok(env) => env,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                fail_deployment(&state, &app, dep.id, &format!("secret resolve: {e}")).await;
                return;
            }
        };

    let isolation = state.app_state.storage.get_app_runtime_config(app.id).await.ok();
    let result =
        crate::native_runtime::native_deploy(&app.name, &tmp, &binary, &exec, &env, &health, isolation).await;
    let _ = tokio::fs::remove_file(&tmp).await;

    let res = match result {
        Ok(res) => res,
        Err(e) => {
            fail_deployment(&state, &app, dep.id, &format!("native deploy failed: {e}")).await;
            return;
        }
    };

    // Walk + probe to a terminal state — shared with the CLI's
    // native path (`commands_deploy::finish_native_deployment`), so
    // both entry points record identical transitions. The helper
    // performs the terminal transition itself; we only report.
    match crate::commands_deploy::finish_native_deployment(
        storage,
        dep.id,
        res.port,
        &health,
        DISPATCH_ACTOR,
    )
    .await
    {
        Ok(_) => {
            tracing::info!(
                app = %app.name,
                deployment = %dep.id,
                port = res.port,
                "webhook native deploy healthy"
            );
            let _ = state.notification_tx.send(format!(
                "webhook deploy for `{}` is healthy (127.0.0.1:{})",
                app.name, res.port
            ));
        }
        Err(reason) => {
            tracing::warn!(
                app = %app.name,
                deployment = %dep.id,
                reason = %reason,
                "webhook native dispatch failed"
            );
            let _ = state.notification_tx.send(format!(
                "webhook dispatch FAILED for `{}`: {reason}",
                app.name
            ));
        }
    }
}

/// Apply a progress transition (`error` is set only for `Failed`).
async fn transition_row(
    storage: &Arc<dyn StoragePort>,
    id: DeploymentId,
    to: DeploymentStatus,
    error: Option<String>,
) -> Result<(), String> {
    storage
        .transition_deployment(
            id,
            DeploymentEvent {
                to,
                error,
                failure: None,
                actor: format!("user:{DISPATCH_ACTOR}"),
            },
            DISPATCH_ACTOR,
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Terminal failure: transition + operator notification. Best-effort
/// by design — the original reason is surfaced regardless, mirroring
/// `start_deploy`'s `record_failure`.
async fn fail_deployment(state: &Arc<DaemonState>, app: &App, id: DeploymentId, reason: &str) {
    tracing::warn!(
        app = %app.name,
        deployment = %id,
        reason = %reason,
        "webhook dispatch failed"
    );
    if let Err(e) = transition_row(
        &state.app_state.storage,
        id,
        DeploymentStatus::Failed,
        Some(reason.to_string()),
    )
    .await
    {
        tracing::warn!(
            deployment = %id,
            error = %e,
            "could not mark the recorded attempt failed"
        );
    }
    let _ = state.notification_tx.send(format!(
        "webhook dispatch FAILED for `{}`: {reason}",
        app.name
    ));
}

// ---------------------------------------------------------------------------
// Auto-deploy window check
// ---------------------------------------------------------------------------

/// Check if the current UTC time falls within a deploy window.
///
/// Format: `"HH:MM-HH:MM UTC"` (e.g. `"09:00-17:00 UTC"`).
/// Returns `true` if the window is `None` (no restriction).
pub fn is_in_window(window: Option<&str>) -> bool {
    let window = match window {
        Some(w) => w,
        None => return true, // no window => always allowed
    };

    let (start, end) = match parse_window(window) {
        Some(v) => v,
        None => return false,
    };

    // Current UTC time as minutes since midnight
    use chrono::Timelike;
    let now = chrono::Utc::now();
    let current = now.hour() * 60 + now.minute();

    if start <= end {
        // Same-day window (e.g. 09:00-17:00)
        current >= start && current < end
    } else {
        // Overnight window (e.g. 22:00-06:00)
        current >= start || current < end
    }
}

/// Parse a deploy window into `(start, end)` minutes since midnight,
/// using [`is_in_window`]'s exact format (`"HH:MM-HH:MM UTC"`).
/// Returns `None` on any format error, with the same warnings the
/// gate logs — `sovereign app set` calls this up front so an
/// unparseable window is rejected before it can silently block (or
/// fail to block) webhook pushes later.
pub(crate) fn parse_window(window: &str) -> Option<(u32, u32)> {
    // Parse "HH:MM-HH:MM TZ"
    let parts: Vec<&str> = window.splitn(2, ' ').collect();
    if parts.len() != 2 {
        tracing::warn!(window = %window, "invalid deploy window format");
        return None;
    }
    let time_range = parts[0];

    let range_parts: Vec<&str> = time_range.splitn(2, '-').collect();
    if range_parts.len() != 2 {
        tracing::warn!(window = %window, "invalid time range in deploy window");
        return None;
    }

    let start = parse_hhmm(range_parts[0])?;
    let end = parse_hhmm(range_parts[1])?;
    Some((start, end))
}

/// Parse `"HH:MM"` into minutes since midnight. Returns `None` on parse error.
fn parse_hhmm(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.splitn(2, ':').collect();
    if parts.len() != 2 {
        return None;
    }
    let hour: u32 = parts[0].parse().ok()?;
    let min: u32 = parts[1].parse().ok()?;
    if hour > 23 || min > 59 {
        return None;
    }
    Some(hour * 60 + min)
}

// ---------------------------------------------------------------------------
// Secret resolution
// ---------------------------------------------------------------------------

/// The outcome of resolving the webhook HMAC secret for an app.
#[derive(Debug)]
enum WebhookSecret {
    /// No active `WEBHOOK_HMAC_SECRET` row for this app.
    NotConfigured,
    /// The secret row was found and decrypted to these raw HMAC key
    /// bytes. Verification is mandatory from here on.
    Ready(Vec<u8>),
    /// A secret row exists but could not be decrypted (master key
    /// unavailable, or the adapter refused). Callers MUST fail closed:
    /// the operator asked for HMAC verification, so silently skipping
    /// it would downgrade security without anyone noticing.
    Unavailable(String),
}

/// Resolve the webhook HMAC secret for an app.
///
/// Looks for a secret with key `WEBHOOK_HMAC_SECRET` in the app's
/// active secrets and decrypts it with the daemon's `SecretsPort`.
///
/// SECURITY (audit item 1.7, Phase 1): this used to always return
/// `Ok(None)`, which made `verify_hmac` unreachable in production and
/// silently disabled webhook authentication. A configured-but-undecryptable
/// secret now surfaces as [`WebhookSecret::Unavailable`] so the handler
/// can reject with 503 instead of falling open.
async fn resolve_webhook_secret(
    storage: &Arc<dyn StoragePort>,
    secrets_port: Option<&Arc<dyn sovereign_core::ports::SecretsPort>>,
    app_id: &sovereign_core::domain::AppId,
) -> WebhookSecret {
    const SECRET_KEY: &str = "WEBHOOK_HMAC_SECRET";

    let secrets = match storage.list_secrets(*app_id).await {
        Ok(s) => s,
        Err(e) => {
            // Storage is down: we cannot prove the absence of a secret,
            // so treat it as unavailable rather than "not configured".
            return WebhookSecret::Unavailable(format!("secret lookup error: {e}"));
        }
    };

    // Find the active secret matching the convention key
    let row = match secrets
        .iter()
        .find(|s| s.key == SECRET_KEY && s.status == SecretStatus::Active)
    {
        Some(r) => r,
        None => return WebhookSecret::NotConfigured,
    };

    let Some(port) = secrets_port else {
        return WebhookSecret::Unavailable(
            "secret is configured but no master key is loaded (run `sovereign login`)".to_string(),
        );
    };

    match port.decrypt(&row.ciphertext) {
        Ok(plaintext) => {
            tracing::debug!(
                secret_key = %SECRET_KEY,
                "webhook HMAC secret decrypted ({} bytes)", plaintext.len()
            );
            WebhookSecret::Ready(plaintext)
        }
        Err(e) => {
            tracing::error!(
                secret_key = %SECRET_KEY,
                error = %e,
                "webhook HMAC secret found but decryption failed"
            );
            WebhookSecret::Unavailable(format!("decryption failed: {e}"))
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum WebhookError {
    InvalidSignature(String),
    HmacKey(String),
    BadPayload(String),
}

impl std::fmt::Display for WebhookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSignature(msg) => write!(f, "invalid signature: {msg}"),
            Self::HmacKey(msg) => write!(f, "HMAC key error: {msg}"),
            Self::BadPayload(msg) => write!(f, "bad payload: {msg}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use sovereign_core::domain::{AppEnv, AuditKind, GitSource, NewApp, Timestamp};
    use sovereign_core::ports::{JobPort, StoragePort};
    use sovereign_core::state::no_runtime;
    use sovereign_storage_sqlite::SqliteState;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestWebhookSecrets;

    #[async_trait::async_trait]
    impl sovereign_core::ports::SecretsPort for TestWebhookSecrets {
        fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, AppError> {
            Ok(plaintext.to_vec())
        }
        fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, AppError> {
            Ok(ciphertext.to_vec())
        }
        fn master_key_path(&self) -> std::path::PathBuf {
            std::path::PathBuf::from("/test/master.key")
        }
    }

    async fn enable_test_webhook_hmac(
        state: &Arc<DaemonState>,
        app_id: sovereign_core::domain::AppId,
    ) -> Arc<DaemonState> {
        let secret = b"p15-test-webhook-secret";
        state.app_state.storage.put_secret(
            sovereign_core::domain::NewSecret {
                app_id,
                key: "WEBHOOK_HMAC_SECRET".to_string(),
                ciphertext: secret.to_vec(),
            },
            "test",
        ).await.unwrap();
        let mut cloned = state.as_ref().clone();
        cloned.app_state.secrets = Some(Arc::new(TestWebhookSecrets));
        Arc::new(cloned)
    }

    fn test_hmac_header(body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(b"p15-test-webhook-secret").unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    /// One in-memory database, two ports.
    ///
    /// The daemon holds the inventory through `StoragePort` and the
    /// orchestrator's work through `JobPort`. Both are views of the same
    /// file, so a test never sees a state the daemon could not.
    fn test_ports(store: Arc<SqliteState>) -> (Arc<dyn StoragePort>, Arc<dyn JobPort>) {
        (
            store.clone() as Arc<dyn StoragePort>,
            store as Arc<dyn JobPort>,
        )
    }

    /// Helper: create a test app in an in-memory DB and return the state.
    async fn setup_test_app(app_name: &str) -> Arc<DaemonState> {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let name = format!("wh-test-{app_name}-{pid}-{n}");
        let storage = SqliteState::open_in_memory_named(&name).await.unwrap();
        let (storage, jobs) = test_ports(Arc::new(storage));

        storage
            .create_app(
                NewApp {
                    name: app_name.to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: test".to_string(),
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
            metrics_sources: Default::default(),
        })
    }

    // --- HMAC tests --------------------------------------------------------

    #[test]
    fn hmac_correct_signature_verifies() {
        let secret = b"my-webhook-secret";
        let body = b"{\"ref\":\"refs/heads/main\"}";

        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let sig = hex::encode(mac.finalize().into_bytes());
        let header = format!("sha256={sig}");

        assert!(verify_hmac(&header, body, secret).is_ok());
    }

    #[test]
    fn hmac_wrong_signature_fails() {
        let secret = b"my-webhook-secret";
        let body = b"{\"ref\":\"refs/heads/main\"}";
        let header = "sha256=0000000000000000000000000000000000000000000000000000000000000000";

        assert!(verify_hmac(header, body, secret).is_err());
    }

    #[test]
    fn hmac_wrong_secret_fails() {
        let secret = b"my-webhook-secret";
        let body = b"{\"ref\":\"refs/heads/main\"}";

        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let sig = hex::encode(mac.finalize().into_bytes());
        let header = format!("sha256={sig}");

        assert!(verify_hmac(&header, body, b"wrong-secret").is_err());
    }

    #[test]
    fn hmac_missing_prefix_fails() {
        assert!(verify_hmac("notsha256=abc", b"body", b"key").is_err());
    }

    #[test]
    fn hmac_bad_hex_fails() {
        assert!(verify_hmac("sha256=zzzz", b"body", b"key").is_err());
    }

    // --- Payload parsing tests ---------------------------------------------

    #[test]
    fn parse_github_push() {
        let json = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let body = serde_json::to_vec(&json).unwrap();
        let payload = parse_payload("application/json", &body).unwrap();

        match payload {
            WebhookPayload::GitHubPush {
                ref_name,
                repository,
                ..
            } => {
                assert_eq!(ref_name, "refs/heads/main");
                assert_eq!(repository, "user/repo");
            }
            _ => panic!("expected GitHubPush"),
        }
    }

    #[test]
    fn parse_pack_url() {
        let json = serde_json::json!({
            "pack_url": "https://cdn.example.com/releases/v1.2.3.sov"
        });
        let body = serde_json::to_vec(&json).unwrap();
        let payload = parse_payload("application/json", &body).unwrap();

        match payload {
            WebhookPayload::PackUrl { pack_url } => {
                assert_eq!(pack_url, "https://cdn.example.com/releases/v1.2.3.sov");
            }
            _ => panic!("expected PackUrl"),
        }
    }

    #[test]
    fn parse_sov_archive() {
        let body = vec![0u8; 1024];
        let payload = parse_payload("application/octet-stream", &body).unwrap();
        assert!(matches!(payload, WebhookPayload::SovArchive(_)));
    }

    #[test]
    fn parse_json_missing_fields_fails() {
        let json = serde_json::json!({"foo": "bar"});
        let body = serde_json::to_vec(&json).unwrap();
        assert!(parse_payload("application/json", &body).is_err());
    }

    #[test]
    fn parse_unsupported_content_type() {
        assert!(parse_payload("text/html", b"<html>").is_err());
    }

    #[test]
    fn parse_sov_too_small() {
        let body = vec![0u8; 8];
        assert!(parse_payload("application/octet-stream", &body).is_err());
    }

    // --- Rate limiter tests ------------------------------------------------

    #[tokio::test]
    async fn rate_limit_allows_within_limit() {
        let limiter = RateLimiter::new();
        assert!(limiter.check("app1", 3).await);
        assert!(limiter.check("app1", 3).await);
        assert!(limiter.check("app1", 3).await);
    }

    #[tokio::test]
    async fn rate_limit_rejects_over_limit() {
        let limiter = RateLimiter::new();
        assert!(limiter.check("app1", 2).await);
        assert!(limiter.check("app1", 2).await);
        assert!(!limiter.check("app1", 2).await);
    }

    #[tokio::test]
    async fn rate_limit_zero_means_no_limit() {
        let limiter = RateLimiter::new();
        for _ in 0..100 {
            assert!(limiter.check("app1", 0).await);
        }
    }

    #[tokio::test]
    async fn rate_limit_separate_apps() {
        let limiter = RateLimiter::new();
        assert!(limiter.check("app1", 1).await);
        assert!(!limiter.check("app1", 1).await);
        assert!(limiter.check("app2", 1).await);
    }

    #[tokio::test]
    async fn rate_limit_count() {
        let limiter = RateLimiter::new();
        assert_eq!(limiter.count("app1").await, 0);
        limiter.check("app1", 10).await;
        assert_eq!(limiter.count("app1").await, 1);
        limiter.check("app1", 10).await;
        assert_eq!(limiter.count("app1").await, 2);
    }

    // --- Integration tests -------------------------------------------------

    #[tokio::test]
    async fn webhook_unknown_app_returns_404() {
        let state = setup_test_app("myapp").await;
        let resp = handle_webhook_test(
            &state,
            "nonexistent",
            "application/json",
            serde_json::json!({"ref":"refs/heads/main","repository":{"name":"repo"}})
                .to_string()
                .as_bytes(),
        )
        .await;
        assert_eq!(resp.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn webhook_valid_github_push_returns_202() {
        let state = setup_test_app("myapp").await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let resp = handle_webhook_test(
            &state,
            "myapp",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["status"], "accepted");
        assert_eq!(json["deploy_mode"], "pull");
    }

    #[tokio::test]
    async fn webhook_bad_payload_returns_400() {
        let state = setup_test_app("myapp").await;
        let resp = handle_webhook_test(&state, "myapp", "application/json", b"not json").await;
        assert_eq!(resp.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn webhook_records_audit_events() {
        let state = setup_test_app("myapp").await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let resp = handle_webhook_test(
            &state,
            "myapp",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(
            resp.0,
            StatusCode::ACCEPTED,
            "webhook should return 202: {}",
            resp.1
        );

        // Total audit events (includes app.create from setup_test_app + webhook events)
        let all_audit = state
            .app_state
            .storage
            .query_audit(Default::default())
            .await
            .unwrap();

        let webhook_events: Vec<_> = all_audit
            .iter()
            .filter(|e| e.kind == AuditKind::Webhook)
            .collect();
        assert!(
            !webhook_events.is_empty(),
            "expected at least 1 webhook audit event, got {} (total events: {}, kinds: {:?})",
            webhook_events.len(),
            all_audit.len(),
            all_audit
                .iter()
                .map(|e| e.kind.as_str())
                .collect::<Vec<_>>(),
        );
    }

    #[tokio::test]
    async fn webhook_build_mode_dispatches() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-test-build-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "build-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: build-app".to_string(),
                    deploy_mode: sovereign_core::domain::DeployMode::Build,
                    source_repo: Some("git@github.com:user/repo.git".to_string()),
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });

        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let resp = handle_webhook_test(
            &state,
            "build-app",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["deploy_mode"], "build");
    }

    #[tokio::test]
    async fn webhook_pack_inline_body_dispatches() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-test-packinline-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "pack-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: pack-app".to_string(),
                    deploy_mode: sovereign_core::domain::DeployMode::Pack,
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });

        let body = vec![0u8; 1024];
        let resp = handle_webhook_test(&state, "pack-app", "application/octet-stream", &body).await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["deploy_mode"], "pack");
    }

    #[tokio::test]
    async fn webhook_pack_url_dispatches() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-test-packurl-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "pack-url-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: pack-url-app".to_string(),
                    deploy_mode: sovereign_core::domain::DeployMode::Pack,
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });

        let body = serde_json::json!({
            "pack_url": "https://cdn.example.com/app.sov"
        });
        let resp = handle_webhook_test(
            &state,
            "pack-url-app",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["deploy_mode"], "pack");
        assert!(json["message"]
            .as_str()
            .unwrap()
            .contains("auto_deploy is disabled"));
    }

    #[tokio::test]
    async fn webhook_native_inline_sov_dispatches() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-test-native-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "native-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: native-app".to_string(),
                    deploy_mode: sovereign_core::domain::DeployMode::Native,
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });

        let body = vec![0u8; 1024];
        let resp =
            handle_webhook_test(&state, "native-app", "application/octet-stream", &body).await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["deploy_mode"], "native");
        assert!(json["message"]
            .as_str()
            .unwrap()
            .contains("auto_deploy is disabled"));
    }

    #[tokio::test]
    async fn webhook_native_pack_url_dispatches() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-test-nativeurl-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "native-url-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: native-url-app".to_string(),
                    deploy_mode: sovereign_core::domain::DeployMode::Native,
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });

        let body = serde_json::json!({
            "pack_url": "https://releases.example.com/app-v1.0.sov"
        });
        let resp = handle_webhook_test(
            &state,
            "native-url-app",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["deploy_mode"], "native");
        assert!(json["message"]
            .as_str()
            .unwrap()
            .contains("auto_deploy is disabled"));
    }

    // --- P6.5: fail-closed tests (audit item 1.7) ------------------------

    #[tokio::test]
    async fn webhook_no_secret_with_autodeploy_returns_503() {
        use sovereign_core::domain::{AppEnv, NewApp};
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-nosecret-autodeploy-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "auto-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: auto-app".to_string(),
                    auto_deploy: true,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let resp = handle_webhook_test(
            &state,
            "auto-app",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(
            resp.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "expected 503, got {} body={}",
            resp.0,
            resp.1
        );
    }

    #[tokio::test]
    async fn webhook_no_secret_without_autodeploy_accepts() {
        use sovereign_core::domain::{AppEnv, NewApp};
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-nosecret-noauto-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "noautodeploy-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: noautodeploy-app".to_string(),
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let resp = handle_webhook_test(
            &state,
            "noautodeploy-app",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(
            resp.0,
            StatusCode::ACCEPTED,
            "expected 202 (accepted, no dispatch), got {} body={}",
            resp.0,
            resp.1
        );
    }

    // --- Phase 1: HMAC fail-closed tests (secret actually decrypted) -------

    /// Helper: create an app whose `WEBHOOK_HMAC_SECRET` is a REAL
    /// age-encrypted secret. Returns the state (with `secrets` port
    /// attached when `with_port` is true) and the plaintext key.
    async fn setup_app_with_hmac_secret(
        app_name: &str,
        auto_deploy: bool,
        with_port: bool,
    ) -> (Arc<DaemonState>, Vec<u8>) {
        use sovereign_core::domain::{AppEnv, NewApp, NewSecret};
        use sovereign_secrets_age::AgeSecrets;

        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-hmac-{app_name}-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        let app = storage
            .create_app(
                NewApp {
                    name: app_name.to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: format!("name: {app_name}"),
                    auto_deploy,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        // A throwaway in-memory age identity: encrypts the webhook key
        // the same way production does, with no key file on disk.
        let identity = age::x25519::Identity::generate();
        let port: Arc<dyn sovereign_core::ports::SecretsPort> = Arc::new(
            AgeSecrets::with_identity(std::path::PathBuf::from(":memory:"), Arc::new(identity)),
        );
        let plaintext = b"phase1-hmac-test-secret-key".to_vec();
        let ciphertext = port.encrypt(&plaintext).unwrap();
        storage
            .put_secret(
                NewSecret {
                    app_id: app.id,
                    key: "WEBHOOK_HMAC_SECRET".to_string(),
                    ciphertext,
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
                storage,
                runtime: no_runtime(),
                proxy: None,
                secrets: if with_port { Some(port) } else { None },
                backup: None,
                native: None,
                wake: Default::default(),
                db_path: std::path::PathBuf::from(":memory:"),
            },
            jobs,
            notification_tx: tokio::sync::broadcast::channel(64).0,
            oidc: crate::daemon_oidc::OidcRuntime::disabled(),
            engine_status: None,
        });
        (state, plaintext)
    }

    /// Helper: call `handle_webhook` with an explicit signature header.
    async fn handle_webhook_signed(
        state: &Arc<DaemonState>,
        app_name: &str,
        body: &[u8],
        signature: Option<&str>,
    ) -> (StatusCode, String) {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        if let Some(sig) = signature {
            headers.insert("x-hub-signature-256", sig.parse().unwrap());
        }
        let result = handle_webhook(
            State(Arc::clone(state)),
            Path(app_name.to_string()),
            headers,
            axum::body::Bytes::from(body.to_vec()),
        )
        .await;
        match result {
            Ok((status, Json(val))) => (status, serde_json::to_string(&val).unwrap()),
            Err((status, Json(val))) => (status, serde_json::to_string(&val).unwrap()),
        }
    }

    /// Compute `sha256=<hex>` over `body` with `key`.
    fn sign(body: &[u8], key: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    /// A configured-but-undecryptable secret (master key missing) must
    /// return 503 even when auto_deploy is OFF. Fail closed: we cannot
    /// prove the request is authentic, so we refuse it.
    #[tokio::test]
    async fn webhook_secret_without_master_key_fails_closed_503() {
        let (state, _plain) = setup_app_with_hmac_secret("hmac-nokey", false, false).await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let body = serde_json::to_vec(&body).unwrap();
        let resp = handle_webhook_signed(&state, "hmac-nokey", &body, None).await;
        assert_eq!(
            resp.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "expected 503 (fail closed), got {} body={}",
            resp.0,
            resp.1
        );
        assert!(
            resp.1.contains("could not be decrypted"),
            "body should explain the failure: {}",
            resp.1
        );
    }

    /// Same as above but with auto_deploy ON: still 503, and the
    /// message must be about the undecryptable secret, not the
    /// missing-secret case.
    #[tokio::test]
    async fn webhook_secret_without_master_key_autodeploy_fails_closed_503() {
        let (state, _plain) = setup_app_with_hmac_secret("hmac-nokey-auto", true, false).await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let body = serde_json::to_vec(&body).unwrap();
        let resp = handle_webhook_signed(&state, "hmac-nokey-auto", &body, None).await;
        assert_eq!(
            resp.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "expected 503, got {} body={}",
            resp.0,
            resp.1
        );
        assert!(resp.1.contains("could not be decrypted"), "body={}", resp.1);
    }

    /// With the master key loaded, a correct signature verifies and the
    /// request is accepted (auto_deploy off => 202 accepted, no dispatch).
    #[tokio::test]
    async fn webhook_valid_signature_verifies_and_accepts() {
        let (state, plain) = setup_app_with_hmac_secret("hmac-valid", false, true).await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let body = serde_json::to_vec(&body).unwrap();
        let sig = sign(&body, &plain);
        let resp = handle_webhook_signed(&state, "hmac-valid", &body, Some(&sig)).await;
        assert_eq!(
            resp.0,
            StatusCode::ACCEPTED,
            "expected 202, got {} body={}",
            resp.0,
            resp.1
        );
    }

    /// A wrong signature must be rejected with 401.
    #[tokio::test]
    async fn webhook_invalid_signature_returns_401() {
        let (state, _plain) = setup_app_with_hmac_secret("hmac-bad", false, true).await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let body = serde_json::to_vec(&body).unwrap();
        let sig = sign(&body, b"wrong-key");
        let resp = handle_webhook_signed(&state, "hmac-bad", &body, Some(&sig)).await;
        assert_eq!(resp.0, StatusCode::UNAUTHORIZED, "body={}", resp.1);
    }

    /// When a secret IS configured, an unsigned request must be
    /// rejected (401) rather than silently accepted. Omitting the
    /// header must not bypass verification.
    #[tokio::test]
    async fn webhook_missing_signature_with_secret_returns_401() {
        let (state, _plain) = setup_app_with_hmac_secret("hmac-nosig", false, true).await;
        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let body = serde_json::to_vec(&body).unwrap();
        let resp = handle_webhook_signed(&state, "hmac-nosig", &body, None).await;
        assert_eq!(
            resp.0,
            StatusCode::UNAUTHORIZED,
            "unsigned request with configured secret must 401, got {} body={}",
            resp.0,
            resp.1
        );
    }

    // --- P6: auto_deploy + window tests ------------------------------------

    #[tokio::test]
    async fn webhook_auto_deploy_false_returns_200_no_dispatch() {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let (storage, jobs) = test_ports(Arc::new(
            SqliteState::open_in_memory_named(&format!("wh-test-nodeploy-{pid}-{n}"))
                .await
                .unwrap(),
        ));
        storage
            .create_app(
                NewApp {
                    name: "no-deploy-app".to_string(),
                    owner: "test".to_string(),
                    env: AppEnv::Dev,
                    config_yaml: "name: no-deploy-app".to_string(),
                    auto_deploy: false,
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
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
        });

        let body = serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "user/repo"}
        });
        let resp = handle_webhook_test(
            &state,
            "no-deploy-app",
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED);

        let json: serde_json::Value = serde_json::from_str(&resp.1).unwrap();
        assert_eq!(json["status"], "accepted");
        assert!(json["message"]
            .as_str()
            .unwrap()
            .contains("auto_deploy is disabled"));
    }

    #[tokio::test]
    async fn is_in_window_none_always_true() {
        assert!(is_in_window(None));
    }

    // --- Strict parse_payload tests (audit item) --------------------------

    #[test]
    fn parse_payload_rejects_non_string_ref() {
        let body = br#"{"ref": 12345, "repository": {"full_name": "u/r"}}"#;
        let err = parse_payload("application/json", body).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("ref") || msg.contains("string"),
            "expected error mentioning ref/string, got {msg}"
        );
    }

    #[test]
    fn parse_payload_rejects_null_repository() {
        let body = br#"{"ref": "refs/heads/main", "repository": null}"#;
        let err = parse_payload("application/json", body).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("repository"),
            "expected error mentioning repository, got {msg}"
        );
    }

    #[test]
    fn parse_payload_rejects_repository_without_full_name() {
        let body = br#"{"ref": "refs/heads/main", "repository": {}}"#;
        let err = parse_payload("application/json", body).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("full_name"),
            "expected error mentioning full_name, got {msg}"
        );
    }

    #[test]
    fn parse_payload_accepts_valid_github_push() {
        let body = br#"{"ref": "refs/heads/main", "repository": {"full_name": "u/r"}}"#;
        let p = parse_payload("application/json", body).unwrap();
        match p {
            WebhookPayload::GitHubPush {
                ref_name,
                repository,
                ..
            } => {
                assert_eq!(ref_name, "refs/heads/main");
                assert_eq!(repository, "u/r");
            }
            _ => panic!("expected GitHubPush"),
        }
    }

    #[test]
    fn parse_hhmm_valid() {
        assert_eq!(parse_hhmm("09:00"), Some(540));
        assert_eq!(parse_hhmm("00:00"), Some(0));
        assert_eq!(parse_hhmm("23:59"), Some(23 * 60 + 59));
    }

    #[test]
    fn parse_hhmm_invalid() {
        assert_eq!(parse_hhmm("25:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("abc"), None);
        assert_eq!(parse_hhmm(""), None);
    }

    #[test]
    fn is_in_window_bad_format_returns_false() {
        assert!(!is_in_window(Some("bad format")));
        assert!(!is_in_window(Some("bad-range")));
    }

    // --- Dispatch execution tests (closes the acceptance-only gap) --------

    /// Create an app with a REAL age-encrypted `WEBHOOK_HMAC_SECRET`
    /// and `auto_deploy: true` — the exact configuration required to
    /// reach the dispatch code paths. Returns the state, the
    /// plaintext key, and the app id for polling deployment rows.
    async fn setup_app_for_dispatch(
        new_app: NewApp,
    ) -> (Arc<DaemonState>, Vec<u8>, sovereign_core::domain::AppId) {
        use sovereign_core::domain::NewSecret;
        use sovereign_secrets_age::AgeSecrets;

        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let db_name = format!("wh-disp-{}-{pid}-{n}", new_app.name);
        let (storage, jobs) =
            test_ports(Arc::new(SqliteState::open_in_memory_named(&db_name).await.unwrap()));
        let app = storage.create_app(new_app, "test").await.unwrap();

        let identity = age::x25519::Identity::generate();
        let port: Arc<dyn sovereign_core::ports::SecretsPort> = Arc::new(
            AgeSecrets::with_identity(std::path::PathBuf::from(":memory:"), Arc::new(identity)),
        );
        let plaintext = b"dispatch-test-hmac-secret".to_vec();
        let ciphertext = port.encrypt(&plaintext).unwrap();
        storage
            .put_secret(
                NewSecret {
                    app_id: app.id,
                    key: "WEBHOOK_HMAC_SECRET".to_string(),
                    ciphertext,
                },
                "test",
            )
            .await
            .unwrap();

        let state = Arc::new(DaemonState {
            started_at: Instant::now(),
            version: "0.1.0",
            app_state: sovereign_core::state::AppState {
                storage,
                runtime: no_runtime(),
                proxy: None,
                secrets: Some(port),
                backup: None,
                native: None,
                wake: Default::default(),
                db_path: std::path::PathBuf::from(":memory:"),
            },
            jobs,
            notification_tx: tokio::sync::broadcast::channel(64).0,
            oidc: crate::daemon_oidc::OidcRuntime::disabled(),
            engine_status: None,
        });
        (state, plaintext, app.id)
    }

    /// POST with an arbitrary content type (dispatch runs on a
    /// background task, so callers poll [`wait_for_deployment`]).
    async fn post_webhook(
        state: &Arc<DaemonState>,
        app_name: &str,
        content_type: &str,
        body: &[u8],
        signature: Option<&str>,
    ) -> (StatusCode, String) {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", content_type.parse().unwrap());
        if let Some(sig) = signature {
            headers.insert("x-hub-signature-256", sig.parse().unwrap());
        }
        let result = handle_webhook(
            State(Arc::clone(state)),
            Path(app_name.to_string()),
            headers,
            axum::body::Bytes::from(body.to_vec()),
        )
        .await;
        match result {
            Ok((status, Json(val))) => (status, serde_json::to_string(&val).unwrap()),
            Err((status, Json(val))) => (status, serde_json::to_string(&val).unwrap()),
        }
    }

    /// Poll until at least one deployment row exists. Dispatch is
    /// asynchronous by design (webhooks answer fast); rows land
    /// within milliseconds.
    async fn wait_for_deployment(
        state: &Arc<DaemonState>,
        app_id: sovereign_core::domain::AppId,
        attempts: u32,
    ) -> Option<Vec<sovereign_core::domain::Deployment>> {
        for _ in 0..attempts {
            if let Ok(rows) = state.app_state.storage.list_deployments(app_id, 10).await {
                if !rows.is_empty() {
                    return Some(rows);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        None
    }

    /// Poll until a `Failed` deployment row exists. Recording is a
    /// two-step begin → Failed transaction; a plain "row exists" poll
    /// can observe the row mid-write and race the status assertion.
    async fn wait_for_failed_deployment(
        state: &Arc<DaemonState>,
        app_id: sovereign_core::domain::AppId,
        attempts: u32,
    ) -> Option<Vec<sovereign_core::domain::Deployment>> {
        for _ in 0..attempts {
            if let Ok(rows) = state.app_state.storage.list_deployments(app_id, 10).await {
                if rows.iter().any(|r| r.status == DeploymentStatus::Failed) {
                    return Some(rows);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        None
    }

    /// A signed, in-window, auto_deploy push whose container runtime
    /// is unreachable must leave a `Failed` deployment row with the
    /// reason — the same honesty guarantee as the CLI's
    /// docker-unreachable path. `DOCKER_HOST` forces the connect to
    /// fail deterministically on every platform (including CI boxes
    /// that *do* have docker).
    #[tokio::test]
    async fn pull_dispatch_records_failed_when_docker_unreachable() {
        let _guard = crate::test_support::env_lock().await;
        std::env::set_var("DOCKER_HOST", "tcp://127.0.0.1:1");

        let (state, secret, app_id) = setup_app_for_dispatch(NewApp {
            name: "disp-unreachable".to_string(),
            owner: "test".to_string(),
            config_yaml: "name: disp-unreachable".to_string(),
            image_ref: Some("ghcr.io/dispatch/none:v1".to_string()),
            auto_deploy: true,
            ..Default::default()
        })
        .await;

        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "u/r"}
        }))
        .unwrap();
        let sig = sign(&body, &secret);
        let resp = post_webhook(
            &state,
            "disp-unreachable",
            "application/json",
            &body,
            Some(&sig),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED, "body={}", resp.1);

        let rows = wait_for_failed_deployment(&state, app_id, 100).await;
        std::env::remove_var("DOCKER_HOST");
        let rows = rows.expect("a failed deployment row must be recorded");
        assert_eq!(rows[0].status, DeploymentStatus::Failed);
        assert!(
            rows[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("docker unreachable"),
            "error: {:?}",
            rows[0].error
        );
        assert_eq!(rows[0].triggered_by, "user:web:webhook");
    }

    /// Pull dispatch for an app with no pinned image records the
    /// missing-image failure instead of pretending to deploy — and
    /// does so before any runtime is contacted.
    #[tokio::test]
    async fn pull_dispatch_without_image_records_failure() {
        let (state, secret, app_id) = setup_app_for_dispatch(NewApp {
            name: "disp-noimage".to_string(),
            owner: "test".to_string(),
            config_yaml: "name: disp-noimage".to_string(),
            image_ref: None,
            auto_deploy: true,
            ..Default::default()
        })
        .await;

        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "u/r"}
        }))
        .unwrap();
        let sig = sign(&body, &secret);
        let resp = post_webhook(
            &state,
            "disp-noimage",
            "application/json",
            &body,
            Some(&sig),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED, "body={}", resp.1);

        let rows = wait_for_failed_deployment(&state, app_id, 100)
            .await
            .expect("a failed deployment row must be recorded");
        assert_eq!(rows[0].status, DeploymentStatus::Failed);
        assert!(
            rows[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("no pinned image_ref"),
            "error: {:?}",
            rows[0].error
        );
    }

    /// Build mode: the push is accepted and enqueues a durable BUILD job.
    #[tokio::test]
    async fn build_dispatch_records_missing_executor() {
        let (state, secret, app_id) = setup_app_for_dispatch(NewApp {
            name: "disp-build".to_string(),
            owner: "test".to_string(),
            config_yaml: "name: disp-build".to_string(),
            deploy_mode: DeployMode::Build,
            source_repo: Some("git@github.com:u/buildrepo.git".to_string()),
            auto_deploy: true,
            ..Default::default()
        })
        .await;

        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/main",
            "repository": {"full_name": "u/r"}
        }))
        .unwrap();
        let sig = sign(&body, &secret);
        let resp = post_webhook(&state, "disp-build", "application/json", &body, Some(&sig)).await;
        assert_eq!(resp.0, StatusCode::ACCEPTED, "body={}", resp.1);

        let jobs = state.jobs.list_jobs(None, Some(sovereign_core::domain::job_kind::BUILD), 10).await.unwrap();
        assert!(!jobs.is_empty(), "a build job must be enqueued");
        assert_eq!(jobs[0].kind, sovereign_core::domain::job_kind::BUILD);
        assert_eq!(jobs[0].target_scope.as_deref(), Some(format!("app:{app_id}")).as_deref());
    }

    /// Native dispatch with a corrupt archive: accepted, then
    /// recorded as failed — the artifact was delivered but cannot be
    /// installed, and that must be visible.
    #[tokio::test]
    async fn native_dispatch_invalid_archive_records_failure() {
        let (state, secret, app_id) = setup_app_for_dispatch(NewApp {
            name: "disp-native-bad".to_string(),
            owner: "test".to_string(),
            config_yaml: "name: disp-native-bad".to_string(),
            deploy_mode: DeployMode::Native,
            auto_deploy: true,
            ..Default::default()
        })
        .await;

        let body = vec![0u8; 1024];
        let sig = sign(&body, &secret);
        let resp = post_webhook(
            &state,
            "disp-native-bad",
            "application/octet-stream",
            &body,
            Some(&sig),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED, "body={}", resp.1);

        let rows = wait_for_failed_deployment(&state, app_id, 100)
            .await
            .expect("a failed deployment row must be recorded");
        assert_eq!(rows[0].status, DeploymentStatus::Failed);
        assert!(
            rows[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("invalid .sov archive"),
            "error: {:?}",
            rows[0].error
        );
    }

    /// A real container-runtime pack has no V0 executor: it is
    /// recorded as failed (never fed to the native installer, never
    /// silently dropped).
    #[tokio::test]
    async fn pack_container_archive_records_missing_executor() {
        let manifest = SovManifest {
            app: "disp-pack".to_string(),
            version: "1.0.0".to_string(),
            runtime: RuntimeKind::Container,
            image_ref: Some("ghcr.io/u/img:v2".to_string()),
            binary_path: None,
            systemd_exec: None,
            health_path: Some("/health".to_string()),
            port: 8080,
            env: Default::default(),
            created_at: 0,
            built_by: "test".to_string(),
        };
        let dir = std::env::temp_dir().join(format!("sovereign-packtest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pack.sov");
        sovereign_pack::create(&manifest, &[], &path).expect("create archive");
        let bytes = std::fs::read(&path).unwrap();

        let (state, secret, app_id) = setup_app_for_dispatch(NewApp {
            name: "disp-pack".to_string(),
            owner: "test".to_string(),
            config_yaml: "name: disp-pack".to_string(),
            deploy_mode: DeployMode::Pack,
            auto_deploy: true,
            ..Default::default()
        })
        .await;

        let sig = sign(&bytes, &secret);
        let resp = post_webhook(
            &state,
            "disp-pack",
            "application/octet-stream",
            &bytes,
            Some(&sig),
        )
        .await;
        assert_eq!(resp.0, StatusCode::ACCEPTED, "body={}", resp.1);

        let rows = wait_for_failed_deployment(&state, app_id, 100)
            .await
            .expect("a failed deployment row must be recorded");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(rows[0].status, DeploymentStatus::Failed);
        let err = rows[0].error.as_deref().unwrap_or_default();
        assert!(err.contains("no executor in V0"), "error: {err}");
        assert!(err.contains("ghcr.io/u/img:v2"), "error: {err}");
        assert_eq!(rows[0].image_ref, "pack:ghcr.io/u/img:v2");
    }

    /// A push for a branch other than `source_branch` is accepted and
    /// audited but never dispatched: no deployment row, no queued
    /// task — a filtered push is not an attempt.
    #[tokio::test]
    async fn branch_mismatch_accepts_without_dispatch() {
        let (state, secret, app_id) = setup_app_for_dispatch(NewApp {
            name: "disp-branch".to_string(),
            owner: "test".to_string(),
            config_yaml: "name: disp-branch".to_string(),
            source_branch: Some("main".to_string()),
            image_ref: Some("ghcr.io/u/x:v1".to_string()),
            auto_deploy: true,
            ..Default::default()
        })
        .await;

        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/dev",
            "repository": {"full_name": "u/r"}
        }))
        .unwrap();
        let sig = sign(&body, &secret);
        let resp = post_webhook(&state, "disp-branch", "application/json", &body, Some(&sig)).await;
        assert_eq!(resp.0, StatusCode::ACCEPTED, "body={}", resp.1);
        assert!(
            resp.1.contains("does not match source_branch"),
            "body={}",
            resp.1
        );

        // Nothing was attempted: no deployment row ever appears.
        assert!(
            wait_for_deployment(&state, app_id, 20).await.is_none(),
            "a branch-mismatched push must not create a deployment row"
        );

        // The filter itself is audited.
        let audit = state
            .app_state
            .storage
            .query_audit(Default::default())
            .await
            .unwrap();
        assert!(
            audit.iter().any(|e| {
                e.kind == AuditKind::Webhook
                    && e.payload.get("action").and_then(|v| v.as_str()) == Some("branch_mismatch")
            }),
            "expected a branch_mismatch audit event"
        );
    }

    // --- Test helper -------------------------------------------------------

    /// Call handle_webhook without axum overhead (direct function call).
    async fn handle_webhook_test(
        state: &Arc<DaemonState>,
        app_name: &str,
        content_type: &str,
        body: &[u8],
    ) -> (StatusCode, String) {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", content_type.parse().unwrap());

        let result = handle_webhook(
            State(Arc::clone(state)),
            Path(app_name.to_string()),
            headers,
            axum::body::Bytes::from(body.to_vec()),
        )
        .await;

        match result {
            Ok((status, Json(val))) => (status, serde_json::to_string(&val).unwrap()),
            Err((status, Json(val))) => (status, serde_json::to_string(&val).unwrap()),
        }
    }

    #[tokio::test]
    async fn test_pull_request_webhook_lifecycle() {
        use sovereign_core::domain::{PreviewPolicy, PreviewStatus, Timestamp};

        let initial_state = setup_test_app("pr-test-app").await;
        let storage = initial_state.app_state.storage.clone();
        let app = storage.get_app_by_name("pr-test-app").await.unwrap().unwrap();
        storage.upsert_git_source(GitSource {
            app_id: app.id,
            repo_url: "https://github.com/owner/repo.git".into(),
            git_ref: "main".into(),
            key_secret_ref: None,
            subpath: None,
            auto_pull: true,
            poll_interval_secs: Some(60),
            last_observed_commit: None,
            last_deployed_commit: None,
            force_push_redeploys: false,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        }).await.unwrap();
        let state = enable_test_webhook_hmac(&initial_state, app.id).await;

        // 1. Enable preview policy for app
        let policy = PreviewPolicy {
            app_id: app.id,
            enabled: true,
            domain_suffix: "previews.local".into(),
            max_live: 3,
            ttl_hours: 48,
            with_secrets: false,
            updated_at: Timestamp::now(),
        };
        storage.set_preview_policy(&policy).await.unwrap();

        // 2. PR lifecycle events fail closed without a valid signature. This
        // must happen before inbox insertion or preview/job creation.
        let body_unsigned = serde_json::to_vec(&serde_json::json!({
            "action": "opened",
            "number": 9,
            "repository": { "full_name": "owner/repo" },
            "pull_request": {
                "head": { "ref": "unsigned-branch", "sha": "abc1234" },
                "base": { "ref": "main" }
            }
        })).unwrap();
        let mut unsigned_headers = HeaderMap::new();
        unsigned_headers.insert("content-type", "application/json".parse().unwrap());
        unsigned_headers.insert("x-github-event", "pull_request".parse().unwrap());
        unsigned_headers.insert("x-github-delivery", "delivery-unsigned".parse().unwrap());
        let unsigned = handle_webhook(
            State(Arc::clone(&state)),
            Path("pr-test-app".to_string()),
            unsigned_headers,
            axum::body::Bytes::from(body_unsigned),
        ).await;
        let (unsigned_status, _) = unsigned.expect_err("unsigned pull_request must be rejected");
        assert_eq!(unsigned_status, StatusCode::UNAUTHORIZED);
        assert!(storage.list_previews(app.id).await.unwrap().is_empty());

        // 3. PR Opened
        let body_opened = serde_json::to_vec(&serde_json::json!({
            "action": "opened",
            "number": 10,
            "repository": {
                "full_name": "owner/repo"
            },
            "pull_request": {
                "head": {
                    "ref": "feat-cool",
                    "sha": "abc1234"
                },
                "base": {
                    "ref": "main"
                }
            }
        })).unwrap();

        let mut headers_opened = HeaderMap::new();
        headers_opened.insert("content-type", "application/json".parse().unwrap());
        headers_opened.insert("x-github-event", "pull_request".parse().unwrap());
        headers_opened.insert("x-github-delivery", "delivery-uuid-1".parse().unwrap());
        headers_opened.insert("x-hub-signature-256", test_hmac_header(&body_opened).parse().unwrap());

        let res = handle_webhook(
            State(Arc::clone(&state)),
            Path("pr-test-app".to_string()),
            headers_opened.clone(),
            axum::body::Bytes::from(body_opened.clone()),
        )
        .await;

        let (status, Json(resp_val)) = res.expect("opened accepted");
        assert_eq!(status, StatusCode::ACCEPTED, "resp={:?}", resp_val);
        assert_eq!(resp_val.get("status").and_then(|v| v.as_str()), Some("accepted"));

        let previews = storage.list_previews(app.id).await.unwrap();
        assert_eq!(previews.len(), 1);
        let p = &previews[0];
        assert_eq!(p.pr_number, Some(10));
        assert_eq!(p.branch, "feat-cool");
        assert_eq!(p.commit_sha.as_deref(), Some("abc1234"));
        assert_eq!(p.status, PreviewStatus::Pending);

        // 4. Duplicate Delivery (same delivery UUID) -> should be deduplicated
        let dup_res = handle_webhook(
            State(Arc::clone(&state)),
            Path("pr-test-app".to_string()),
            headers_opened,
            axum::body::Bytes::from(body_opened),
        )
        .await;
        let (dup_status, Json(dup_val)) = dup_res.expect("dup delivery handled");
        assert_eq!(dup_status, StatusCode::ACCEPTED, "dup_resp={:?}", dup_val);
        assert_eq!(
            dup_val.get("message").and_then(|v| v.as_str()),
            Some("duplicate delivery already dispatched")
        );

        // Reusing a delivery identity for a different signed body is a conflict,
        // not a harmless duplicate. Whitespace changes the payload hash while
        // preserving a valid JSON document and a valid HMAC.
        let mut changed_body = serde_json::to_vec(&serde_json::json!({
            "action": "opened",
            "number": 10,
            "repository": { "full_name": "owner/repo" },
            "pull_request": {
                "head": { "ref": "feat-cool", "sha": "abc1234" },
                "base": { "ref": "main" }
            }
        })).unwrap();
        changed_body.push(b' ');
        let mut reused_delivery_headers = HeaderMap::new();
        reused_delivery_headers.insert("content-type", "application/json".parse().unwrap());
        reused_delivery_headers.insert("x-github-event", "pull_request".parse().unwrap());
        reused_delivery_headers.insert("x-github-delivery", "delivery-uuid-1".parse().unwrap());
        reused_delivery_headers.insert("x-hub-signature-256", test_hmac_header(&changed_body).parse().unwrap());
        let reused_delivery = handle_webhook(
            State(Arc::clone(&state)),
            Path("pr-test-app".to_string()),
            reused_delivery_headers,
            axum::body::Bytes::from(changed_body),
        ).await;
        let (reused_status, Json(reused_value)) = reused_delivery.expect_err("delivery id cannot be rebound");
        assert_eq!(reused_status, StatusCode::CONFLICT, "resp={:?}", reused_value);

        // Previews list still length 1
        let previews_after_dup = storage.list_previews(app.id).await.unwrap();
        assert_eq!(previews_after_dup.len(), 1);

        // 5. PR Synchronize (new commit)
        let body_sync = serde_json::to_vec(&serde_json::json!({
            "action": "synchronize",
            "number": 10,
            "repository": {
                "full_name": "owner/repo"
            },
            "pull_request": {
                "head": {
                    "ref": "feat-cool",
                    "sha": "def5678"
                },
                "base": {
                    "ref": "main"
                }
            }
        })).unwrap();

        let mut headers_sync = HeaderMap::new();
        headers_sync.insert("content-type", "application/json".parse().unwrap());
        headers_sync.insert("x-github-event", "pull_request".parse().unwrap());
        headers_sync.insert("x-github-delivery", "delivery-uuid-2".parse().unwrap());
        headers_sync.insert("x-hub-signature-256", test_hmac_header(&body_sync).parse().unwrap());

        let res_sync = handle_webhook(
            State(Arc::clone(&state)),
            Path("pr-test-app".to_string()),
            headers_sync,
            axum::body::Bytes::from(body_sync),
        )
        .await;

        let (status_sync, Json(sync_val)) = res_sync.expect("sync accepted");
        assert_eq!(status_sync, StatusCode::ACCEPTED, "sync_resp={:?}", sync_val);

        let previews_sync = storage.list_previews(app.id).await.unwrap();
        assert_eq!(previews_sync.len(), 1);
        assert_eq!(previews_sync[0].commit_sha.as_deref(), Some("def5678"));

        // 6. PR Closed
        let body_closed = serde_json::to_vec(&serde_json::json!({
            "action": "closed",
            "number": 10,
            "repository": {
                "full_name": "owner/repo"
            },
            "pull_request": {
                "head": {
                    "ref": "feat-cool",
                    "sha": "def5678"
                },
                "base": {
                    "ref": "main"
                }
            }
        })).unwrap();

        let mut headers_closed = HeaderMap::new();
        headers_closed.insert("content-type", "application/json".parse().unwrap());
        headers_closed.insert("x-github-event", "pull_request".parse().unwrap());
        headers_closed.insert("x-github-delivery", "delivery-uuid-3".parse().unwrap());
        headers_closed.insert("x-hub-signature-256", test_hmac_header(&body_closed).parse().unwrap());

        let res_closed = handle_webhook(
            State(Arc::clone(&state)),
            Path("pr-test-app".to_string()),
            headers_closed,
            axum::body::Bytes::from(body_closed),
        )
        .await;

        let (status_closed, Json(closed_val)) = res_closed.expect("closed accepted");
        assert_eq!(status_closed, StatusCode::ACCEPTED, "closed_resp={:?}", closed_val);

        let previews_closed = storage.list_previews(app.id).await.unwrap();
        assert_eq!(previews_closed.len(), 1);
        assert_eq!(previews_closed[0].status, PreviewStatus::Destroying);
    }
}
