// `Deployment` — the result of a single `sovereign deploy` invocation.
// Has the most important state machine in the product: see
// `docs/architecture.md` §3.1 and `docs/phase-00-mvp.md` F3.

use super::failure::FailureReport;
use super::id::{AppId, DeploymentId, JobId};
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

/// The deployment lifecycle. Every transition must be allowed by
/// [`DeploymentStatus::can_transition_to`]; the storage layer is the
/// single point of enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum DeploymentStatus {
    /// Row created; nothing has happened yet.
    Pending,
    /// Image is being built (BuildKit, in V1.5+).
    Building,
    /// Built image is being pushed to the local registry.
    Pushing,
    /// Container is being created and started.
    Starting,
    /// Container is running and the health check passed.
    Healthy,
    /// Deploy failed; `error` column is populated.
    Failed,
    /// Was `Healthy`, then explicitly rolled back to the prior version.
    RolledBack,
}

impl DeploymentStatus {
    /// Returns `true` iff a transition from `self` to `other` is allowed
    /// by the documented state machine.
    pub fn can_transition_to(self, other: Self) -> bool {
        use DeploymentStatus::*;
        matches!(
            (self, other),
            (Pending, Building)
                | (Building, Pushing)
                | (Pushing, Starting)
                | (Starting, Healthy)
                | (Starting, Failed)
                | (_, Failed)
                | (Healthy, RolledBack)
                | (Failed, RolledBack)
                | (RolledBack, Building)
        )
    }

    /// `true` if this is a terminal state (no further transitions allowed).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Healthy)
    }
}

impl std::fmt::Display for DeploymentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Pending => "pending",
            Self::Building => "building",
            Self::Pushing => "pushing",
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
        };
        f.write_str(s)
    }
}

/// Deploy strategy. `BlueGreen` is the default in V0; rolling is
/// available for stateful apps; `Recreate` drops the old container first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum Strategy {
    /// Stop the old version, start the new.
    Recreate,
    /// Update one replica at a time. V0 surface only; not implemented yet.
    Rolling,
    /// Start the new version alongside the old, shift traffic on health.
    BlueGreen,
}

impl Strategy {
    pub const ALL: &'static [&'static str] = &["recreate", "rolling", "bluegreen"];

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recreate => "recreate",
            Self::Rolling => "rolling",
            Self::BlueGreen => "bluegreen",
        }
    }
}

impl std::str::FromStr for Strategy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "recreate" => Ok(Self::Recreate),
            "rolling" => Ok(Self::Rolling),
            "bluegreen" => Ok(Self::BlueGreen),
            other => Err(format!(
                "invalid strategy `{other}` (expected one of: recreate, rolling, bluegreen)"
            )),
        }
    }
}

impl std::fmt::Display for Strategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single row in the `deployment` table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Deployment {
    pub id: DeploymentId,
    pub app_id: AppId,
    pub image_ref: String,
    pub strategy: Strategy,
    pub status: DeploymentStatus,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// `"user:alice"`, `"system"`, `"web:github"`, …
    pub triggered_by: String,
    /// 0-100, from the ML risk scorer (V2+). `None` in V0.
    pub risk_score: Option<i32>,
    /// JSON `{allow, deny, requires_approval, reason}`. `None` in V0.
    pub policy_decision: Option<serde_json::Value>,
    pub error: Option<String>,
    /// Set on rollback-marker deployments (F5). Points to the
    /// deployment that was current at the time of the rollback (the
    /// version we replaced). `None` for normal deploys.
    pub target_deployment_id: Option<DeploymentId>,
    /// The loopback port this deployment's container was actually
    /// published on.
    ///
    /// `None` until the container is created and the runtime reports
    /// the binding. The app's *container* port is
    /// [`crate::domain::App::port`]; this is where it landed on the
    /// host. Keeping the two apart is what lets a blue-green deploy
    /// run the old and the new version at the same time.
    pub host_port: Option<u16>,
    /// Optimistic-concurrency token.
    pub version: i64,
    /// Job that executed this deployment.
    pub job_id: Option<JobId>,
    /// Structured failure report when status is Failed.
    pub failure: Option<FailureReport>,
}

