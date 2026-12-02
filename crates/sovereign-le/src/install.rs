// Installing an issued certificate.
//
// Issuing a certificate is only half the job. The other half is
// making the server *use* it, and making sure it keeps using it when
// the certificate is renewed.
//
// So this module does three things:
//
// 1. Writes the TLS material into the service's configuration (the
//    nginx snippet that points at the certificate and the key).
// 2. Registers the renewal timer, so the certificate is renewed
//    before it expires.
// 3. Runs the deploy hook, so the server picks up the new
//    certificate without a restart.
//
// The rendering is pure; only the file writes and the `systemctl`
// calls touch the host.

use std::path::{Path, PathBuf};

use crate::certbot::{CertPaths, CertService, Challenge, IssueRequest, LeError};
use crate::timer;

/// Where the nginx TLS snippets live.
pub const NGINX_SNIPPET_DIR: &str = "/etc/nginx/snippets";

/// The path of the TLS snippet for a domain.
pub fn nginx_tls_snippet_path(domain: &str) -> PathBuf {
    PathBuf::from(NGINX_SNIPPET_DIR).join(format!("sovereign-le-{}.conf", domain))
}

/// Render the nginx snippet that points at a certificate.
///
/// The snippet is written per domain so a vhost can `include` exactly
/// the one it needs. A single shared snippet would mean every vhost
/// gets every certificate — and nginx would serve the wrong one.
pub fn render_nginx_tls_snippet(domain: &str, paths: &CertPaths) -> String {
    format!(
        r#"# Managed by Sovereign. Do not edit by hand.
# The TLS certificate for {domain}.
ssl_certificate {cert};
ssl_certificate_key {key};
ssl_trusted_certificate {cert};
ssl_protocols TLSv1.2 TLSv1.3;
"#,
        domain = domain,
        cert = crate::paths::posix(&paths.fullchain()),
        key = crate::paths::posix(&paths.privkey()),
    )
}

/// Write the nginx TLS snippet for a domain.
pub async fn write_nginx_tls_snippet(domain: &str, paths: &CertPaths) -> Result<PathBuf, LeError> {
    let path = nginx_tls_snippet_path(domain);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| LeError::Write {
                path: parent.display().to_string(),
                message: e.to_string(),
            })?;
    }
    let body = render_nginx_tls_snippet(domain, paths);
    tokio::fs::write(&path, body.as_bytes())
        .await
        .map_err(|e| LeError::Write {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
    Ok(path)
}

/// Write the renewal timer and its service unit, and enable the
/// timer.
///
/// The timer is enabled with `systemctl enable --now`, so it is
/// running the moment the command returns — a certificate that is
/// issued but never renewed is a certificate that expires.
pub async fn install_renewal_timer(binary_path: &str) -> Result<Vec<PathBuf>, LeError> {
    let timer_path = timer::timer_unit_path();
    let service_path = timer::service_unit_path();

    for path in [&timer_path, &service_path] {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| LeError::Write {
                    path: parent.display().to_string(),
                    message: e.to_string(),
                })?;
        }
    }

    tokio::fs::write(&timer_path, timer::render_timer_unit().as_bytes())
        .await
        .map_err(|e| LeError::Write {
            path: timer_path.display().to_string(),
            message: e.to_string(),
        })?;
    tokio::fs::write(
        &service_path,
        timer::render_service_unit(binary_path).as_bytes(),
    )
    .await
    .map_err(|e| LeError::Write {
        path: service_path.display().to_string(),
        message: e.to_string(),
    })?;

    // systemd must be told to re-read the units before it will
    // enable them.
    systemctl(&["daemon-reload"]).await?;
    systemctl(&[
        "enable",
        "--now",
        &format!("{}.timer", timer::RENEW_TIMER_NAME),
    ])
    .await?;

    Ok(vec![timer_path, service_path])
}

/// Remove the renewal timer.
pub async fn remove_renewal_timer() -> Result<(), LeError> {
    let _ = systemctl(&[
        "disable",
        "--now",
        &format!("{}.timer", timer::RENEW_TIMER_NAME),
    ])
    .await;
    let _ = tokio::fs::remove_file(timer::timer_unit_path()).await;
    let _ = tokio::fs::remove_file(timer::service_unit_path()).await;
    let _ = systemctl(&["daemon-reload"]).await;
    Ok(())
}

/// The renewal timer's status: is it installed, and is it enabled?
pub async fn renewal_timer_status() -> Result<(bool, bool), LeError> {
    let installed = timer::timer_unit_path().exists();
    let enabled = systemctl(&["is-enabled", &format!("{}.timer", timer::RENEW_TIMER_NAME)])
        .await
        .map(|_| true)
        .unwrap_or(false);
    Ok((installed, enabled))
}

/// The renewal timer's status, for a specific unit path.
///
/// The path is a parameter so the caller — the doctor — can point at
/// a fixture instead of the real `/etc/systemd/system`.
pub async fn renewal_timer_status_at(unit_path: &Path) -> Result<(bool, bool), LeError> {
    let installed = unit_path.exists();
    let enabled = systemctl(&["is-enabled", &format!("{}.timer", timer::RENEW_TIMER_NAME)])
        .await
        .map(|_| true)
        .unwrap_or(false);
    Ok((installed, enabled))
}

/// The outcome of an issuance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueOutcome {
    /// The domain the certificate is for.
    pub domain: String,
    /// The service it was issued for.
    pub service: CertService,
    /// Where the certificate files are.
    pub paths: CertPaths,
    /// Whether the staging environment was used.
    pub staging: bool,
    /// The nginx TLS snippet that was written, if any.
    pub nginx_snippet: Option<PathBuf>,
    /// The renewal timer units that were written.
    pub timer_units: Vec<PathBuf>,
    /// Whether the server was reloaded to pick up the certificate.
    pub reloaded: bool,
}

