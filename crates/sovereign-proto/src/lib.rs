//! Wire types (REST/JSON DTOs) shared between the binary and the control plane.
//!
//! Per `docs/architecture.md` §4, all API traffic is REST + JSON, URL-prefix
//! `/v1`, cursor-paginated. The DTOs live here so the binary and the control
//! plane can never drift.
//!
//! F1 only stubs the version endpoint. F2 will add the full endpoint catalog
//! per `docs/architecture.md` §4.1.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use serde::{Deserialize, Serialize};

/// `GET /v1/version` response.
///
/// The fields are owned `String`s, not `&'static str`. A wire DTO has
/// to be deserializable from a runtime-owned buffer, and `&'static
/// str` fields made `Deserialize` unusable: the borrow had to live
/// for `'static`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionResponse {
    /// The binary version, e.g. "0.1.0".
    pub version: String,
    /// The git commit SHA, if available.
    pub commit: Option<String>,
    /// The build target, e.g. "x86_64-unknown-linux-musl". `None` if the
    /// `VERGEN_BUILD_TARGET` env var was not set at compile time (i.e. no
    /// `vergen` build script was used for the build).
    pub target: Option<String>,
    /// The build profile, "release" or "dev".
    pub profile: String,
}

// ---------------------------------------------------------------------------
// Dashboard (TUI + web UI snapshot)
// ---------------------------------------------------------------------------

/// `GET /api/v1/dashboard` response: one round-trip snapshot of
/// everything the dashboards render. The daemon builds it; both
/// `sovereign-tui` and `sovereign-ui` consume it. Statuses are strings
/// (not enums) so a newer daemon can report a state an older client
/// has never seen without breaking deserialization.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DashboardResponse {
    /// Every registered server.
    pub servers: Vec<ServerSummary>,
    /// Every registered app.
    pub apps: Vec<AppSummary>,
    /// Recent deployments across all apps, newest first.
    pub deploys: Vec<DeploySummary>,
    /// Secret KEYS only — values never cross the wire.
    pub secrets: Vec<SecretSummary>,
    /// Last-hour resource metrics per app.
    pub metrics: Vec<MetricsSummary>,
    /// The orchestrator's durable work, newest first. A reader for the
    /// dashboards only — `sovereign job` is the surface that steers it.
    /// `default` so a client built against this DTO can still talk to a
    /// daemon that predates the engine.
    #[serde(default)]
    pub jobs: Vec<JobSummary>,
    /// Snapshot time, unix seconds.
    pub last_updated_unix: i64,
}

/// A server row on the dashboard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerSummary {
    /// Server id (string form).
    pub id: String,
    /// Hostname.
    pub hostname: String,
    /// Role (`control-plane`, `worker`, ...).
    pub role: String,
    /// Status (`healthy`, `unreachable`, ...).
    pub status: String,
    /// Last heartbeat, unix seconds.
    pub last_heartbeat_unix: Option<i64>,
    /// Pre-rendered "3m ago" form (the server does the humanizing so
    /// clients stay dumb).
    pub last_heartbeat_human: Option<String>,
    /// Running agent version, if known.
    #[serde(default)]
    pub version: Option<String>,
    /// Host update policy channel (e.g. stable, rc, nightly).
    #[serde(default)]
    pub channel: Option<String>,
    /// Pinned version, if held.
    #[serde(default)]
    pub pinned_version: Option<String>,
    /// Whether the host is behind the current release.
    #[serde(default)]
    pub behind: bool,
}

/// An app row on the dashboard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppSummary {
    /// App id (string form).
    pub id: String,
    /// App name.
    pub name: String,
    /// Owner principal.
    pub owner: String,
    /// Status (`active`, `stopped`, ...).
    pub status: String,
    /// Currently deployed image, if any.
    pub current_image: Option<String>,
    /// Last deploy time, unix seconds.
    pub deployed_at: Option<i64>,
}

