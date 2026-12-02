// `StoragePort` — the only port the use cases know about. Per
// `docs/architecture.md` §1.3, the trait is **one** big trait (it
// may grow, but it stays in one file). All I/O — including the audit
// append — flows through this trait. Concrete adapters (SQLite V0,
// rqlite V2) implement it.

use std::path::Path;

use async_trait::async_trait;

use crate::domain::{
    ApiToken, App, AppId, AppKind, AppMetric, AppStatus, AppUpdate, AuditEvent, AuditQuery, Backup, BackupArtifact,
    BackupId, BackupSet, BackupSetState, BackupStatus, CloudCredential, DeployLease, Deployment, DeploymentEvent, DeploymentStatus,
    DeploymentId, Domain, DomainId, FailureReport, GitSource, JobId, LoginThrottleState, NewApp, NewBackup,
    NewDeployment, NewDomain, NewSecret, NewServer, NewSshKey, NewUser, PreviewEnvironment, PreviewId,
    PreviewPolicy, PreviewStatus, ProxyEngine, RetentionReport, Secret, SecretId, SecretStatus, Server,
    AdvanceRemoteDeploymentSaga, NewRemoteDeploymentSaga, NewRemoteDeploymentStepReceipt,
    RemoteDeploymentSaga, RemoteDeploymentSagaEvent, RemoteDeploymentStepReceipt,
    ServerCredential, ServerId, ServerStatus, SshKey, SshKeyId, Timestamp, TlsMode, User, UserId, UserRole,
};
use crate::error::AppError;

/// One row of the read-optimized route inventory. A row with `hostname = None`
/// represents the app's generated default host (only when it has no verified
/// custom domains). Rows are returned in deterministic app/hostname order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteInventoryRow {
    pub app_id: AppId,
    pub app_name: String,
    pub app_status: AppStatus,
    pub host_port: Option<u16>,
    pub hostname: Option<String>,
    pub route_timeout_secs: Option<u32>,
    pub rate_limit_rps: Option<u32>,
    pub rate_limit_burst: Option<u32>,
}

/// The single state-mutation port. Every use case that needs to read
/// or write state takes a `&dyn StoragePort`. The composition root
/// in `main.rs` is the only place that names a concrete implementation.
///
/// All methods are `async` and return `Result<T, AppError>`. Optimistic
/// concurrency is the caller's responsibility: every mutating method
/// that takes a `version` will return `AppError::Conflict` on mismatch.
#[async_trait]
pub trait StoragePort: Send + Sync {
    // --- meta ----------------------------------------------------------------

    /// Returns the storage backend's `PRAGMA user_version` (i.e. the
    /// current migration level). `None` for backends that don't track
    /// it.
    async fn schema_version(&self) -> Result<Option<i64>, AppError>;

    /// Returns the names of the core tables that exist in the database.
    /// Used by `sovereign doctor` to confirm the 7 tables are present.
    async fn core_tables(&self) -> Result<Vec<String>, AppError>;

    // --- app -----------------------------------------------------------------

    async fn get_app(&self, id: AppId) -> Result<Option<App>, AppError>;

    /// Fetch an app's isolation and runtime configuration.
    /// If no explicit row exists, returns `AppRuntimeConfig::default()`.
    async fn get_app_runtime_config(
        &self,
        _app_id: AppId,
    ) -> Result<crate::domain::AppRuntimeConfig, AppError> {
        Ok(crate::domain::AppRuntimeConfig::default())
    }

    /// Upsert an app's isolation and runtime configuration (including declared mounts).
    async fn set_app_runtime_config(
        &self,
        _app_id: AppId,
        _config: &crate::domain::AppRuntimeConfig,
    ) -> Result<(), AppError> {
        Ok(())
    }

    /// Fetch an app by its (globally unique, human-readable) name.
    async fn get_app_by_name(&self, name: &str) -> Result<Option<App>, AppError>;

    /// List apps, optionally filtered by owner (substring match against
    /// `app.owner` to support the `"team:<name>"` case).
    async fn list_apps(&self, owner: Option<&str>) -> Result<Vec<App>, AppError>;

    async fn create_app(&self, new: NewApp, actor: &str) -> Result<App, AppError>;

    /// Optimistic-concurrency update. The row is updated only if
    /// `expected_version` matches the row's current `version`. On
    /// mismatch: `AppError::Conflict("app", current_version)`.
    async fn update_app(
        &self,
        id: AppId,
        update: AppUpdate,
        expected_version: i64,
        actor: &str,
    ) -> Result<App, AppError>;

    /// Soft-delete: sets `status = Archived` and bumps `version`. The
    /// row is **never** physically removed (audit trail integrity).
    async fn archive_app(
        &self,
        id: AppId,
        expected_version: i64,
        actor: &str,
    ) -> Result<App, AppError>;

    // --- deployment ----------------------------------------------------------

    /// Create a new deployment in `Pending` state. The actor and the
    /// initial audit row are recorded atomically.
    async fn begin_deployment(
        &self,
        new: NewDeployment,
        actor: &str,
    ) -> Result<Deployment, AppError>;

    /// Apply a state-machine transition. The transition is rejected
    /// with `AppError::InvalidTransition` if the documented state
    /// machine forbids it. The mutation and the audit append happen
    /// in the same transaction.
    async fn transition_deployment(
        &self,
        id: DeploymentId,
        event: DeploymentEvent,
        actor: &str,
    ) -> Result<Deployment, AppError>;

    async fn get_deployment(&self, id: DeploymentId) -> Result<Option<Deployment>, AppError>;

    /// Most recent first, capped at `limit`.
    async fn list_deployments(&self, app: AppId, limit: u32) -> Result<Vec<Deployment>, AppError>;

    /// The most recent `Healthy` deployment for the app — i.e. what's
    /// currently serving. `None` if the app has never had a healthy
    /// deploy. F5's `get_current_deployment`.
    async fn get_current_deployment(&self, app: AppId) -> Result<Option<Deployment>, AppError>;