/// Issue a certificate and install it.
///
/// The order matters: the certificate is issued first (that is the
/// part that can fail on the network), and only then is the
/// configuration touched. A failed issuance must not leave a
/// half-configured server behind.
pub async fn issue_and_install(
    req: &IssueRequest,
    binary_path: &str,
) -> Result<IssueOutcome, LeError> {
    // The HTTP-01 challenge has to be servable *before* the
    // certificate exists, so the webroot and its nginx snippet are
    // set up first.
    if let Challenge::Http01 { webroot } = &req.challenge {
        tokio::fs::create_dir_all(webroot)
            .await
            .map_err(|e| LeError::Write {
                path: webroot.display().to_string(),
                message: e.to_string(),
            })?;
        crate::webroot::write_challenge_snippet().await?;
    }

    let paths = crate::certbot::issue(req).await?;

    // Install the TLS material into the service's configuration.
    let nginx_snippet = match req.service {
        CertService::Nginx | CertService::PhpMyAdmin => {
            Some(write_nginx_tls_snippet(&req.domain, &paths).await?)
        }
        CertService::Caddy => None,
    };

    // Register the renewal timer.
    let timer_units = install_renewal_timer(binary_path).await?;

    // Make the server load the certificate. certbot ran a deploy hook
    // too, but the hook only fires on *renewal* — a fresh issuance
    // does not trigger it.
    let reloaded = match req.service.reload_unit() {
        Some(unit) => systemctl(&["reload", unit]).await.is_ok(),
        None => false,
    };

    Ok(IssueOutcome {
        domain: req.domain.clone(),
        service: req.service,
        paths,
        staging: req.staging,
        nginx_snippet,
        timer_units,
        reloaded,
    })
}

/// Run a `systemctl` command.
///
/// The output is returned on success. On failure the error carries
/// the last few lines of stderr — which is where systemd puts the
/// reason.
async fn systemctl(args: &[&str]) -> Result<String, LeError> {
    let output = tokio::process::Command::new("systemctl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| LeError::Spawn(e.to_string()))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<&str> = stderr.lines().rev().take(4).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Err(LeError::Failed(format!(
        "systemctl {} failed: {}",
        args.join(" "),
        tail.join("; ")
    )))
}

/// The path of the Sovereign binary, as the timer unit will call it.
///
/// The unit has to call *a* binary that understands
/// `service le renew --all`. Using the running executable's path is
/// right in almost every case, but an operator who installs Sovereign
/// somewhere else can override it.
pub fn default_binary_path() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .map(|n| format!("/usr/local/bin/{n}"))
        .unwrap_or_else(|| "/usr/local/bin/sovereign".to_string())
}

/// Whether a path looks like a usable binary path for a unit file.
pub fn is_usable_binary_path(path: &str) -> bool {
    !path.trim().is_empty() && !path.contains(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> CertPaths {
        CertPaths {
            base: PathBuf::from("/etc/letsencrypt/live/example.com"),
        }
    }

    /// The snippet must point at the certificate *and* the key — a
    /// snippet with only the certificate makes nginx refuse to start.
    #[test]
    fn the_snippet_names_the_certificate_and_the_key() {
        let s = render_nginx_tls_snippet("example.com", &paths());
        assert!(
            s.contains("ssl_certificate /etc/letsencrypt/live/example.com/fullchain.pem;"),
            "{s}"
        );
        assert!(
            s.contains("ssl_certificate_key /etc/letsencrypt/live/example.com/privkey.pem;"),
            "{s}"
        );
    }

    /// Each domain gets its own snippet: a vhost includes exactly
    /// the certificate it needs.
    #[test]
    fn each_domain_has_its_own_snippet() {
        let a = nginx_tls_snippet_path("a.example.com");
        let b = nginx_tls_snippet_path("b.example.com");
        assert_ne!(a, b);
        assert!(a
            .to_string_lossy()
            .ends_with("sovereign-le-a.example.com.conf"));
    }

    /// The snippet is a TLS configuration, not a vhost: it is
    /// included *inside* a server block.
    #[test]
    fn the_snippet_is_includable_not_a_server_block() {
        let s = render_nginx_tls_snippet("example.com", &paths());
        assert!(!s.contains("server {"), "{s}");
        assert!(!s.contains("server_name"), "{s}");
    }

    /// The snippet must be modern TLS only.
    #[test]
    fn the_snippet_requires_tls_1_2_or_better() {
        let s = render_nginx_tls_snippet("example.com", &paths());
        assert!(s.contains("ssl_protocols TLSv1.2 TLSv1.3;"), "{s}");
        assert!(!s.contains("TLSv1.1"), "{s}");
        assert!(!s.contains("SSLv3"), "{s}");
    }

    /// A binary path with a space would split into two arguments in
    /// the unit file.
    #[test]
    fn a_binary_path_with_spaces_is_rejected() {
        assert!(is_usable_binary_path("/usr/local/bin/sovereign"));
        assert!(!is_usable_binary_path("/opt/my apps/sovereign"));
        assert!(!is_usable_binary_path("   "));
    }

    /// The default binary path is absolute — a unit file runs with
    /// no working directory and a minimal PATH.
    #[test]
    fn the_default_binary_path_is_absolute() {
        let p = default_binary_path();
        assert!(p.starts_with('/'), "{p}");
    }
}
