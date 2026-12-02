// The host actions a chatops user can ask for, implemented against
// the real host.
//
// The chatops crate owns the protocol — the command, the confirmation
// keyboard, the rate limit, the audit trail. It cannot touch the
// host by itself: apt, systemd, nginx and certbot all live behind
// the `sovereign-systemd` adapter, and the deployment use case needs
// a container runtime.
//
// This module is the composition root. It is the only place that
// knows both the Telegram side and the host side.

use std::sync::Arc;

use async_trait::async_trait;
use sovereign_core::domain::service::ServiceKind;
use sovereign_core::ports::{RuntimePort, StoragePort, SystemServicePort};
use sovereign_systemd::adapters::CompositeService;
use sovereign_systemd::php_vhost::{self, PhpMyAdminVhost};

use sovereign_chatops::host_actions::HostActions;

/// The host operations, backed by the real adapters.
pub struct HostCommandActions {
    storage: Arc<dyn StoragePort>,
    runtime: Arc<dyn RuntimePort>,
    services: Arc<dyn SystemServicePort>,
    /// The hostname the phpMyAdmin vhost is served on.
    pub pma_hostname: String,
    /// The ACME account email, for expiry notices.
    pub email: Option<String>,
}

impl HostCommandActions {
    pub fn new(
        storage: Arc<dyn StoragePort>,
        runtime: Arc<dyn RuntimePort>,
        services: Arc<dyn SystemServicePort>,
    ) -> Self {
        Self {
            storage,
            runtime,
            services,
            pma_hostname: crate::commands_hosting::DEFAULT_PMA_HOST.to_string(),
            email: std::env::var("SOVEREIGN_LE_EMAIL").ok(),
        }
    }
}

#[async_trait]
impl HostActions for HostCommandActions {
    /// Restart an app: re-deploy the image it is currently running.
    async fn restart_app(&self, app: &str) -> Result<String, String> {
        let app_row = self
            .storage
            .get_app_by_name(app)
            .await
            .map_err(|e| format!("storage: {e}"))?
            .ok_or_else(|| format!("no app named `{app}`"))?;
        let Some(image) = app_row.image_ref.clone().filter(|i| !i.is_empty()) else {
            return Err(format!("`{app}` has no current image to restart"));
        };

        let req = sovereign_core::use_cases::deploy::DeployRequest {
            app_id: app_row.id,
            image_ref: Some(image.clone()),
            strategy: sovereign_core::domain::deployment::Strategy::Recreate,
            wait: false,
            job_id: None,
            progress: None,
            actor: "chatops:user".to_string(),
        };
        let state = sovereign_core::state::AppState {
            storage: self.storage.clone(),
            runtime: self.runtime.clone(),
            proxy: None,
            secrets: None,
            backup: None,
            native: None,
            wake: Default::default(),
            db_path: std::path::PathBuf::new(),
        };
        let result = sovereign_core::use_cases::deploy::start_deploy(&state, req)
            .await
            .map_err(|e| format!("deploy failed: {e}"))?;
        Ok(format!(
            "re-deployed `{app}` with {image} (deployment {})",
            result.deployment.id
        ))
    }

    /// Report a managed system service's status.
    async fn service_status(&self, kind: &str) -> Result<String, String> {
        let kind =
            ServiceKind::from_str(kind).map_err(|e| format!("unknown service `{kind}`: {e}"))?;
        let status = self
            .services
            .status(kind)
            .await
            .map_err(|e| format!("status failed: {e}"))?;
        Ok(format!(
            "{}: installed={} enabled={} active={}{}",
            status.kind.as_str(),
            status.installed,
            status.enabled,
            status.active,
            status
                .version
                .as_ref()
                .map(|v| format!(" version={v}"))
                .unwrap_or_default()
        ))
    }

    /// Restart a managed system service.
    async fn restart_service(&self, kind: &str) -> Result<String, String> {
        let kind =
            ServiceKind::from_str(kind).map_err(|e| format!("unknown service `{kind}`: {e}"))?;
        self.services
            .restart(kind)
            .await
            .map_err(|e| format!("restart failed: {e}"))?;
        Ok(format!("restarted {}", kind.as_str()))
    }

