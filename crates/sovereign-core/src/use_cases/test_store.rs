#![allow(unused)]

use crate::domain::*;
use crate::error::AppError;
use crate::ports::StoragePort;
use std::sync::Mutex;
    pub(crate) struct StubStore {
        /// The (single) server row. Interior-mutable so the hosting-
        /// mode writer, which only receives `&self` like the real
        /// trait, can record the change in-memory.
        pub server: std::sync::Mutex<Option<Server>>,
        pub audits: std::sync::Mutex<Vec<String>>,
        /// In-memory deploy leases so the lease methods behave
        /// (acquire/release semantics) rather than erroring out.
        pub leases: std::sync::Mutex<Vec<crate::domain::DeployLease>>,
        pub domains: std::sync::Mutex<Vec<crate::domain::Domain>>,
        pub backup_sets: std::sync::Mutex<Vec<crate::domain::BackupSet>>,
        pub backup_artifacts: std::sync::Mutex<Vec<crate::domain::BackupArtifact>>,
        pub data_epoch: std::sync::Mutex<i64>,
        pub credentials: std::sync::Mutex<Vec<crate::domain::ServerCredential>>,
        pub cloud_credentials: std::sync::Mutex<Vec<crate::domain::CloudCredential>>,
        pub preview_policies: std::sync::Mutex<std::collections::HashMap<AppId, PreviewPolicy>>,
        pub previews: std::sync::Mutex<Vec<PreviewEnvironment>>,
        pub apps: std::sync::Mutex<Vec<crate::domain::App>>,
    }