impl<'r> sqlx::FromRow<'r, sqlx::sqlite::SqliteRow> for Deployment {
    fn from_row(row: &'r sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        let id: DeploymentId = row.try_get("id")?;
        let app_id: AppId = row.try_get("app_id")?;
        let image_ref: String = row.try_get("image_ref")?;
        let strategy: Strategy = row.try_get("strategy")?;
        let status: DeploymentStatus = row.try_get("status")?;
        let started_at: Timestamp = row.try_get("started_at")?;
        let finished_at: Option<Timestamp> = row.try_get("finished_at")?;
        let triggered_by: String = row.try_get("triggered_by")?;
        let risk_score: Option<i32> = row.try_get("risk_score")?;
        let policy_decision: Option<serde_json::Value> = row.try_get("policy_decision")?;
        let error: Option<String> = row.try_get("error")?;
        let target_deployment_id: Option<DeploymentId> = row.try_get("target_deployment_id")?;
        let host_port: Option<u16> = row.try_get::<Option<i64>, _>("host_port")?.map(|p| p as u16);
        let version: i64 = row.try_get("version")?;
        let job_id: Option<JobId> = row.try_get("job_id")?;
        let failure_json: Option<String> = row.try_get("failure_json")?;
        let failure: Option<FailureReport> = match failure_json {
            Some(s) => match serde_json::from_str::<FailureReport>(&s) {
                Ok(r) => Some(r),
                Err(e) => return Err(sqlx::Error::Decode(Box::new(e))),
            },
            None => None,
        };

        Ok(Deployment {
            id,
            app_id,
            image_ref,
            strategy,
            status,
            started_at,
            finished_at,
            triggered_by,
            risk_score,
            policy_decision,
            error,
            target_deployment_id,
            host_port,
            version,
            job_id,
            failure,
        })
    }
}

/// Input to [`crate::ports::StoragePort::begin_deployment`].
#[derive(Debug, Clone)]
pub struct NewDeployment {
    pub app_id: AppId,
    pub image_ref: String,
    pub strategy: Strategy,
    pub triggered_by: String,
    pub risk_score: Option<i32>,
    pub job_id: Option<JobId>,
}

/// Used by the state-machine transitions in `transition_deployment`.
///
/// The `error` field is required when transitioning to `Failed`.
#[derive(Debug, Clone)]
pub struct DeploymentEvent {
    pub to: DeploymentStatus,
    pub error: Option<String>,
    pub failure: Option<FailureReport>,
    pub actor: String,
}

/// The per-app deploy lease.
///
/// Only ONE deployment (deploy *or* rollback) may mutate an app at a
/// time — the "Apps & Deploy" contract's invariant. The lease is two
/// columns on the `app` row (`deploy_lease_triggered_by`,
/// `deploy_lease_at`), claimed with a CAS so it is durable across
/// processes and daemon restarts — an in-memory mutex would be gone
/// after a crash, leaving two deploys racing the active revision.
///
/// A lease left behind by a crashed operator/daemon is released by
/// `use_cases::recover::reconcile_on_start` once it is older than the
/// reconciliation grace period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct DeployLease {
    pub app_id: AppId,
    /// Display name of the app (resolved in the same query as the id).
    pub app_name: String,
    /// Who holds it (`"user:<id>"`, `"web:<dispatch>"`, …). Same format
    /// as `deployment.triggered_by`.
    pub holder: String,
    /// Unix seconds when the lease was claimed.
    pub started_at: Timestamp,
}

/// The closed vocabulary for `deployment.triggered_by` (V7 attribution, doc 07 §6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TriggeredBy {
    /// Manual CLI invocation: `cli:{username}` (or legacy `user:{username}`).
    Cli(String),
    /// Automatic rollback triggered by health check failure: `auto:health`.
    AutoHealth,
    /// Automatic update check / deployment: `auto:update`.
    AutoUpdate,
    /// ChatOps bot command: `chatops:{username}`.
    Chatops(String),
    /// External git webhook: `webhook` (or `web:webhook`).
    Webhook,
    /// Direct API call: `api:{token_label}`.
    Api(String),
    /// Background system task: `system:{component}` (or `system`).
    System(String),
}

impl TriggeredBy {
    /// Parse a string into a validated `TriggeredBy`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("triggered_by must not be empty".to_string());
        }
        if trimmed == "auto:health" {
            return Ok(Self::AutoHealth);
        }
        if trimmed == "auto:update" {
            return Ok(Self::AutoUpdate);
        }
        if trimmed == "webhook" || trimmed == "web:webhook" || trimmed == "user:web:webhook" {
            return Ok(Self::Webhook);
        }
        if trimmed == "system" {
            return Ok(Self::System("daemon".to_string()));
        }
        if let Some(user) = trimmed.strip_prefix("cli:") {
            if user.is_empty() {
                return Err("cli: triggered_by missing username".to_string());
            }
            return Ok(Self::Cli(user.to_string()));
        }
        if let Some(user) = trimmed.strip_prefix("user:") {
            if user.is_empty() {
                return Err("user: triggered_by missing username".to_string());
            }
            return Ok(Self::Cli(user.to_string()));
        }
        if let Some(user) = trimmed.strip_prefix("chatops:") {
            if user.is_empty() {
                return Err("chatops: triggered_by missing username".to_string());
            }
            return Ok(Self::Chatops(user.to_string()));
        }
        if let Some(token) = trimmed.strip_prefix("api:") {
            if token.is_empty() {
                return Err("api: triggered_by missing token label".to_string());
            }
            return Ok(Self::Api(token.to_string()));
        }
        if let Some(comp) = trimmed.strip_prefix("system:") {
            if comp.is_empty() {
                return Err("system: triggered_by missing component".to_string());
            }
            return Ok(Self::System(comp.to_string()));
        }

        Err(format!(
            "invalid triggered_by '{s}': expected prefix cli:, auto:health, auto:update, chatops:, webhook, api:, or system:"
        ))
    }
}