/// A deployment row on the dashboard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeploySummary {
    /// Deployment id (string form).
    pub id: String,
    /// Owning app name.
    pub app: String,
    /// Image reference.
    pub image: String,
    /// Status (`succeeded`, `failed`, `in_progress`, ...).
    pub status: String,
    /// Start time, unix seconds.
    pub started_at: i64,
    /// Finish time, unix seconds, when terminal.
    pub finished_at: Option<i64>,
    /// Who triggered it (`user:alice`, `web:github`, `system`).
    pub triggered_by: String,
    /// Durable job that executed this deployment; absent for legacy/direct rows.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Structured diagnostic for a failed deployment.
    #[serde(default)]
    pub failure: Option<DeployFailureSummary>,
}

/// Safe, typed deployment failure detail exposed to dashboard clients.
/// This contains diagnostic metadata only; no secret values or credentials.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeployFailureSummary {
    pub step: String,
    pub code: String,
    pub class: String,
    pub message: String,
    #[serde(default)]
    pub hint: Option<String>,
    #[serde(default)]
    pub upstream: Option<String>,
}

/// A secret row — KEY ONLY. Ciphertext and plaintext never leave the
/// daemon over this endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SecretSummary {
    /// Owning app name.
    pub app: String,
    /// Secret key name.
    pub key: String,
    /// Status (`active`, `rotating`, `retired`).
    pub status: String,
}

/// A metrics row on the dashboard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricsSummary {
    /// Owning app name.
    pub app: String,
    /// Window start, unix seconds.
    pub window_start: i64,
    /// p50 CPU percent.
    pub p50_cpu: f32,
    /// p95 CPU percent.
    pub p95_cpu: f32,
    /// p99 CPU percent.
    pub p99_cpu: f32,
    /// p50 RSS, MiB.
    pub p50_rss_mib: i64,
    /// p95 RSS, MiB.
    pub p95_rss_mib: i64,
    /// p99 RSS, MiB.
    pub p99_rss_mib: i64,
    /// p99 requests/second.
    pub p99_rps: f32,
    /// Throttle events in the window.
    pub throttles: i64,
}

/// A `job` row on the dashboard — the orchestrator's unit of durable work.
///
/// Deliberately a *summary*, and read-only by contract: nothing here is
/// enough to steer a job (no fencing token, no lease semantics), and the
/// client that wants to change one calls the CLI or the API that performs
/// the guarded transition. Error text is included because it is the whole
/// reason an operator opens the page.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobSummary {
    /// Job id (string form).
    pub id: String,
    /// What kind of work (`deploy`, `routes.reconcile`, `certs.renew`, ...).
    pub kind: String,
    /// Execution state (`queued`, `running`, `ambiguous`, `needs_operator`,
    /// ...). Not the domain status: a failed `deploy` with the old version
    /// still serving is a legitimate outcome.
    pub state: String,
    /// Resource this job serializes against (`app:<uuid>`), if any. `None`
    /// is a job whose effect is globally idempotent.
    pub target_scope: Option<String>,
    /// Attempts *started*, so this counts lease acquisitions.
    pub attempt: i64,
    /// The budget the attempt count is measured against.
    pub max_attempts: i64,
    /// Whether an operator has asked it to stop at the next step boundary.
    pub cancel_requested: bool,
    /// Who submitted it (`cli`, `web:github`, `schedule:<id>`).
    pub created_by: String,
    /// Submission time, unix seconds.
    pub created_at: i64,
    /// Last transition, unix seconds.
    pub updated_at: i64,
    /// Pre-rendered "3m ago" form of `updated_at`, so clients stay dumb.
    pub updated_human: Option<String>,
    /// Failure class (`retryable`, `permanent`, `ambiguous`, ...) when the
    /// last attempt failed.
    pub error_class: Option<String>,
    /// Last failure, operator-facing and already redacted at the source.
    pub error: Option<String>,
}