impl StubStore {
    pub fn new() -> Self {
        Self {
            server: std::sync::Mutex::new(None),
            audits: std::sync::Mutex::new(Vec::new()),
            leases: std::sync::Mutex::new(Vec::new()),
            domains: std::sync::Mutex::new(Vec::new()),
            backup_sets: std::sync::Mutex::new(Vec::new()),
            backup_artifacts: std::sync::Mutex::new(Vec::new()),
            data_epoch: std::sync::Mutex::new(0),
            credentials: std::sync::Mutex::new(Vec::new()),
            cloud_credentials: std::sync::Mutex::new(Vec::new()),
            preview_policies: std::sync::Mutex::new(std::collections::HashMap::new()),
            previews: std::sync::Mutex::new(Vec::new()),
            apps: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
    impl StoragePort for StubStore {
        async fn schema_version(&self) -> Result<Option<i64>, AppError> {
            Ok(Some(1))
        }
        async fn core_tables(&self) -> Result<Vec<String>, AppError> {
            Ok(vec![])
        }
        async fn add_server(&self, new: NewServer) -> Result<Server, AppError> {
            let s = Server {
                id: new.id.unwrap_or_else(ServerId::generate),
                hostname: new.hostname,
                role: new.role,
                api_url: new.api_url,
                status: ServerStatus::Provisioning,
                last_seen: Timestamp::now(),
                cpu_cores: new.cpu_cores,
                mem_mb: new.mem_mb,
                disk_gb: new.disk_gb,
                joined_at: Timestamp::now(),
                cloud_provider: new.cloud_provider,
                cloud_region: new.cloud_region,
                cloud_instance_id: new.cloud_instance_id,
                ssh_key_id: new.ssh_key_id,
                last_heartbeat_at: None,
                agent_version: None,
                proxy_engine: crate::domain::ProxyEngine::Caddy,
                tls_mode: crate::domain::TlsMode::CaddyNative,
                protocol_version: 1,
            };
            Ok(s)
        }
        async fn get_server(&self, _id: ServerId) -> Result<Option<Server>, AppError> {
            Ok(self.server.lock().unwrap().clone())
        }
        async fn list_servers(&self) -> Result<Vec<Server>, AppError> {
            Ok(vec![])
        }
        async fn set_server_status(
            &self,
            _id: ServerId,
            status: ServerStatus,
            _actor: &str,
        ) -> Result<Server, AppError> {
            let mut s = self.server.lock().unwrap().clone().unwrap();
            s.status = status;
            Ok(s)
        }
        async fn touch_server(&self, _id: ServerId, _at: Timestamp) -> Result<(), AppError> {
            Ok(())
        }
        async fn remove_server(&self, _id: ServerId, _actor: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn set_server_hosting_mode(
            &self,
            id: ServerId,
            engine: crate::domain::ProxyEngine,
            tls_mode: crate::domain::TlsMode,
            actor: &str,
        ) -> Result<Server, AppError> {
            let current = self
                .server
                .lock()
                .unwrap()
                .clone()
                .and_then(|s| (s.id == id).then_some(s))
                .ok_or_else(|| AppError::not_found("server"))?;
            if current.proxy_engine == engine && current.tls_mode == tls_mode {
                return Ok(current);
            }
            if !tls_mode.is_compatible_with(engine) {
                return Err(AppError::validation(format!(
                    "TLS mode `{tls_mode}` is only selectable on a Caddy listener"
                )));
            }
            let mut s = current.clone();
            s.proxy_engine = engine;
            s.tls_mode = tls_mode;
            *self.server.lock().unwrap() = Some(s.clone());
            self.append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: actor.to_string(),
                kind: crate::domain::kind::HOSTING_MODE_SET,
                target: Some(format!("server:{id}")),
                payload: serde_json::json!({
                    "engine": { "to": engine.to_string() },
                    "tls_mode": { "to": tls_mode.to_string() },
                }),
                policy_decision: None,
            })
            .await?;
            Ok(s)
        }
        async fn update_server_heartbeat(
            &self,
            _id: ServerId,
            _at: Timestamp,
            _v: Option<&str>,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn append_audit(&self, e: AuditEvent) -> Result<(), AppError> {
            self.audits
                .lock()
                .unwrap()
                .push(format!("{}:{:?}", e.actor, e.kind));
            Ok(())
        }
        // The rest of the trait methods are stubbed as Err.
        async fn get_app(&self, id: AppId) -> Result<Option<crate::domain::App>, AppError> {
            Ok(self.apps.lock().unwrap().iter().find(|a| a.id == id).cloned())
        }
        async fn get_app_by_name(&self, name: &str) -> Result<Option<crate::domain::App>, AppError> {
            Ok(self.apps.lock().unwrap().iter().find(|a| a.name == name).cloned())
        }
        async fn list_apps(&self, _: Option<&str>) -> Result<Vec<crate::domain::App>, AppError> {
            Ok(self.apps.lock().unwrap().clone())
        }
        async fn create_app(
            &self,
            _: crate::domain::NewApp,
            _: &str,
        ) -> Result<crate::domain::App, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn update_app(
            &self,
            _: crate::domain::AppId,
            _: crate::domain::AppUpdate,
            _: i64,
            _: &str,
        ) -> Result<crate::domain::App, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn archive_app(
            &self,
            _: crate::domain::AppId,
            _: i64,
            _: &str,
        ) -> Result<crate::domain::App, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn begin_deployment(
            &self,
            _: crate::domain::NewDeployment,
            _: &str,
        ) -> Result<crate::domain::Deployment, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn acquire_deploy_lease(
            &self,
            app: crate::domain::AppId,
            holder: &str,
        ) -> Result<(), AppError> {
            let mut held = self.leases.lock().unwrap();
            if held.iter().any(|l| l.app_id == app) {
                return Err(AppError::DeploymentInProgress(
                    held.iter()
                        .find(|l| l.app_id == app)
                        .map(|l| l.app_name.clone())
                        .unwrap_or_else(|| app.to_string()),
                ));
            }
            held.push(crate::domain::DeployLease {
                app_id: app,
                app_name: app.to_string(),
                holder: holder.to_string(),
                started_at: Timestamp::now(),
            });
            Ok(())
        }
        async fn release_deploy_lease(
            &self,
            app: crate::domain::AppId,
            _reason: &str,
            _actor: &str,
        ) -> Result<(), AppError> {
            self.leases.lock().unwrap().retain(|l| l.app_id != app);
            Ok(())
        }
        async fn list_deploy_leases(&self) -> Result<Vec<crate::domain::DeployLease>, AppError> {
            Ok(self.leases.lock().unwrap().clone())
        }
        async fn list_incomplete_deployments(
            &self,
        ) -> Result<Vec<crate::domain::Deployment>, AppError> {
            Ok(vec![])
        }
        async fn transition_deployment(
            &self,
            _: crate::domain::DeploymentId,
            _: crate::domain::DeploymentEvent,
            _: &str,
        ) -> Result<crate::domain::Deployment, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn get_deployment(
            &self,
            _: crate::domain::DeploymentId,
        ) -> Result<Option<crate::domain::Deployment>, AppError> {
            Ok(None)
        }
        async fn list_deployments(
            &self,
            _: crate::domain::AppId,
            _: u32,
        ) -> Result<Vec<crate::domain::Deployment>, AppError> {
            Ok(vec![])
        }
        async fn get_current_deployment(
            &self,
            _: crate::domain::AppId,
        ) -> Result<Option<crate::domain::Deployment>, AppError> {
            Ok(None)
        }
        async fn list_healthy_deployments_before(
            &self,
            _: crate::domain::AppId,
            _: Timestamp,
            _: u32,
        ) -> Result<Vec<crate::domain::Deployment>, AppError> {
            Ok(vec![])
        }
        async fn list_healthy_deployments_before_id(
            &self,
            _: crate::domain::AppId,
            _: crate::domain::DeploymentId,
            _: u32,
        ) -> Result<Vec<crate::domain::Deployment>, AppError> {
            Ok(vec![])
        }
        async fn set_rollback_target(
            &self,
            _: crate::domain::DeploymentId,
            _: crate::domain::DeploymentId,
            _: &str,
        ) -> Result<crate::domain::Deployment, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn set_deployment_host_port(
            &self,
            _: crate::domain::DeploymentId,
            _: u16,
            _: &str,
        ) -> Result<crate::domain::Deployment, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn set_deployment_job_id(
            &self,
            _: crate::domain::DeploymentId,
            _: crate::domain::JobId,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn get_deployment_by_job_id(
            &self,
            _: crate::domain::JobId,
        ) -> Result<Option<crate::domain::Deployment>, AppError> {
            Ok(None)
        }
        async fn set_deployment_failure(
            &self,
            _: crate::domain::DeploymentId,
            _: &crate::domain::FailureReport,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn begin_backup(
            &self,
            _: crate::domain::NewBackup,
            _: &str,
        ) -> Result<crate::domain::Backup, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn complete_backup(
            &self,
            _: crate::domain::BackupId,
            _: crate::domain::BackupStatus,
            _: Option<i64>,
            _: Option<String>,
            _: Option<String>,
            _: &str,
        ) -> Result<crate::domain::Backup, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn verify_backup(
            &self,
            _: crate::domain::BackupId,
            _: serde_json::Value,
            _: &str,
        ) -> Result<crate::domain::Backup, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn get_backup(
            &self,
            _: crate::domain::BackupId,
        ) -> Result<Option<crate::domain::Backup>, AppError> {
            Ok(None)
        }
        async fn list_backups(&self, _: u32) -> Result<Vec<crate::domain::Backup>, AppError> {
            Ok(vec![])
        }
        async fn delete_backup(&self, _: crate::domain::BackupId, _: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn prune_backups(
            &self,
            _: Option<u32>,
            _: Option<Timestamp>,
            _: &str,
        ) -> Result<Vec<crate::domain::BackupId>, AppError> {
            Ok(vec![])
        }

        async fn create_backup_set(
            &self,
            set: crate::domain::BackupSet,
            artifacts: Vec<crate::domain::BackupArtifact>,
            _actor: &str,
        ) -> Result<crate::domain::BackupSet, AppError> {
            self.backup_sets.lock().unwrap().push(set.clone());
            self.backup_artifacts.lock().unwrap().extend(artifacts);
            Ok(set)
        }

        async fn get_backup_set(
            &self,
            id: crate::domain::BackupId,
        ) -> Result<Option<crate::domain::BackupSet>, AppError> {
            Ok(self.backup_sets.lock().unwrap().iter().find(|s| s.id == id).cloned())
        }

        async fn list_backup_sets(
            &self,
            limit: u32,
        ) -> Result<Vec<crate::domain::BackupSet>, AppError> {
            let sets = self.backup_sets.lock().unwrap();
            let mut list = sets.clone();
            list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            list.truncate(limit as usize);
            Ok(list)
        }

        async fn list_backup_artifacts(
            &self,
            set_id: crate::domain::BackupId,
        ) -> Result<Vec<crate::domain::BackupArtifact>, AppError> {
            let artifacts = self.backup_artifacts.lock().unwrap();
            Ok(artifacts.iter().filter(|a| a.set_id == set_id).cloned().collect())
        }

        async fn update_backup_set_state(
            &self,
            id: crate::domain::BackupId,
            state: crate::domain::BackupSetState,
            _actor: &str,
        ) -> Result<crate::domain::BackupSet, AppError> {
            let mut sets = self.backup_sets.lock().unwrap();
            let set = sets.iter_mut().find(|s| s.id == id).ok_or_else(|| AppError::not_found("backup_set"))?;
            set.state = state;
            if state == crate::domain::BackupSetState::Verified {
                set.verified_at = Some(Timestamp::now());
            } else if state == crate::domain::BackupSetState::Complete {
                set.completed_at = Some(Timestamp::now());
            }
            Ok(set.clone())
        }

        async fn delete_backup_set(
            &self,
            id: crate::domain::BackupId,
            _actor: &str,
        ) -> Result<(), AppError> {
            let mut sets = self.backup_sets.lock().unwrap();
            let orig_len = sets.len();
            sets.retain(|s| s.id != id);
            if sets.len() == orig_len {
                return Err(AppError::not_found("backup_set"));
            }
            self.backup_artifacts.lock().unwrap().retain(|a| a.set_id != id);
            Ok(())
        }

        async fn get_data_epoch(&self) -> Result<i64, AppError> {
            Ok(*self.data_epoch.lock().unwrap())
        }

        async fn increment_data_epoch(&self) -> Result<i64, AppError> {
            let mut ep = self.data_epoch.lock().unwrap();
            *ep += 1;
            Ok(*ep)
        }
        async fn prune_operational(
            &self,
            _: Timestamp,
        ) -> Result<crate::domain::RetentionReport, AppError> {
            Ok(crate::domain::RetentionReport::default())
        }
        async fn put_secret(
            &self,
            _: crate::domain::NewSecret,
            _: &str,
        ) -> Result<crate::domain::Secret, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn get_secret(
            &self,
            _: crate::domain::SecretId,
        ) -> Result<Option<crate::domain::Secret>, AppError> {
            Ok(None)
        }
        async fn list_secrets(
            &self,
            _: crate::domain::AppId,
        ) -> Result<Vec<crate::domain::Secret>, AppError> {
            Ok(vec![])
        }
        async fn delete_secret(&self, _: crate::domain::SecretId, _: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn rotate_secret(
            &self,
            _: crate::domain::SecretId,
            _: Vec<u8>,
            _: &str,
        ) -> Result<crate::domain::Secret, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn set_secret_status(
            &self,
            _: crate::domain::SecretId,
            _: crate::domain::SecretStatus,
            _: &str,
        ) -> Result<crate::domain::Secret, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn add_ssh_key(
            &self,
            _: crate::domain::NewSshKey,
        ) -> Result<crate::domain::SshKey, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn get_ssh_key_by_fingerprint(
            &self,
            _: &str,
        ) -> Result<Option<crate::domain::SshKey>, AppError> {
            Ok(None)
        }
        async fn get_ssh_key_by_label(
            &self,
            _: &str,
        ) -> Result<Option<crate::domain::SshKey>, AppError> {
            Ok(None)
        }
        async fn touch_ssh_key(
            &self,
            _: crate::domain::SshKeyId,
            _: Timestamp,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn append_app_metric(&self, _: crate::domain::AppMetric) -> Result<(), AppError> {
            Ok(())
        }
        async fn list_app_metrics(
            &self,
            _: crate::domain::AppId,
            _: u32,
        ) -> Result<Vec<crate::domain::AppMetric>, AppError> {
            Ok(vec![])
        }
        async fn create_user(
            &self,
            _: crate::domain::NewUser,
        ) -> Result<crate::domain::User, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn get_user(
            &self,
            _: crate::domain::UserId,
        ) -> Result<Option<crate::domain::User>, AppError> {
            Ok(None)
        }
        async fn get_user_by_email(
            &self,
            _: &str,
        ) -> Result<Option<crate::domain::User>, AppError> {
            Ok(None)
        }
        async fn list_users(&self) -> Result<Vec<crate::domain::User>, AppError> {
            Ok(vec![])
        }
        async fn set_user_role(
            &self,
            _: crate::domain::UserId,
            _: crate::domain::UserRole,
            _: &str,
        ) -> Result<crate::domain::User, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn touch_user(&self, _: crate::domain::UserId, _: Timestamp) -> Result<(), AppError> {
            Ok(())
        }
        async fn set_user_password_hash(
            &self,
            _: crate::domain::UserId,
            _: Option<&str>,
            _: &str,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn get_user_password_hash(
            &self,
            _: crate::domain::UserId,
        ) -> Result<Option<String>, AppError> {
            Ok(None)
        }
        async fn set_user_display_name(
            &self,
            _: crate::domain::UserId,
            _: &str,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn disable_user(
            &self,
            _: crate::domain::UserId,
            _: Timestamp,
            _: &str,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn enable_user(&self, _: crate::domain::UserId, _: &str) -> Result<(), AppError> {
            Ok(())
        }
        async fn get_user_disabled_at(
            &self,
            _: crate::domain::UserId,
        ) -> Result<Option<Timestamp>, AppError> {
            Ok(None)
        }
        async fn login_throttle_state(
            &self,
            _: &str,
            _: &str,
            _: Timestamp,
            _: Timestamp,
        ) -> Result<crate::domain::LoginThrottleState, AppError> {
            Ok(crate::domain::LoginThrottleState::default())
        }
        async fn record_login_failure(
            &self,
            _: &str,
            _: &str,
            _: Timestamp,
            _: Timestamp,
        ) -> Result<u32, AppError> {
            Ok(0)
        }
        async fn clear_login_failures(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<u64, AppError> {
            Ok(0)
        }
        async fn get_user_by_oidc_subject(
            &self,
            _: &str,
        ) -> Result<Option<crate::domain::User>, AppError> {
            Ok(None)
        }
        async fn get_user_oidc_subject(
            &self,
            _: crate::domain::UserId,
        ) -> Result<Option<String>, AppError> {
            Ok(None)
        }
        async fn set_user_oidc_subject(
            &self,
            _: crate::domain::UserId,
            _: Option<&str>,
            _: &str,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn create_api_token(
            &self,
            _: crate::domain::UserId,
            _: &str,
            _: &str,
            _: &str,
            _: Timestamp,
            _: Option<Timestamp>,
        ) -> Result<crate::domain::ApiToken, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn list_api_tokens(
            &self,
            _: crate::domain::UserId,
        ) -> Result<Vec<crate::domain::ApiToken>, AppError> {
            Ok(vec![])
        }
        async fn list_all_api_tokens(&self) -> Result<Vec<crate::domain::ApiToken>, AppError> {
            Ok(vec![])
        }
        async fn get_api_token(
            &self,
            _: crate::domain::UserId,
            _: &str,
        ) -> Result<Option<crate::domain::ApiToken>, AppError> {
            Ok(None)
        }
        async fn delete_api_token(
            &self,
            _: crate::domain::UserId,
            _: &str,
            _: &str,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn prune_expired_api_tokens(
            &self,
            _: crate::domain::Timestamp,
        ) -> Result<u64, AppError> {
            Ok(0)
        }
        async fn get_bootstrap_admin(&self) -> Result<Option<crate::domain::UserId>, AppError> {
            Ok(None)
        }
        async fn set_bootstrap_admin(&self, _: crate::domain::UserId) -> Result<(), AppError> {
            Ok(())
        }
        async fn query_audit(
            &self,
            _: crate::domain::AuditQuery,
        ) -> Result<Vec<crate::domain::AuditEvent>, AppError> {
            Ok(vec![])
        }
        async fn count_audit(&self) -> Result<i64, AppError> {
            Ok(0)
        }
        async fn vacuum_into(&self, _: &std::path::Path) -> Result<u64, AppError> {
            Err(AppError::not_found("stub"))
        }
        async fn record_update(&self, _: &crate::ports::UpdateRecord) -> Result<(), AppError> {
            Ok(())
        }
        async fn last_update(&self) -> Result<Option<crate::ports::UpdateRecord>, AppError> {
            Ok(None)
        }
        async fn list_updates(&self, _: u32) -> Result<Vec<crate::ports::UpdateRecord>, AppError> {
            Ok(vec![])
        }
        async fn mark_update_rolled_back(
            &self,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn create_notifier_channel(
            &self,
            _: &crate::ports::notifier::ChannelRecord,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn list_notifier_channels(
            &self,
        ) -> Result<Vec<crate::ports::notifier::ChannelRecord>, AppError> {
            Ok(vec![])
        }
        async fn disable_notifier_channel(&self, _: uuid::Uuid) -> Result<(), AppError> {
            Ok(())
        }
        async fn log_notifier_delivery(
            &self,
            _: uuid::Uuid,
            _: &str,
            _: &str,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Option<&str>,
            _: i64,
        ) -> Result<(), AppError> {
            Ok(())
        }
        async fn list_domains(
            &self,
            app: crate::domain::AppId,
        ) -> Result<Vec<crate::domain::Domain>, AppError> {
            let list = self.domains.lock().unwrap();
            Ok(list.iter().filter(|d| d.app_id == app).cloned().collect())
        }
        async fn add_domain(
            &self,
            new: crate::domain::NewDomain,
            _: &str,
        ) -> Result<crate::domain::Domain, AppError> {
            let mut list = self.domains.lock().unwrap();
            let d = crate::domain::Domain {
                id: crate::domain::DomainId::generate(),
                app_id: new.app_id,
                hostname: new.hostname,
                tls_status: crate::domain::TlsStatus::Provisioning,
                tls_expires: None,
                created_at: crate::domain::Timestamp::now(),
                verification_token: new.verification_token,
                verified_at: None,
                verification_method: None,
                route_timeout_secs: new.route_timeout_secs,
                rate_limit_rps: new.rate_limit_rps,
                rate_limit_burst: new.rate_limit_burst,
            };
            list.push(d.clone());
            Ok(d)
        }
        async fn remove_domain(&self, id: crate::domain::DomainId, _: &str) -> Result<(), AppError> {
            let mut list = self.domains.lock().unwrap();
            list.retain(|d| d.id != id);
            Ok(())
        }
        async fn get_domain_by_hostname(&self, hostname: &str) -> Result<Option<crate::domain::Domain>, AppError> {
            let list = self.domains.lock().unwrap();
            Ok(list.iter().find(|d| d.hostname == hostname).cloned())
        }
        async fn verify_domain(&self, hostname: &str, method: &str, _actor: &str) -> Result<crate::domain::Domain, AppError> {
            let mut list = self.domains.lock().unwrap();
            if let Some(d) = list.iter_mut().find(|d| d.hostname == hostname) {
                d.verified_at = Some(crate::domain::Timestamp::now());
                d.verification_method = Some(method.to_string());
                Ok(d.clone())
            } else {
                Err(AppError::not_found("domain"))
            }
        }
        async fn get_git_source(&self, _app_id: crate::domain::AppId) -> Result<Option<crate::domain::GitSource>, AppError> {
            Ok(None)
        }
        async fn upsert_git_source(&self, _source: crate::domain::GitSource) -> Result<(), AppError> {
            Ok(())
        }
        async fn delete_git_source(&self, _app_id: crate::domain::AppId) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn list_pollable_sources(&self) -> Result<Vec<crate::domain::GitSource>, AppError> {
            Ok(vec![])
        }
        async fn record_observed_commit(
            &self,
            _app_id: crate::domain::AppId,
            _expected_prev: Option<&str>,
            _commit: &str,
            _at: Timestamp,
        ) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn record_deployed_commit(
            &self,
            _app_id: crate::domain::AppId,
            _expected_prev: Option<&str>,
            _commit: &str,
            _at: Timestamp,
        ) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn insert_event(
            &self,
            _source: &str,
            _external_id: &str,
            _payload_hash: &str,
            _now: Timestamp,
        ) -> Result<crate::domain::InsertEventOutcome, AppError> {
            Ok(crate::domain::InsertEventOutcome::New)
        }
        async fn attach_job(
            &self,
            _source: &str,
            _external_id: &str,
            _job_id: crate::domain::JobId,
        ) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn count_inbox_since(
            &self,
            _source: &str,
            _since: Timestamp,
        ) -> Result<u32, AppError> {
            Ok(0)
        }
        async fn list_recent_events(
            &self,
            _limit: u32,
        ) -> Result<Vec<crate::domain::InboxEvent>, AppError> {
            Ok(vec![])
        }
        async fn prune_inbox_before(
            &self,
            _cutoff: Timestamp,
        ) -> Result<u64, AppError> {
            Ok(0)
        }
        async fn insert_build_record(
            &self,
            record: crate::domain::NewBuildRecord,
        ) -> Result<crate::domain::BuildRecord, AppError> {
            Ok(crate::domain::BuildRecord {
                id: record.id,
                app_id: record.app_id,
                job_id: record.job_id,
                commit_sha: record.commit_sha,
                repo_url: record.repo_url,
                subpath: record.subpath,
                dockerfile: record.dockerfile,
                engine_kind: record.engine_kind,
                engine_version: record.engine_version,
                rootless: record.rootless,
                network_policy: record.network_policy,
                image_digest: None,
                state: crate::domain::BuildState::Running,
                error: None,
                log_ref: None,
                started_at: record.started_at,
                finished_at: None,
            })
        }
        async fn get_build_record(
            &self,
            _id: crate::domain::BuildId,
        ) -> Result<Option<crate::domain::BuildRecord>, AppError> {
            Ok(None)
        }
        async fn list_build_records(
            &self,
            _app_id: crate::domain::AppId,
            _limit: u32,
        ) -> Result<Vec<crate::domain::BuildRecord>, AppError> {
            Ok(vec![])
        }
        async fn update_build_record_state(
            &self,
            _id: crate::domain::BuildId,
            _state: crate::domain::BuildState,
            _image_digest: Option<&str>,
            _error: Option<&str>,
            _log_ref: Option<&str>,
            _finished_at: Option<Timestamp>,
        ) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn enqueue_outbox(
            &self,
            _topic: &str,
            _payload_json: &str,
            _dedupe_key: Option<&str>,
            _correlation_id: Option<&str>,
            _now: Timestamp,
        ) -> Result<crate::domain::EnqueueOutcome, AppError> {
            Ok(crate::domain::EnqueueOutcome::Enqueued(crate::domain::OutboxId::new()))
        }
        async fn claim_outbox_batch(
            &self,
            _now: Timestamp,
            _lease_secs: i64,
            _limit: u32,
        ) -> Result<Vec<crate::domain::OutboxMessage>, AppError> {
            Ok(vec![])
        }
        async fn settle_outbox(
            &self,
            _id: crate::domain::OutboxId,
            _success: bool,
            _error: Option<&str>,
            _next_try_at: Option<Timestamp>,
            _dead: bool,
            _now: Timestamp,
        ) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn count_pending_outbox(&self) -> Result<u64, AppError> {
            Ok(0)
        }
        async fn prune_delivered_outbox(&self, _cutoff: Timestamp) -> Result<u64, AppError> {
            Ok(0)
        }
        async fn list_outbox_subscriptions(
            &self,
            _topic: Option<&str>,
        ) -> Result<Vec<crate::domain::OutboxSubscription>, AppError> {
            Ok(vec![])
        }
        async fn add_outbox_subscription(
            &self,
            topic: &str,
            channel_id: uuid::Uuid,
            min_severity: &str,
            now: Timestamp,
        ) -> Result<crate::domain::OutboxSubscription, AppError> {
            Ok(crate::domain::OutboxSubscription {
                id: uuid::Uuid::new_v4(),
                topic: topic.to_string(),
                channel_id,
                min_severity: min_severity.to_string(),
                enabled: true,
                created_at: now,
            })
        }
        async fn remove_outbox_subscription(
            &self,
            _topic: &str,
            _channel_id: uuid::Uuid,
        ) -> Result<bool, AppError> {
            Ok(true)
        }
        async fn create_credential(&self, cred: crate::domain::ServerCredential) -> Result<(), AppError> {
            let mut list = self.credentials.lock().unwrap();
            list.push(cred);
            Ok(())
        }
        async fn get_credential_by_hash(&self, secret_hash: &str) -> Result<Option<crate::domain::ServerCredential>, AppError> {
            let list = self.credentials.lock().unwrap();
            Ok(list.iter().find(|c| c.secret_hash == secret_hash && c.revoked_at.is_none()).cloned())
        }
        async fn consume_enroll_credential(
            &self,
            secret_hash: &str,
            at: crate::domain::Timestamp,
        ) -> Result<Option<crate::domain::ServerCredential>, AppError> {
            let mut list = self.credentials.lock().unwrap();
            if let Some(c) = list.iter_mut().find(|c| c.secret_hash == secret_hash && c.kind == "enroll") {
                if c.consumed_at.is_some() || c.revoked_at.is_some() {
                    return Ok(None);
                }
                if let Some(exp) = c.expires_at {
                    if exp.0 < at.0 {
                        return Ok(None);
                    }
                }
                c.consumed_at = Some(at);
                Ok(Some(c.clone()))
            } else {
                Ok(None)
            }
        }
        async fn revoke_credentials(&self, server_id: crate::domain::ServerId, kind: Option<&str>) -> Result<(), AppError> {
            let mut list = self.credentials.lock().unwrap();
            let now = crate::domain::Timestamp::now();
            for c in list.iter_mut() {
                if c.server_id == server_id && (kind.is_none() || kind == Some(c.kind.as_str())) {
                    c.revoked_at = Some(now);
                }
            }
            Ok(())
        }
        async fn touch_credential(&self, id: uuid::Uuid, at: crate::domain::Timestamp) -> Result<(), AppError> {
            let mut list = self.credentials.lock().unwrap();
            if let Some(c) = list.iter_mut().find(|c| c.id == id) {
                c.last_used_at = Some(at);
            }
            Ok(())
        }
        async fn upsert_cloud_credential(&self, cred: crate::domain::CloudCredential) -> Result<(), AppError> {
            let mut list = self.cloud_credentials.lock().unwrap();
            list.retain(|c| !(c.provider == cred.provider && c.account == cred.account));
            list.push(cred);
            Ok(())
        }
        async fn get_cloud_credential(&self, provider: &str, account: &str) -> Result<Option<crate::domain::CloudCredential>, AppError> {
            let list = self.cloud_credentials.lock().unwrap();
            Ok(list.iter().find(|c| c.provider == provider && c.account == account).cloned())
        }
        async fn list_cloud_credentials(&self) -> Result<Vec<crate::domain::CloudCredential>, AppError> {
            let list = self.cloud_credentials.lock().unwrap();
            Ok(list.clone())
        }
        async fn delete_cloud_credential(&self, provider: &str, account: &str) -> Result<bool, AppError> {
            let mut list = self.cloud_credentials.lock().unwrap();
            let before = list.len();
            list.retain(|c| !(c.provider == provider && c.account == account));
            Ok(list.len() < before)
        }
        async fn get_preview_policy(&self, app_id: AppId) -> Result<Option<PreviewPolicy>, AppError> {
            let map = self.preview_policies.lock().unwrap();
            Ok(map.get(&app_id).cloned())
        }
        async fn set_preview_policy(&self, policy: &PreviewPolicy) -> Result<(), AppError> {
            let mut map = self.preview_policies.lock().unwrap();
            map.insert(policy.app_id, policy.clone());
            Ok(())
        }
        async fn create_preview(&self, prev: &PreviewEnvironment) -> Result<(), AppError> {
            let mut list = self.previews.lock().unwrap();
            list.push(prev.clone());
            Ok(())
        }
        async fn get_preview(&self, id: PreviewId) -> Result<Option<PreviewEnvironment>, AppError> {
            let list = self.previews.lock().unwrap();
            Ok(list.iter().find(|p| p.id == id).cloned())
        }
        async fn get_preview_by_hostname(&self, hostname: &str) -> Result<Option<PreviewEnvironment>, AppError> {
            let list = self.previews.lock().unwrap();
            Ok(list.iter().find(|p| p.hostname == hostname).cloned())
        }
        async fn find_open_preview(&self, base_app_id: AppId, branch: &str) -> Result<Option<PreviewEnvironment>, AppError> {
            let list = self.previews.lock().unwrap();
            Ok(list.iter().find(|p| p.base_app_id == base_app_id && p.branch == branch && p.status.is_open()).cloned())
        }
        async fn list_previews(&self, base_app_id: AppId) -> Result<Vec<PreviewEnvironment>, AppError> {
            let list = self.previews.lock().unwrap();
            Ok(list.iter().filter(|p| p.base_app_id == base_app_id).cloned().collect())
        }
        async fn list_expired_previews(&self, now: Timestamp) -> Result<Vec<PreviewEnvironment>, AppError> {
            let list = self.previews.lock().unwrap();
            Ok(list.iter().filter(|p| p.expires_at.is_some_and(|exp| exp <= now) && p.status.is_open()).cloned().collect())
        }
        async fn update_preview_status(
            &self,
            id: PreviewId,
            status: PreviewStatus,
            shadow_app_id: Option<AppId>,
            image_ref: Option<&str>,
            url: Option<&str>,
            job_id: Option<JobId>,
            now: Timestamp,
        ) -> Result<(), AppError> {
            let mut list = self.previews.lock().unwrap();
            if let Some(p) = list.iter_mut().find(|p| p.id == id) {
                let terminal_transition_allowed = match p.status {
                    PreviewStatus::Destroying => matches!(status, PreviewStatus::Destroying | PreviewStatus::Destroyed),
                    PreviewStatus::Destroyed => status == PreviewStatus::Destroyed,
                    _ => true,
                };
                if !terminal_transition_allowed {
                    return Err(AppError::ConflictMessage {
                        resource: "preview_lifecycle",
                        reason: "teardown already owns this preview".into(),
                    });
                }
                p.status = status;
                if shadow_app_id.is_some() {
                    p.shadow_app_id = shadow_app_id;
                }
                if let Some(img) = image_ref {
                    p.image_ref = Some(img.to_string());
                }
                if let Some(u) = url {
                    p.url = Some(u.to_string());
                }
                if job_id.is_some() {
                    p.job_id = job_id;
                }
                p.updated_at = now;
            }
            Ok(())
        }
        async fn set_preview_failure(
            &self,
            id: PreviewId,
            failure: &crate::domain::FailureReport,
            now: Timestamp,
        ) -> Result<(), AppError> {
            let mut list = self.previews.lock().unwrap();
            let preview = list.iter_mut().find(|p| p.id == id)
                .ok_or_else(|| AppError::not_found("preview_environment"))?;
            if matches!(preview.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
                return Err(AppError::ConflictMessage {
                    resource: "preview_lifecycle",
                    reason: "teardown already owns this preview".into(),
                });
            }
            preview.status = PreviewStatus::Failed;
            preview.failure = Some(failure.clone());
            preview.updated_at = now;
            Ok(())
        }
        async fn update_preview_revision(
            &self,
            id: PreviewId,
            commit_sha: &str,
            expires_at: Timestamp,
            now: Timestamp,
        ) -> Result<(), AppError> {
            let mut list = self.previews.lock().unwrap();
            let preview = list.iter_mut().find(|p| p.id == id)
                .ok_or_else(|| AppError::not_found("preview_environment"))?;
            if matches!(preview.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
                return Err(AppError::ConflictMessage {
                    resource: "preview_lifecycle",
                    reason: "preview teardown already started".into(),
                });
            }
            preview.commit_sha = Some(commit_sha.to_string());
            preview.expires_at = Some(expires_at);
            preview.status = PreviewStatus::Pending;
            preview.failure = None;
            preview.updated_at = now;
            Ok(())
        }

        async fn update_preview_commit(
            &self,
            id: PreviewId,
            commit_sha: Option<&str>,
            expires_at: Option<Timestamp>,
            now: Timestamp,
        ) -> Result<(), AppError> {
            let mut list = self.previews.lock().unwrap();
            let p = list.iter_mut().find(|p| p.id == id)
                .ok_or_else(|| AppError::not_found("preview_environment"))?;
            if matches!(p.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
                return Err(AppError::ConflictMessage {
                    resource: "preview_lifecycle",
                    reason: "preview teardown already owns its lifecycle".into(),
                });
            }
            if let Some(sha) = commit_sha {
                p.commit_sha = Some(sha.to_string());
            }
            if expires_at.is_some() {
                p.expires_at = expires_at;
            }
            p.updated_at = now;
            Ok(())
        }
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
        ) -> Result<(), AppError> {
            let mut previews = self.previews.lock().unwrap();
            let preview = previews.iter_mut().find(|p| p.id == id)
                .ok_or_else(|| AppError::not_found("preview_environment"))?;
            if preview.commit_sha.as_deref() != expected_commit
                || preview.built_commit_sha.as_deref() != expected_commit
                || matches!(preview.status, PreviewStatus::Destroying | PreviewStatus::Destroyed)
            {
                return Err(AppError::ConflictMessage {
                    resource: "preview_revision",
                    reason: "desired revision changed or teardown won before live publication".into(),
                });
            }
            preview.status = PreviewStatus::Live;
            preview.shadow_app_id = Some(shadow_app_id);
            preview.image_ref = Some(image_ref.to_string());
            preview.url = Some(url.to_string());
            if job_id.is_some() { preview.job_id = job_id; }
            preview.expires_at = Some(expires_at);
            preview.failure = None;
            preview.updated_at = now;
            Ok(())
        }
        async fn set_preview_build(
            &self,
            id: PreviewId,
            requested_commit: Option<&str>,
            built_commit: &str,
            image_ref: &str,
            now: Timestamp,
        ) -> Result<(), AppError> {
            let mut previews = self.previews.lock().unwrap();
            let preview = previews.iter_mut().find(|p| p.id == id)
                .ok_or_else(|| AppError::not_found("preview_environment"))?;
            if matches!(preview.status, PreviewStatus::Destroying | PreviewStatus::Destroyed)
                || preview.commit_sha.as_deref() != requested_commit
            {
                return Err(AppError::ConflictMessage {
                    resource: "preview_revision",
                    reason: "desired commit changed while building".into(),
                });
            }
            preview.commit_sha = Some(built_commit.to_string());
            preview.built_commit_sha = Some(built_commit.to_string());
            preview.image_ref = Some(image_ref.to_string());
            preview.status = PreviewStatus::Building;
            preview.failure = None;
            preview.updated_at = now;
            Ok(())
        }
        async fn list_apps_by_kind(&self, kind: AppKind) -> Result<Vec<App>, AppError> {
            Ok(self.apps.lock().unwrap().iter().filter(|a| a.kind == kind).cloned().collect())
        }
    }
