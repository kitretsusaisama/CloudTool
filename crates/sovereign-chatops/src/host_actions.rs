// The host-level actions a chatops confirmation can authorise.
//
// The chatops crate owns the *protocol*: the commands, the
// confirmation keyboard, the rate limit, the audit trail. It does
// not know how to restart a systemd service or write an nginx
// vhost — those need the host.
//
// So the capability is injected. The binary (the composition root)
// provides the implementation; the chatops crate never calls apt,
// systemctl or nginx directly.
//
// Every method returns a human-readable result, because that string
// is what the bot sends back to the phone.

use async_trait::async_trait;

/// The host operations a chatops user can ask for.
#[async_trait]
pub trait HostActions: Send + Sync {
    /// Restart an app: re-deploy the image it is currently running.
    async fn restart_app(&self, app: &str) -> Result<String, String>;

    /// Report a managed system service's status.
    async fn service_status(&self, kind: &str) -> Result<String, String>;

    /// Restart a managed system service.
    async fn restart_service(&self, kind: &str) -> Result<String, String>;

    /// Install a managed system service.
    async fn install_service(&self, kind: &str) -> Result<String, String>;

    /// Write the per-user phpMyAdmin vhost for an app and return the
    /// URL it is served on.
    async fn link_phpmyadmin(&self, user: &str, app: &str) -> Result<String, String>;

    /// Issue a Let's Encrypt certificate for a domain.
    async fn issue_certificate(&self, domain: &str) -> Result<String, String>;
}

/// A `HostActions` that refuses everything.
///
/// Used when the daemon runs without host access (a container, a
/// dev box, a read-only deployment). The chatops commands still
/// exist and still explain themselves; they just cannot act. That is
/// better than the alternative — the command would not exist and the
// operator would get "unknown command".
pub struct NoHostActions;

#[async_trait]
impl HostActions for NoHostActions {
    async fn restart_app(&self, _app: &str) -> Result<String, String> {
        Err("this deployment has no host access; run the command on the host".to_string())
    }
    async fn service_status(&self, _kind: &str) -> Result<String, String> {
        Err("this deployment has no host access; run the command on the host".to_string())
    }
    async fn restart_service(&self, _kind: &str) -> Result<String, String> {
        Err("this deployment has no host access; run the command on the host".to_string())
    }
    async fn install_service(&self, _kind: &str) -> Result<String, String> {
        Err("this deployment has no host access; run the command on the host".to_string())
    }
    async fn link_phpmyadmin(&self, _user: &str, _app: &str) -> Result<String, String> {
        Err("this deployment has no host access; run the command on the host".to_string())
    }
    async fn issue_certificate(&self, _domain: &str) -> Result<String, String> {
        Err("this deployment has no host access; run the command on the host".to_string())
    }
}