impl VersionResponse {
    /// Build a `VersionResponse` from compile-time `CARGO_PKG_*` env vars.
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            commit: option_env!("GIT_COMMIT").map(str::to_string),
            target: option_env!("VERGEN_BUILD_TARGET").map(str::to_string),
            profile: if cfg!(debug_assertions) {
                "dev".to_string()
            } else {
                "release".to_string()
            },
        }
    }
}

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire contract between the daemon and its clients. These
    /// DTOs are the shared vocabulary of the binary and the control
    /// plane; if they drift, a TUI or a web UI silently renders the
    /// wrong thing. Round-tripping them here is the cheapest guard
    /// against that.
    fn sample_dashboard() -> DashboardResponse {
        DashboardResponse {
            servers: vec![ServerSummary {
                id: "srv-1".into(),
                hostname: "node-1.example.com".into(),
                role: "control-plane".into(),
                status: "healthy".into(),
                last_heartbeat_unix: Some(1_700_000_000),
                last_heartbeat_human: Some("3m ago".into()),
                version: Some("0.1.0".into()),
                channel: Some("stable".into()),
                pinned_version: None,
                behind: false,
            }],
            apps: vec![AppSummary {
                id: "app-1".into(),
                name: "api".into(),
                owner: "team:platform".into(),
                status: "active".into(),
                current_image: Some("ghcr.io/me/api:v1".into()),
                deployed_at: Some(1_700_000_001),
            }],
            deploys: vec![DeploySummary {
                id: "dep-1".into(),
                app: "api".into(),
                image: "ghcr.io/me/api:v1".into(),
                status: "failed".into(),
                started_at: 1_700_000_000,
                finished_at: Some(1_700_000_042),
                triggered_by: "user:alice".into(),
                job_id: Some("job-1".into()),
                failure: Some(DeployFailureSummary {
                    step: "healthy".into(),
                    code: "health_status".into(),
                    class: "permanent".into(),
                    message: "http 404".into(),
                    hint: Some("check app.yaml health_path".into()),
                    upstream: None,
                }),
            }],
            // KEY ONLY — the daemon must never put a value here.
            secrets: vec![SecretSummary {
                app: "api".into(),
                key: "DATABASE_URL".into(),
                status: "active".into(),
            }],
            metrics: vec![MetricsSummary {
                app: "api".into(),
                window_start: 1_699_999_600,
                p50_cpu: 1.5,
                p95_cpu: 9.5,
                p99_cpu: 19.5,
                p50_rss_mib: 128,
                p95_rss_mib: 256,
                p99_rss_mib: 512,
                p99_rps: 42.5,
                throttles: 0,
            }],
            jobs: vec![JobSummary {
                id: "job-1".into(),
                kind: "deploy".into(),
                state: "needs_operator".into(),
                target_scope: Some("app:app-1".into()),
                attempt: 2,
                max_attempts: 3,
                cancel_requested: false,
                created_by: "user:alice".into(),
                created_at: 1_700_000_000,
                updated_at: 1_700_000_099,
                updated_human: Some("1m ago".into()),
                error_class: Some("needs_operator".into()),
                error: Some("registry credentials were revoked".into()),
            }],
            last_updated_unix: 1_700_000_100,
        }
    }

    /// The dashboard must survive a JSON round-trip unchanged: the
    /// daemon serialises it and the TUI and web UI deserialise it.
    #[test]
    fn dashboard_round_trips_through_json() {
        let original = sample_dashboard();
        let json = serde_json::to_string(&original).expect("serialize");
        let back: DashboardResponse = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.apps.len(), original.apps.len());
        assert_eq!(back.apps[0].name, "api");
        assert_eq!(
            back.apps[0].current_image.as_deref(),
            Some("ghcr.io/me/api:v1")
        );
        assert_eq!(back.deploys[0].status, "failed");
        assert_eq!(back.deploys[0].finished_at, Some(1_700_000_042));
        assert_eq!(back.deploys[0].job_id.as_deref(), Some("job-1"));
        assert_eq!(back.deploys[0].failure.as_ref().map(|f| f.code.as_str()), Some("health_status"));
        assert_eq!(
            back.servers[0].last_heartbeat_human.as_deref(),
            Some("3m ago")
        );
        assert_eq!(back.metrics[0].p99_rps, 42.5);
        assert_eq!(back.jobs[0].state, "needs_operator");
        assert_eq!(back.jobs[0].error_class.as_deref(), Some("needs_operator"));
        assert_eq!(back.last_updated_unix, 1_700_000_100);
    }

    /// The secret list must carry keys only. A value field appearing
    /// in the wire format is a credential leak, so the DTO is
    /// asserted to have no field that could hold one.
    #[test]
    fn the_secret_summary_carries_no_value() {
        let summary = SecretSummary {
            app: "api".into(),
            key: "DATABASE_URL".into(),
            status: "active".into(),
        };
        let json = serde_json::to_string(&summary).expect("serialize");
        assert!(json.contains("DATABASE_URL"), "the key must be present");
        assert!(
            !json.to_lowercase().contains("value"),
            "a secret summary must not carry a value field: {json}"
        );
        assert!(
            !json.to_lowercase().contains("ciphertext"),
            "a secret summary must not carry ciphertext: {json}"
        );
        assert!(
            !json.to_lowercase().contains("plaintext"),
            "a secret summary must not carry plaintext: {json}"
        );
    }

    /// The whole dashboard, serialised, must not contain anything
    /// that looks like a secret value either.
    #[test]
    fn the_dashboard_carries_no_secret_values() {
        let json = serde_json::to_string(&sample_dashboard()).expect("serialize");
        let lower = json.to_lowercase();
        for forbidden in ["\"value\"", "ciphertext", "plaintext", "password"] {
            assert!(
                !lower.contains(forbidden),
                "the dashboard must not contain {forbidden}: {json}"
            );
        }
    }

    /// A newer daemon may report a status an older client has never
    /// seen. The statuses are plain strings precisely so that an
    /// unknown value deserializes instead of failing.
    #[test]
    fn an_unknown_status_does_not_break_deserialization() {
        let json = r#"{
            "servers": [],
            "apps": [{"id":"a","name":"api","owner":"system","status":"quantum-superposition","current_image":null,"deployed_at":null}],
            "deploys": [],
            "secrets": [],
            "metrics": [],
            "last_updated_unix": 0
        }"#;
        let parsed: DashboardResponse = serde_json::from_str(json).expect("must deserialize");
        assert_eq!(parsed.apps[0].status, "quantum-superposition");
    }

    /// A missing optional field must default rather than fail — an
    /// older daemon that does not send `deployed_at` must still be
    /// readable.
    #[test]
    fn missing_optional_fields_default() {
        let json = r#"{
            "servers": [],
            "apps": [{"id":"a","name":"api","owner":"system","status":"active"}],
            "deploys": [],
            "secrets": [],
            "metrics": [],
            "last_updated_unix": 0
        }"#;
        let parsed: DashboardResponse = serde_json::from_str(json).expect("must deserialize");
        assert_eq!(parsed.apps[0].current_image, None);
        assert_eq!(parsed.apps[0].deployed_at, None);
        assert!(parsed.jobs.is_empty(), "a pre-engine daemon reads as no jobs, not as an error");
    }

    /// The dashboard's job list is a *reader*, not a control surface. A
    /// fencing token or lease in the payload would let a UI write
    /// progress as if it owned the attempt — the exact corruption fencing
    /// exists to prevent — so the DTO must not have a field that could.
    #[test]
    fn a_job_summary_cannot_steal_a_lease() {
        let json = serde_json::to_string(&sample_dashboard().jobs[0].clone()).expect("serialize");
        for forbidden in ["fencing", "lease_owner", "token", "checkpoint"] {
            assert!(
                !json.to_lowercase().contains(forbidden),
                "a summary must not carry {forbidden}: {json}"
            );
        }
    }

    /// The version response reports the compile-time version and the
    /// build profile.
    #[test]
    fn version_response_reports_the_crate_version() {
        let v = VersionResponse::current();
        assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
        assert!(v.profile == "dev" || v.profile == "release");
    }

    /// The version response must survive a round-trip too — the
    /// daemon serves it over HTTP.
    #[test]
    fn version_response_round_trips() {
        let original = VersionResponse::current();
        let json = serde_json::to_string(&original).expect("serialize");
        let back: VersionResponse = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.version, original.version);
        assert_eq!(back.profile, original.profile);
    }
}