    /// `Healthy` deployments that started strictly before `before`,
    /// newest first, capped at `limit`. F5 rollback uses this to find
    /// the "previous version" to roll back to.
    ///
    /// Note the one-second resolution of `started_at`: two deploys
    /// inside the same second tie, and the strict `<` then skips the
    /// earlier one. Prefer
    /// [`StoragePort::list_healthy_deployments_before_id`] when the
    /// reference point is a specific deployment.
    async fn list_healthy_deployments_before(
        &self,
        app: AppId,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Deployment>, AppError>;

    /// `Healthy` deployments for the app that were **created** before
    /// the given deployment, newest first, capped at `limit`.
    ///
    /// This is the precise form of
    /// [`StoragePort::list_healthy_deployments_before`]. Ordering is
    /// by insertion, not by `started_at`, so the "previous version"
    /// lookup is exact even when two deploys land in the same second
    /// — a real case: an operator re-deploys immediately after a
    /// failure, and the timestamp predicate reports "no previous
    /// healthy deployment" for an app that plainly has one.
    async fn list_healthy_deployments_before_id(
        &self,
        app: AppId,
        before: DeploymentId,
        limit: u32,
    ) -> Result<Vec<Deployment>, AppError>;

    /// Set the `target_deployment_id` on an existing deployment. F5
    /// rollback uses this to record "this rollback replaced
    /// deployment X". Bumps the version. The audit append is in the
    /// same transaction.
    async fn set_rollback_target(
        &self,
        id: DeploymentId,
        target: DeploymentId,
        actor: &str,
    ) -> Result<Deployment, AppError>;

    /// Record the loopback port a deployment's container was actually
    /// published on.
    ///
    /// The host port is chosen by the runtime at container-create time
    /// (ephemeral, so blue-green can run two versions at once), so
    /// the deploy use case writes it back here once the runtime
    /// reports the binding. Every consumer of "where is this app
    /// listening" — the proxy route, the log tail, `sovereign domain
    /// add` — reads this one number.
    async fn set_deployment_host_port(
        &self,
        id: DeploymentId,
        host_port: u16,
        actor: &str,
    ) -> Result<Deployment, AppError>;

    /// Associate an orchestrator job with a deployment.
    async fn set_deployment_job_id(
        &self,
        id: DeploymentId,
        job_id: JobId,
    ) -> Result<(), AppError>;

    /// Find a deployment by the job id that executed it.
    async fn get_deployment_by_job_id(
        &self,
        job_id: JobId,
    ) -> Result<Option<Deployment>, AppError>;

    /// Record a structured failure report for a deployment.
    async fn set_deployment_failure(
        &self,
        id: DeploymentId,
        failure: &FailureReport,
    ) -> Result<(), AppError>;

    // --- remote deployment saga (P11.13–P11.20) ------------------------------

    /// Persist a secret-free remote deployment intent and its generation-1
    /// event atomically. Unsupported storage adapters fail closed.
    async fn create_remote_deployment_saga(
        &self,
        _new: NewRemoteDeploymentSaga,
    ) -> Result<RemoteDeploymentSaga, AppError> {
        Err(AppError::unsupported("remote deployment saga persistence is not supported by this storage adapter"))
    }

    /// Advance a remote deployment saga with generation CAS and a monotonic
    /// fencing token. The phase transition and append-only event must commit
    /// in one transaction.
    async fn advance_remote_deployment_saga(
        &self,
        _update: AdvanceRemoteDeploymentSaga,
    ) -> Result<RemoteDeploymentSaga, AppError> {
        Err(AppError::unsupported("remote deployment saga advancement is not supported by this storage adapter"))
    }

    async fn get_remote_deployment_saga(
        &self,
        _deployment_id: DeploymentId,
    ) -> Result<Option<RemoteDeploymentSaga>, AppError> {
        Err(AppError::unsupported("remote deployment saga inspection is not supported by this storage adapter"))
    }

    /// Return bounded immutable saga evidence in generation order.
    async fn list_remote_deployment_saga_events(
        &self,
        _deployment_id: DeploymentId,
        _limit: u32,
    ) -> Result<Vec<RemoteDeploymentSagaEvent>, AppError> {
        Err(AppError::unsupported("remote deployment saga events are not supported by this storage adapter"))
    }

    /// Bounded recovery scan. Terminal phases are never returned.
    async fn list_recoverable_remote_deployment_sagas(
        &self,
        _limit: u32,
    ) -> Result<Vec<RemoteDeploymentSaga>, AppError> {
        Err(AppError::unsupported("remote deployment saga recovery is not supported by this storage adapter"))
    }


    /// Persist a successful, agent-acknowledged deployment step receipt.
    /// The adapter must atomically verify the current job lease, command ack,
    /// and immutable deployment/specification identity before insert.
    async fn record_remote_deployment_step_receipt(
        &self,
        _new: NewRemoteDeploymentStepReceipt,
    ) -> Result<RemoteDeploymentStepReceipt, AppError> {
        Err(AppError::unsupported("remote deployment step receipts are not supported by this storage adapter"))
    }

    /// Fetch the immutable receipt for a logical deployment step, independent
    /// of the job fencing epoch that first produced it.
    async fn get_remote_deployment_step_receipt(
        &self,
        _deployment_id: DeploymentId,
        _step_key: &str,
    ) -> Result<Option<RemoteDeploymentStepReceipt>, AppError> {
        Err(AppError::unsupported("remote deployment step receipt inspection is not supported by this storage adapter"))
    }
    // --- deploy lease ---------------------------------------------------------
    //
    // Per-app serialization for the whole deployment lifecycle: a
    // deploy and a rollback MUST NOT run concurrently on the same app
    // (they would race the active-revision pointer and the proxy
    // route). The lease is durable (columns on the `app` row) — an
    // in-memory mutex is gone after a crash, and the CLI webhook paths
    // run in other tasks/processes.

    /// Claim the app's lease. Fails with
    /// [`AppError::DeploymentInProgress`] when it is already held.
    /// CAS on one `UPDATE`; concurrent claimers get exactly one owner.
    /// `holder` is the same format as `deployment.triggered_by`
    /// (`"user:<id>"`, `"web:<dispatch>"`).
    ///
    /// Appends a `deploy`-kind audit event with `"event":
    /// "deploy_lease_acquired"` in the same transaction.
    async fn acquire_deploy_lease(&self, app: AppId, holder: &str) -> Result<(), AppError>;

    /// Release the app's lease, if held. Idempotent: releasing a free
    /// lease is a no-op. `reason` and `actor` go into the audit event
    /// (`"event": "deploy_lease_released"`) so the auditor can tell
    /// "finished" from "released by reconciliation".
    async fn release_deploy_lease(
        &self,
        app: AppId,
        reason: &str,
        actor: &str,
    ) -> Result<(), AppError>;

    /// Every currently-held lease, oldest first. Startup
    /// reconciliation uses this to find leases wedged by a crashed
    /// operator/daemon.
    async fn list_deploy_leases(&self) -> Result<Vec<DeployLease>, AppError>;

    /// All deployments whose status is in the pre-terminal, resumable
    /// set (`pending|building|pushing|starting`), oldest first.
    ///
    /// Startup reconciliation sweeps these: an interrupted candidate
    /// can never be safely promoted (its liveness cannot be
    /// re-verified across the restart), so it is stopped, removed, and
    /// closed out as `Failed` — never silently left wedged, and never
    /// allowed to block the app forever through the lease.
    async fn list_incomplete_deployments(&self) -> Result<Vec<Deployment>, AppError>;

    // --- domain --------------------------------------------------------------

    async fn add_domain(&self, new: NewDomain, actor: &str) -> Result<Domain, AppError>;
    async fn remove_domain(&self, id: DomainId, actor: &str) -> Result<(), AppError>;
    async fn list_domains(&self, app: AppId) -> Result<Vec<Domain>, AppError>;

    /// Read the route-producing inventory. Adapters can override this with
    /// one round trip; the default composes existing calls to preserve
    /// correctness for non-SQLite storage backends.
    async fn route_inventory(&self) -> Result<Vec<RouteInventoryRow>, AppError> {
        let mut apps = self.list_apps(None).await?;
        apps.extend(self.list_apps_by_kind(AppKind::Preview).await?);
        let mut rows = Vec::new();
        for app in apps {
            if app.status == AppStatus::Archived {
                continue;
            }
            let Some(current) = self.get_current_deployment(app.id).await? else {
                continue;
            };
            if current.status != DeploymentStatus::Healthy {
                continue;
            }
            let domains = self.list_domains(app.id).await?;
            let verified: Vec<_> = domains.into_iter().filter(|domain| domain.is_verified()).collect();
            if verified.is_empty() {
                rows.push(RouteInventoryRow {
                    app_id: app.id,
                    app_name: app.name,
                    app_status: app.status,
                    host_port: current.host_port,
                    hostname: None,
                    route_timeout_secs: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                });
            } else {
                for domain in verified {
                    rows.push(RouteInventoryRow {
                        app_id: app.id,
                        app_name: app.name.clone(),
                        app_status: app.status,
                        host_port: current.host_port,
                        hostname: Some(domain.hostname),
                        route_timeout_secs: domain.route_timeout_secs,
                        rate_limit_rps: domain.rate_limit_rps,
                        rate_limit_burst: domain.rate_limit_burst,
                    });
                }
            }
        }
        rows.sort_by(|a, b| a.app_id.cmp(&b.app_id).then_with(|| a.hostname.cmp(&b.hostname)));
        Ok(rows)
    }

    async fn get_domain_by_hostname(&self, _hostname: &str) -> Result<Option<Domain>, AppError> {
        Ok(None)
    }
    async fn verify_domain(&self, _hostname: &str, _method: &str, _actor: &str) -> Result<Domain, AppError> {
        Err(AppError::not_found("domain"))
    }
    async fn update_domain_policy(
        &self,
        _hostname: &str,
        _timeout_secs: Option<u32>,
        _rate_limit_rps: Option<u32>,
        _rate_limit_burst: Option<u32>,
        _actor: &str,
    ) -> Result<Domain, AppError> {
        Err(AppError::not_found("domain"))
    }

    /// Create a verified preview hostname by inheriting the base app's
    /// verified wildcard/suffix domain contract. The adapter must reject
    /// unverified or foreign parent domains and audit the derived route.
    async fn add_preview_domain_from_wildcard(
        &self,
        _base_app_id: AppId,
        _shadow_app_id: AppId,
        _hostname: &str,
        _domain_suffix: &str,
        _actor: &str,
    ) -> Result<Domain, AppError> {
        Err(AppError::unsupported("verified wildcard preview domains are not supported by this storage adapter"))
    }

    // --- secrets -------------------------------------------------------------

    async fn put_secret(&self, new: NewSecret, actor: &str) -> Result<Secret, AppError>;
    async fn get_secret(&self, id: SecretId) -> Result<Option<Secret>, AppError>;
    async fn list_secrets(&self, app: AppId) -> Result<Vec<Secret>, AppError>;
    async fn delete_secret(&self, id: SecretId, actor: &str) -> Result<(), AppError>;
    async fn rotate_secret(
        &self,
        id: SecretId,
        new_ciphertext: Vec<u8>,
        actor: &str,
    ) -> Result<Secret, AppError>;
    /// Bulk status update for rotation windows (the V1.5 secrets port
    /// drives this).
    async fn set_secret_status(
        &self,
        id: SecretId,
        status: SecretStatus,
        actor: &str,
    ) -> Result<Secret, AppError>;

    // --- servers -------------------------------------------------------------

    async fn add_server(&self, new: NewServer) -> Result<Server, AppError>;
    async fn get_server(&self, id: ServerId) -> Result<Option<Server>, AppError>;
    async fn list_servers(&self) -> Result<Vec<Server>, AppError>;
    async fn set_server_status(
        &self,
        id: ServerId,
        status: ServerStatus,
        actor: &str,
    ) -> Result<Server, AppError>;
    async fn touch_server(&self, id: ServerId, at: Timestamp) -> Result<(), AppError>;
    async fn remove_server(&self, id: ServerId, actor: &str) -> Result<(), AppError>;

    /// Change a server's public ingress engine and/or TLS ownership
    /// mode (V0.6 hosting blueprint). Deliberate and explicit: the
    /// pairing rule (`caddy_native` ⇒ Caddy listener) is enforced, a
    /// no-op request returns the server unchanged without audit noise,
    /// and a real change is audited with from/to. Returns the server
    /// post-change; `NotFound("server")` for an unknown id.
    async fn set_server_hosting_mode(
        &self,
        id: ServerId,
        engine: ProxyEngine,
        tls_mode: TlsMode,
        actor: &str,
    ) -> Result<Server, AppError>;

    // --- backups -------------------------------------------------------------

    async fn begin_backup(&self, new: NewBackup, actor: &str) -> Result<Backup, AppError>;
    async fn complete_backup(
        &self,
        id: BackupId,
        status: BackupStatus,
        size_bytes: Option<i64>,
        location: Option<String>,
        error: Option<String>,
        actor: &str,
    ) -> Result<Backup, AppError>;
    async fn verify_backup(
        &self,
        id: BackupId,
        verify_result: serde_json::Value,
        actor: &str,
    ) -> Result<Backup, AppError>;
    async fn get_backup(&self, id: BackupId) -> Result<Option<Backup>, AppError>;
    async fn list_backups(&self, limit: u32) -> Result<Vec<Backup>, AppError>;
    /// Delete a single backup row (for pruning). Audit events are
    /// append-only and are never deleted with it.
    /// The snapshot file itself is removed by the caller via the sink.
    async fn delete_backup(&self, id: BackupId, actor: &str) -> Result<(), AppError>;
    /// Delete all backups older than `older_than` (if set) or beyond
    /// `keep_last` (if set). Returns the IDs of deleted backups.
    async fn prune_backups(
        &self,
        keep_last: Option<u32>,
        older_than: Option<Timestamp>,
        actor: &str,
    ) -> Result<Vec<BackupId>, AppError>;

    // --- backup sets (Phase 10.1) --------------------------------------------
    async fn create_backup_set(
        &self,
        set: BackupSet,
        artifacts: Vec<BackupArtifact>,
        actor: &str,
    ) -> Result<BackupSet, AppError>;
    async fn get_backup_set(&self, id: BackupId) -> Result<Option<BackupSet>, AppError>;
    async fn list_backup_sets(&self, limit: u32) -> Result<Vec<BackupSet>, AppError>;
    async fn list_backup_artifacts(&self, set_id: BackupId) -> Result<Vec<BackupArtifact>, AppError>;
    async fn update_backup_set_state(
        &self,
        id: BackupId,
        state: BackupSetState,
        actor: &str,
    ) -> Result<BackupSet, AppError>;
    async fn delete_backup_set(&self, id: BackupId, actor: &str) -> Result<(), AppError>;

    // --- data epoch guard (Phase 10.2) ---------------------------------------
    async fn get_data_epoch(&self) -> Result<i64, AppError>;
    async fn increment_data_epoch(&self) -> Result<i64, AppError>;

    /// Delete bounded-growth operational rows whose timestamp is older
    /// than `older_than`, in bounded batches so a large sweep does not
    /// hold a write transaction long enough to starve the daemon.
    ///
    /// Covers `app_metric`, `notifier_event`, `join_token`,
    /// `certificate_operations` and `update_history` (keeping the ten
    /// newest updates so `update rollback` still has a target).
    ///
    /// **`audit_event` is never touched.** Its append-only trigger is
    /// an evidence invariant; expiring audit rows requires the
    /// archive-then-drop design, not a retention DELETE.
    async fn prune_operational(
        &self,
        older_than: Timestamp,
    ) -> Result<RetentionReport, AppError>;

    // --- users ---------------------------------------------------------------

    async fn create_user(&self, new: NewUser) -> Result<User, AppError>;
    async fn get_user(&self, id: UserId) -> Result<Option<User>, AppError>;
    async fn get_user_by_email(&self, email: &str) -> Result<Option<User>, AppError>;
    async fn list_users(&self) -> Result<Vec<User>, AppError>;
    async fn set_user_role(
        &self,
        id: UserId,
        role: UserRole,
        actor: &str,
    ) -> Result<User, AppError>;
    async fn touch_user(&self, id: UserId, at: Timestamp) -> Result<(), AppError>;

    /// Set the password hash for a user. `None` clears the hash (OIDC-only user).
    /// Writes a `set_password` audit event in the same transaction —
    /// the payload records only set/clear, never the hash itself.
    async fn set_user_password_hash(
        &self,
        id: UserId,
        hash: Option<&str>,
        actor: &str,
    ) -> Result<(), AppError>;

    /// Get the password hash for a user.
    async fn get_user_password_hash(&self, id: UserId) -> Result<Option<String>, AppError>;

    /// Set the display name for a user.
    async fn set_user_display_name(&self, id: UserId, display_name: &str) -> Result<(), AppError>;

    /// Soft-disable a user (sets `disabled_at`). Audited in the same
    /// transaction (account disable is a prime SOC event).
    async fn disable_user(&self, id: UserId, at: Timestamp, actor: &str) -> Result<(), AppError>;

    /// Soft-enable a user (clears `disabled_at`). Audited in the same
    /// transaction.
    async fn enable_user(&self, id: UserId, actor: &str) -> Result<(), AppError>;

    /// Read back a user's `disabled_at`, if set. The login flows use
    /// this to refuse soft-disabled accounts (the `User` row itself
    /// does not carry the flag).
    async fn get_user_disabled_at(&self, id: UserId) -> Result<Option<Timestamp>, AppError>;

    // --- login throttle (B8) ---------------------------------------------------

    /// Count failed logins since the given windows for the submitted
    /// email and client IP. Durable across process restarts; the login
    /// handler uses it for the per-IP budget (`ip_since`) and the
    /// per-account lockout (`account_since`).
    async fn login_throttle_state(
        &self,
        email: &str,
        ip: &str,
        ip_since: Timestamp,
        account_since: Timestamp,
    ) -> Result<LoginThrottleState, AppError>;

    /// Append one failed-login row and return the account's failure
    /// count since `since` (including the row just written), so the
    /// caller can trigger lockout in the same attempt.
    async fn record_login_failure(
        &self,
        email: &str,
        ip: &str,
        at: Timestamp,
        since: Timestamp,
    ) -> Result<u32, AppError>;

    /// Delete an account's failure ledger entirely — after a successful
    /// login, or as an administrative unlock. Returns the number of
    /// rows removed.
    ///
    /// `actor == None` is the self-service success path and is not
    /// audited. An administrative unlock passes the operator and also
    /// appends an audit event (`event: "unlock"`) in the same
    /// transaction.
    async fn clear_login_failures(
        &self,
        email: &str,
        actor: Option<&str>,
    ) -> Result<u64, AppError>;

    // --- OIDC identity links (S3.7) -------------------------------------------

    /// Look up the user bound to a stored OIDC subject
    /// (`<provider>:<subject>`, as produced by
    /// `sovereign_auth::oidc::Identity::subject_key`).
    async fn get_user_by_oidc_subject(&self, subject: &str) -> Result<Option<User>, AppError>;

    /// Read the OIDC subject currently bound to a user (`None` =
    /// unbound).
    async fn get_user_oidc_subject(&self, id: UserId) -> Result<Option<String>, AppError>;

    /// Bind (subject = `Some`) or clear (subject = `None`) the OIDC
    /// subject of a user in a transaction that also appends a
    /// `bind_oidc` / `unbind_oidc` audit event. The unique partial
    /// index on `user.oidc_subject` (migration 0023) makes binding an
    /// already-bound subject fail loudly instead of silently stealing
    /// the login.
    async fn set_user_oidc_subject(
        &self,
        id: UserId,
        subject: Option<&str>,
        actor: &str,
    ) -> Result<(), AppError>;

    // --- API tokens -----------------------------------------------------------

    /// Create a new API token record.
    async fn create_api_token(
        &self,
        user_id: UserId,
        name: &str,
        hash: &str,
        scopes: &str,
        created_at: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<ApiToken, AppError>;

    /// List all API tokens for a user.
    async fn list_api_tokens(&self, user_id: UserId) -> Result<Vec<ApiToken>, AppError>;

    /// List every API token in the database. Used by the CLI to
    /// resolve a raw bearer token to its owning user during
    /// actor lookup. Implementations should bound the result set
    /// (most installs have < 100 tokens) and prefer streaming
    /// for fleets with many tokens. This port is intentionally
    /// not paginated because the CLI's token list path is the
    /// only consumer; a future read API can add a paginated
    /// variant without breaking this one.
    async fn list_all_api_tokens(&self) -> Result<Vec<ApiToken>, AppError>;

    /// Get an API token by user_id and name.
    async fn get_api_token(
        &self,
        user_id: UserId,
        name: &str,
    ) -> Result<Option<ApiToken>, AppError>;

    /// Delete an API token by user_id and name. Audited in the same
    /// transaction (revocation is a security event).
    async fn delete_api_token(
        &self,
        user_id: UserId,
        name: &str,
        actor: &str,
    ) -> Result<(), AppError>;

    /// Delete every API token whose `expires_at` has passed, returning
    /// the number removed. Never-expiring tokens (`expires_at == None`)
    /// are untouched. Safe because the auth middleware rejects expired
    /// tokens, so they can never authenticate. Called opportunistically
    /// on login to keep the table bounded — every login mints a fresh
    /// 30-day token row that would otherwise accumulate forever. Writes
    /// one `User` audit event only when rows were pruned.
    async fn prune_expired_api_tokens(&self, now: Timestamp) -> Result<u64, AppError>;

    // --- bootstrap state ------------------------------------------------------

    /// Get the bootstrap admin user_id, if set.
    async fn get_bootstrap_admin(&self) -> Result<Option<UserId>, AppError>;

    /// Set the bootstrap admin user_id.
    async fn set_bootstrap_admin(&self, user_id: UserId) -> Result<(), AppError>;

    // --- audit ---------------------------------------------------------------

    /// Append an event to the `audit_event` table. The underlying
    /// triggers will reject any subsequent `UPDATE` or `DELETE`; this
    /// method itself only ever performs an `INSERT`.
    async fn append_audit(&self, event: AuditEvent) -> Result<(), AppError>;

    /// Query the audit log. The returned rows are ordered most-recent
    /// first; `q.effective_limit()` is the cap.
    async fn query_audit(&self, q: AuditQuery) -> Result<Vec<AuditEvent>, AppError>;

    /// Read a page of audit events in ascending immutable row-id order.
    /// `after_id` is an exclusive cursor; this is the stable export path and
    /// avoids timestamp collisions causing records to be skipped. Backends
    /// that do not implement cursor pagination fail closed.
    async fn query_audit_page(
        &self,
        _q: AuditQuery,
        _after_id: i64,
        _through_id: i64,
    ) -> Result<Vec<AuditEvent>, AppError> {
        Err(AppError::unsupported("audit cursor pagination is not supported by this storage backend"))
    }

    /// The number of audit events currently stored. Used by `sovereign
    /// doctor` and the dashboard.
    async fn count_audit(&self) -> Result<i64, AppError>;

    // --- backup --------------------------------------------------------------

    /// Write a clean, defragmented snapshot of the database to
    /// `target_path` using SQLite's `VACUUM INTO`. The returned value is
    /// the on-disk size of the snapshot in bytes.
    ///
    /// V0 only supports SQLite snapshots. Postgres (and the rest of the
    /// V0 stack) is V1+; the storage-port trait can grow a Postgres
    /// variant then. See `docs/phase-00-mvp.md` F8a.
    async fn vacuum_into(&self, target_path: &Path) -> Result<u64, AppError>;

    /// Record a successful update in the `update_history` table.
    async fn record_update(&self, record: &crate::ports::UpdateRecord) -> Result<(), AppError>;

    /// The most recent update that is **still in force**, or `None` if
    /// there is nothing left to roll back to.
    ///
    /// This is the rollback target selector: it deliberately excludes
    /// rows already stamped with `rolled_back_at`, so a second
    /// `update rollback` has nothing to act on instead of re-applying
    /// an undo. It is *not* the same query as
    /// [`Self::list_updates`], which is the complete history (V6).
    async fn last_update(&self) -> Result<Option<crate::ports::UpdateRecord>, AppError>;

    /// The last `limit` update records, newest first — **including**
    /// rolled-back ones, each carrying its `rolled_back_at`.
    ///
    /// V6 (`docs/plans/features/06-version-maintenance.md` §06.1.3):
    /// this used to filter `WHERE rolled_back_at IS NULL`, so an
    /// update that was undone vanished from `update history` and the
    /// incident it belonged to became invisible.
    async fn list_updates(&self, limit: u32) -> Result<Vec<crate::ports::UpdateRecord>, AppError>;

    /// Mark a record as rolled back (sets `rolled_back_at`, `rolled_back_from`,
    /// `rollback_reason`, and `rolled_back_by`).
    async fn mark_update_rolled_back(
        &self,
        sha256: &str,
        rolled_back_from: Option<&str>,
        reason: Option<&str>,
        actor: Option<&str>,
    ) -> Result<(), AppError>;

    // --- notifier channels (Stream B) -----------------------------------------

    /// Create a new notifier channel.
    async fn create_notifier_channel(
        &self,
        channel: &crate::ports::notifier::ChannelRecord,
    ) -> Result<(), AppError>;

    /// List all notifier channels, newest first. Includes disabled ones.
    async fn list_notifier_channels(
        &self,
    ) -> Result<Vec<crate::ports::notifier::ChannelRecord>, AppError>;

    /// Disable a notifier channel. Soft-delete: the row stays so the
    /// "we turned off Slack" audit trail remains.
    async fn disable_notifier_channel(&self, id: uuid::Uuid) -> Result<(), AppError>;

    /// Log a single delivery attempt. Called by the notifier after
    /// every send().
    #[allow(clippy::too_many_arguments)]
    async fn log_notifier_delivery(
        &self,
        channel_id: uuid::Uuid,
        severity: &str,
        title: &str,
        body: &str,
        target: Option<&str>,
        status: &str,
        error_message: Option<&str>,
        latency_ms: i64,
    ) -> Result<(), AppError>;

    // --- V1.0 server heartbeat (multi-server / multi-cloud) ------------------

    /// Update the agent heartbeat fields. Called by the agent every
    /// 10 seconds. The CLI can also call it to set a "last seen"
    /// without a full agent handshake.
    async fn update_server_heartbeat(
        &self,
        id: ServerId,
        at: Timestamp,
        agent_version: Option<&str>,
    ) -> Result<(), AppError>;

    /// Update heartbeat metadata and the agent protocol observed on this request.
    /// Adapters without protocol persistence retain the legacy heartbeat behavior.
    async fn update_server_heartbeat_protocol(
        &self,
        id: ServerId,
        at: Timestamp,
        agent_version: Option<&str>,
        protocol_version: Option<u32>,
    ) -> Result<(), AppError> {
        let _ = protocol_version;
        self.update_server_heartbeat(id, at, agent_version).await
    }

    // --- V1.0 SSH key registry (multi-server auth) ---------------------------

    /// Create a new SSH keypair record. The public_key is the
    /// authorized_keys line; the private_key is encrypted with the
    /// master key (the caller is responsible for that wrapping).
    async fn add_ssh_key(&self, key: NewSshKey) -> Result<SshKey, AppError>;

    /// Look up an SSH key by its fingerprint. The fingerprint is the
    /// SHA-256 of the raw public-key bytes, base64-padded. The agent
    /// presents this on every request via the
    /// `X-Sovereign-Agent-Key` header.
    async fn get_ssh_key_by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> Result<Option<SshKey>, AppError>;

    /// Look up an SSH key by its unique operator-facing label. Used to recover
    /// the control-plane key across provisioning-job retries without creating
    /// a new keypair on every attempt.
    async fn get_ssh_key_by_label(&self, label: &str) -> Result<Option<SshKey>, AppError>;

    /// Mark the SSH key as just-used. Cheap bookkeeping; a no-op
    /// until the auth layer needs to surface "last seen" in `sovereign
    /// doctor`.
    async fn touch_ssh_key(&self, id: SshKeyId, at: Timestamp) -> Result<(), AppError>;

    // --- V1.5 Fleet Credentials (Phase 11.1) ---------------------------------

    /// Persist a server credential (enroll or agent).
    async fn create_credential(&self, cred: ServerCredential) -> Result<(), AppError>;

    /// Look up a credential by its SHA-256 hash.
    async fn get_credential_by_hash(
        &self,
        secret_hash: &str,
    ) -> Result<Option<ServerCredential>, AppError>;

    /// Mark an unconsumed enroll credential as consumed. Returns the credential if successful,
    /// or None if already consumed, expired, or not found.
    async fn consume_enroll_credential(
        &self,
        secret_hash: &str,
        at: Timestamp,
    ) -> Result<Option<ServerCredential>, AppError>;

    /// Atomically exchange a one-time enroll credential for a new agent credential.
    /// Durable adapters must override this method with a single transaction. The
    /// default is intended only for simple test adapters.
    async fn exchange_enroll_credential(
        &self,
        secret_hash: &str,
        agent_credential: ServerCredential,
        at: Timestamp,
        protocol_version: u32,
    ) -> Result<Option<ServerId>, AppError> {
        let Some(enroll) = self.consume_enroll_credential(secret_hash, at).await? else {
            return Ok(None);
        };
        if enroll.server_id != agent_credential.server_id
            || agent_credential.kind != crate::domain::credential_kind::AGENT
            || protocol_version == 0
        {
            return Err(AppError::validation("invalid enrollment credential exchange"));
        }
        self.create_credential(agent_credential).await?;
        Ok(Some(enroll.server_id))
    }

    /// Revoke active credentials for a server (all kinds, or specifically kind if provided).
    async fn revoke_credentials(
        &self,
        server_id: ServerId,
        kind: Option<&str>,
    ) -> Result<(), AppError>;

    /// Acquire the single active agent-process lease for a server. A new
    /// instance may take over only after the prior lease expires; the returned
    /// epoch monotonically fences every prior process. Repeating the same
    /// instance ID while its lease is live is idempotent; after expiry, even
    /// that UUID is treated as a new incarnation and receives a new epoch.
    async fn claim_agent_instance(
        &self,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _at: Timestamp,
        _lease_secs: i64,
    ) -> Result<Option<i64>, AppError> {
        Err(AppError::unsupported("agent instance leases are not supported by this storage adapter"))
    }

    /// Renew an existing agent-process lease. Stale, expired, drained, or
    /// removed instances cannot renew.
    async fn renew_agent_instance(
        &self,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _instance_epoch: i64,
        _at: Timestamp,
        _lease_secs: i64,
    ) -> Result<bool, AppError> {
        Err(AppError::unsupported("agent instance leases are not supported by this storage adapter"))
    }

    /// Read-only validation for command inspection and other session-bound
    /// requests. Mutations must use an atomic session-aware storage method.
    async fn verify_agent_instance(
        &self,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _instance_epoch: i64,
        _at: Timestamp,
    ) -> Result<bool, AppError> {
        Err(AppError::unsupported("agent instance leases are not supported by this storage adapter"))
    }

    /// Release only the exact current instance epoch. A stale process cannot
    /// release its successor's lease.
    async fn release_agent_instance(
        &self,
        _server_id: ServerId,
        _instance_id: uuid::Uuid,
        _instance_epoch: i64,
        _at: Timestamp,
    ) -> Result<bool, AppError> {
        Err(AppError::unsupported("agent instance leases are not supported by this storage adapter"))
    }

    /// Touch last_used_at on a credential.
    async fn touch_credential(&self, id: uuid::Uuid, at: Timestamp) -> Result<(), AppError>;

    // --- V1.0 app metrics (auto-optimizer) -----------------------------------

    /// Append a 5-minute metric window for an app. The runtime port
    /// calls this on a timer. The optimize use case reads back the
    /// last N windows.
    async fn append_app_metric(&self, m: AppMetric) -> Result<(), AppError>;

    /// The most recent `limit` metric windows for an app, newest
    /// first. The optimizer asks for 12 (one hour of 5-minute
    /// windows) by default.
    async fn list_app_metrics(&self, app: AppId, limit: u32) -> Result<Vec<AppMetric>, AppError>;

    // --- Git Source (Auto-pull & Polling) ------------------------------------

    async fn get_git_source(&self, app_id: AppId) -> Result<Option<GitSource>, AppError>;

    async fn upsert_git_source(&self, source: GitSource) -> Result<(), AppError>;

    async fn delete_git_source(&self, app_id: AppId) -> Result<bool, AppError>;

    async fn list_pollable_sources(&self) -> Result<Vec<GitSource>, AppError>;

    /// Record observed commit via CAS on previous observed commit.
    async fn record_observed_commit(
        &self,
        app_id: AppId,
        expected_prev: Option<&str>,
        commit: &str,
        at: Timestamp,
    ) -> Result<bool, AppError>;

    /// Record deployed commit via CAS on previous deployed commit.
    async fn record_deployed_commit(
        &self,
        app_id: AppId,
        expected_prev: Option<&str>,
        commit: &str,
        at: Timestamp,
    ) -> Result<bool, AppError>;

    // --- Webhook Event Inbox ------------------------------------------------

    /// Insert an inbound event into `event_inbox`. Returns whether the event is New or a Duplicate.
    async fn insert_event(
        &self,
        source: &str,
        external_id: &str,
        payload_hash: &str,
        now: Timestamp,
    ) -> Result<crate::domain::InsertEventOutcome, AppError>;

    /// Attach a job ID to an existing inbox event via CAS (fails if already set).
    async fn attach_job(
        &self,
        source: &str,
        external_id: &str,
        job_id: crate::domain::JobId,
    ) -> Result<bool, AppError>;

    /// Count events seen for a given source within a time window (e.g. for durable rate-limiting).
    async fn count_inbox_since(
        &self,
        source: &str,
        since: Timestamp,
    ) -> Result<u32, AppError>;

    /// List recent inbox events newest first.
    async fn list_recent_events(
        &self,
        limit: u32,
    ) -> Result<Vec<crate::domain::InboxEvent>, AppError>;

    /// Prune inbox events older than cutoff.
    async fn prune_inbox_before(
        &self,
        cutoff: Timestamp,
    ) -> Result<u64, AppError>;

    // --- Build Record (Phase 04) -------------------------------------------

    /// Insert a newly started build record.
    async fn insert_build_record(
        &self,
        record: crate::domain::NewBuildRecord,
    ) -> Result<crate::domain::BuildRecord, AppError>;

    /// Fetch a build record by its BuildId.
    async fn get_build_record(
        &self,
        id: crate::domain::BuildId,
    ) -> Result<Option<crate::domain::BuildRecord>, AppError>;

    /// List build records for an app, ordered newest first.
    async fn list_build_records(
        &self,
        app_id: AppId,
        limit: u32,
    ) -> Result<Vec<crate::domain::BuildRecord>, AppError>;

    /// Update a build record to terminal or intermediate state.
    async fn update_build_record_state(
        &self,
        id: crate::domain::BuildId,
        state: crate::domain::BuildState,
        image_digest: Option<&str>,
        error: Option<&str>,
        log_ref: Option<&str>,
        finished_at: Option<Timestamp>,
    ) -> Result<bool, AppError>;

    // --- event outbox ---

    /// Enqueue a message to the event outbox.
    async fn enqueue_outbox(
        &self,
        topic: &str,
        payload_json: &str,
        dedupe_key: Option<&str>,
        correlation_id: Option<&str>,
        now: Timestamp,
    ) -> Result<crate::domain::EnqueueOutcome, AppError>;

    /// Claim a batch of due pending outbox messages for delivery.
    async fn claim_outbox_batch(
        &self,
        now: Timestamp,
        lease_secs: i64,
        limit: u32,
    ) -> Result<Vec<crate::domain::OutboxMessage>, AppError>;

    /// Settle an outbox message delivery attempt.
    async fn settle_outbox(
        &self,
        id: crate::domain::OutboxId,
        success: bool,
        error: Option<&str>,
        next_try_at: Option<Timestamp>,
        dead: bool,
        now: Timestamp,
    ) -> Result<bool, AppError>;

    /// Count current pending and delivering outbox rows.
    async fn count_pending_outbox(&self) -> Result<u64, AppError>;

    /// Count permanently dead-lettered outbox rows. Adapters that do not
    /// support the outbox return an explicit unsupported error.
    async fn count_dead_outbox(&self) -> Result<u64, AppError> {
        Err(AppError::unsupported("dead outbox metrics are not supported by this adapter"))
    }

    /// Prune delivered outbox items older than cutoff.
    async fn prune_delivered_outbox(&self, cutoff: Timestamp) -> Result<u64, AppError>;

    /// Subscriptions: list all subscriptions matching a topic and min severity.
    async fn list_outbox_subscriptions(
        &self,
        topic: Option<&str>,
    ) -> Result<Vec<crate::domain::OutboxSubscription>, AppError>;

    /// Subscriptions: add subscription.
    async fn add_outbox_subscription(
        &self,
        topic: &str,
        channel_id: uuid::Uuid,
        min_severity: &str,
        now: Timestamp,
    ) -> Result<crate::domain::OutboxSubscription, AppError>;

    /// Subscriptions: remove subscription.
    async fn remove_outbox_subscription(
        &self,
        topic: &str,
        channel_id: uuid::Uuid,
    ) -> Result<bool, AppError>;

    // --- Phase 12.1 cloud credentials -------------------------------------

    /// Upsert an encrypted cloud provider credential.
    async fn upsert_cloud_credential(&self, cred: CloudCredential) -> Result<(), AppError>;

    /// Atomically persist a credential update and its audit event where the
    /// backend supports transactions. The default preserves compatibility for
    /// test/dummy stores; production adapters should override transactionally.
    async fn upsert_cloud_credential_audited(
        &self,
        cred: CloudCredential,
        event: AuditEvent,
    ) -> Result<(), AppError> {
        self.upsert_cloud_credential(cred).await?;
        self.append_audit(event).await
    }

    /// Look up a cloud credential by provider and account.
    async fn get_cloud_credential(
        &self,
        provider: &str,
        account: &str,
    ) -> Result<Option<CloudCredential>, AppError>;

    /// List all stored cloud credentials.
    async fn list_cloud_credentials(&self) -> Result<Vec<CloudCredential>, AppError>;

    /// Delete a cloud credential. Returns true if a row was deleted.
    async fn delete_cloud_credential(&self, provider: &str, account: &str) -> Result<bool, AppError>;

    /// Delete a credential and append its audit event atomically when a row
    /// exists. No audit event is written for a no-op delete.
    async fn delete_cloud_credential_audited(
        &self,
        provider: &str,
        account: &str,
        event: AuditEvent,
    ) -> Result<bool, AppError> {
        let deleted = self.delete_cloud_credential(provider, account).await?;
        if deleted {
            self.append_audit(event).await?;
        }
        Ok(deleted)
    }

    // --- Phase 15 preview environments ------------------------------------

    /// Get preview policy for an application. If no policy row exists, returns None.
    async fn get_preview_policy(&self, app_id: AppId) -> Result<Option<PreviewPolicy>, AppError>;

    /// Upsert preview policy for an application.
    async fn set_preview_policy(&self, policy: &PreviewPolicy) -> Result<(), AppError>;

    /// Create a new preview environment record.
    async fn create_preview(&self, preview: &PreviewEnvironment) -> Result<(), AppError>;

    /// Look up a preview environment by id.
    async fn get_preview(&self, id: PreviewId) -> Result<Option<PreviewEnvironment>, AppError>;

    /// Look up a preview environment by hostname.
    async fn get_preview_by_hostname(&self, hostname: &str) -> Result<Option<PreviewEnvironment>, AppError>;

    /// Find an open preview (pending, building, live, failed, destroying) for a base app and branch.
    async fn find_open_preview(&self, base_app_id: AppId, branch: &str) -> Result<Option<PreviewEnvironment>, AppError>;

    /// List preview environments for a base app.
    async fn list_previews(&self, base_app_id: AppId) -> Result<Vec<PreviewEnvironment>, AppError>;

    /// List all open previews across all apps that have expired (expires_at <= now).
    async fn list_expired_previews(&self, now: Timestamp) -> Result<Vec<PreviewEnvironment>, AppError>;

    /// Update preview environment status, and optionally set shadow_app_id, image_ref, url, job_id.
    #[allow(clippy::too_many_arguments)]
    async fn update_preview_status(
        &self,
        id: PreviewId,
        status: PreviewStatus,
        shadow_app_id: Option<AppId>,
        image_ref: Option<&str>,
        url: Option<&str>,
        job_id: Option<JobId>,
        now: Timestamp,
    ) -> Result<(), AppError>;

    /// Persist a structured failure report and atomically mark the preview failed.
    async fn set_preview_failure(
        &self,
        id: PreviewId,
        failure: &crate::domain::FailureReport,
        now: Timestamp,
    ) -> Result<(), AppError>;

    /// Atomically request a new source revision while preserving teardown precedence.
    /// Returns a conflict when the preview is already Destroying or Destroyed.
    async fn update_preview_revision(
        &self,
        id: PreviewId,
        commit_sha: &str,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> Result<(), AppError>;

    /// Update commit SHA and expires_at for an existing preview.
    async fn update_preview_commit(
        &self,
        id: PreviewId,
        commit_sha: Option<&str>,
        expires_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<(), AppError>;

    /// Persist an immutable image reference only if the desired commit did not change while building.
    /// When requested_commit is None, the resolved branch HEAD becomes the desired commit atomically.
    async fn set_preview_build(
        &self,
        id: PreviewId,
        requested_commit: Option<&str>,
        built_commit: &str,
        image_ref: &str,
        now: Timestamp,
    ) -> Result<(), AppError>;

    /// Atomically publish a preview as live only when the desired and built
    /// revisions still equal `expected_commit` and teardown has not won.
    #[allow(clippy::too_many_arguments)]
    async fn mark_preview_live(
        &self,
        id: PreviewId,
        expected_commit: Option<&str>,
        shadow_app_id: AppId,
        image_ref: &str,
        url: &str,
        job_id: Option<JobId>,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<(), AppError>;

    /// List apps filtered by kind (e.g. Primary vs Preview).
    async fn list_apps_by_kind(&self, kind: AppKind) -> Result<Vec<App>, AppError>;
}