impl std::fmt::Display for TriggeredBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cli(u) => write!(f, "cli:{u}"),
            Self::AutoHealth => write!(f, "auto:health"),
            Self::AutoUpdate => write!(f, "auto:update"),
            Self::Chatops(u) => write!(f, "chatops:{u}"),
            Self::Webhook => write!(f, "webhook"),
            Self::Api(t) => write!(f, "api:{t}"),
            Self::System(c) => write!(f, "system:{c}"),
        }
    }
}

impl std::str::FromStr for TriggeredBy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for TriggeredBy {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<TriggeredBy> for String {
    fn from(t: TriggeredBy) -> Self {
        t.to_string()
    }
}

impl DeploymentStatus {
    /// True for the statuses that mean "a deployment is moving and
    /// could still end in `Healthy`". The startup reconciler sweeps
    /// rows in any of these states and fails them honestly (the
    /// candidate was interrupted; its liveness cannot be re-verified).
    pub fn is_in_progress(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Building | Self::Pushing | Self::Starting
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_state_machine() {
        use DeploymentStatus::*;
        // The happy path.
        assert!(Pending.can_transition_to(Building));
        assert!(Building.can_transition_to(Pushing));
        assert!(Pushing.can_transition_to(Starting));
        assert!(Starting.can_transition_to(Healthy));
        // Starting can fail.
        assert!(Starting.can_transition_to(Failed));
        // Anything can fail.
        assert!(Pending.can_transition_to(Failed));
        assert!(Building.can_transition_to(Failed));
        assert!(Pushing.can_transition_to(Failed));
        // Rollback is allowed from Healthy or Failed.
        assert!(Healthy.can_transition_to(RolledBack));
        assert!(Failed.can_transition_to(RolledBack));
        // A re-deploy from a rolled-back state.
        assert!(RolledBack.can_transition_to(Building));
        // Skipping states is forbidden.
        assert!(!Pending.can_transition_to(Healthy));
        assert!(!Pending.can_transition_to(Starting));
        assert!(!Building.can_transition_to(Healthy));
        // Backwards transitions are forbidden.
        assert!(!Building.can_transition_to(Pending));
        assert!(!Healthy.can_transition_to(Pending));
    }

    #[test]
    fn strategy_str_roundtrip() {
        for s in [Strategy::Recreate, Strategy::Rolling, Strategy::BlueGreen] {
            let back: Strategy = s.to_string().parse().unwrap();
            assert_eq!(s, back);
        }
    }

    #[test]
    fn in_progress_status_is_bounded_to_pre_terminal_states() {
        use DeploymentStatus::*;
        for s in [Pending, Building, Pushing, Starting] {
            assert!(s.is_in_progress(), "{s} must count as in-progress");
            assert!(!s.is_terminal());
        }
        for s in [Healthy, Failed, RolledBack] {
            assert!(!s.is_in_progress(), "{s} must NOT count as in-progress");
        }
    }

    #[test]
    fn deploy_lease_serializes_the_holder() {
        let lease = DeployLease {
            app_id: AppId::generate(),
            app_name: "api".to_string(),
            holder: "user:alice".to_string(),
            started_at: Timestamp::now(),
        };
        let json = serde_json::to_string(&lease).unwrap();
        assert!(json.contains("user:alice"));
        assert!(json.contains("api"));
    }

    #[test]
    fn triggered_by_closed_vocabulary() {
        assert_eq!(
            TriggeredBy::parse("cli:alice").unwrap(),
            TriggeredBy::Cli("alice".into())
        );
        assert_eq!(
            TriggeredBy::parse("user:bob").unwrap(),
            TriggeredBy::Cli("bob".into())
        );
        assert_eq!(
            TriggeredBy::parse("auto:health").unwrap(),
            TriggeredBy::AutoHealth
        );
        assert_eq!(
            TriggeredBy::parse("auto:update").unwrap(),
            TriggeredBy::AutoUpdate
        );
        assert_eq!(
            TriggeredBy::parse("chatops:slack_bot").unwrap(),
            TriggeredBy::Chatops("slack_bot".into())
        );
        assert_eq!(TriggeredBy::parse("webhook").unwrap(), TriggeredBy::Webhook);
        assert_eq!(
            TriggeredBy::parse("api:tok_prod").unwrap(),
            TriggeredBy::Api("tok_prod".into())
        );
        assert_eq!(
            TriggeredBy::parse("system:cron").unwrap(),
            TriggeredBy::System("cron".into())
        );
        assert_eq!(
            TriggeredBy::parse("system").unwrap(),
            TriggeredBy::System("daemon".into())
        );
        assert!(TriggeredBy::parse("random_garbage").is_err());
        assert!(TriggeredBy::parse("").is_err());
    }
}