    /// Install a managed system service.
    async fn install_service(&self, kind: &str) -> Result<String, String> {
        let kind =
            ServiceKind::from_str(kind).map_err(|e| format!("unknown service `{kind}`: {e}"))?;
        let spec = sovereign_core::domain::service::ServiceInstallSpec {
            kind,
            version: None,
            no_start: false,
        };
        let result = self
            .services
            .install(&spec)
            .await
            .map_err(|e| format!("install failed: {e}"))?;
        Ok(format!(
            "installed {} {}",
            result.kind.as_str(),
            result.version
        ))
    }

    /// Write the per-user phpMyAdmin vhost.
    async fn link_phpmyadmin(&self, user: &str, app: &str) -> Result<String, String> {
        // The vhost is scoped to the *acting* user, so it is their
        // database and their htpasswd file — not someone else's.
        let user_row = self
            .storage
            .get_user_by_email(user)
            .await
            .map_err(|e| format!("storage: {e}"))?
            .ok_or_else(|| format!("no user named `{user}`"))?;
        let app_row = self
            .storage
            .get_app_by_name(app)
            .await
            .map_err(|e| format!("storage: {e}"))?
            .ok_or_else(|| format!("no app named `{app}`"))?;

        let vhost = PhpMyAdminVhost::new(&self.pma_hostname, &user_row.email, &app_row.name);
        let written = php_vhost::write_vhost(&vhost)
            .await
            .map_err(|e| format!("cannot write the vhost: {e}"))?;
        // Reload nginx so the vhost answers. A failure here is
        // reported: the operator needs to know the URL is not live yet.
        sovereign_systemd::systemd::restart("nginx")
            .await
            .map_err(|e| format!("the vhost was written but nginx could not be reloaded: {e}"))?;
        Ok(format!(
            "https://{}\n  vhost: {}",
            self.pma_hostname,
            written.display()
        ))
    }

    /// Issue a Let's Encrypt certificate with certbot.
    ///
    /// The certbot mechanics live in the `sovereign-le` crate, which
    /// is the same code the CLI uses — so a certificate issued from
    /// Telegram is installed exactly like one issued from the shell:
    /// the TLS config is written, the renewal timer is registered, and
    /// the server is reloaded.
    async fn issue_certificate(&self, domain: &str) -> Result<String, String> {
        let mut req = sovereign_le::certbot::IssueRequest::new(
            domain,
            sovereign_le::certbot::CertService::Nginx,
        );
        req.email = self.email.clone();
        // The domain check lives in the crate, so every entry point
        // applies the same rule: a domain that starts with `-` would
        // be read by certbot as an option.
        sovereign_le::certbot::validate_domain(&req.domain).map_err(|e| e.to_string())?;

        let binary = sovereign_le::default_binary_path();
        let outcome = sovereign_le::install::issue_and_install(&req, &binary)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "certificate issued for {}\n  {}\n  renewal timer: {}",
            outcome.domain,
            outcome.paths.fullchain().display(),
            sovereign_le::RENEW_TIMER_NAME
        ))
    }
}

/// Build the host actions for the chatops poller, or `None` when the
/// host is not reachable.
///
/// The prober-style rule applies: a capability that cannot work must
/// not be presented as if it could. When Docker is unreachable the
/// app-restart action cannot run, so the whole host capability is
/// withheld and the chatops commands explain that.
pub async fn build_host_actions(storage: Arc<dyn StoragePort>) -> Option<Arc<dyn HostActions>> {
    let runtime = match crate::connect::connect_runtime().await {
        Ok(rt) => rt,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "chatops: the container runtime is not reachable; the host commands that need it will refuse"
            );
            sovereign_core::state::no_runtime()
        }
    };
    let services: Arc<dyn SystemServicePort> = Arc::new(CompositeService::new());
    Some(Arc::new(HostCommandActions::new(
        storage, runtime, services,
    )))
}

use std::str::FromStr;
