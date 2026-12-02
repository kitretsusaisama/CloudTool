// The certbot command line.
//
// certbot's interface is a long list of flags, and getting them
// subtly wrong is how an operator ends up with a certificate for the
// wrong domain, or a renewal that silently stops working. So the
// argument list is built by a **pure function** and unit-tested:
// `issue_args` never touches the filesystem or the network, and the
// tests assert on the exact argv.
//
// The invocation is always non-interactive. A certbot run that
// prompts has no one to answer it — it would hang a script, or worse,
// be killed mid-issuance with a half-written renewal config.

use std::path::{Path, PathBuf};

use chrono::{NaiveDate, Utc};

/// The service a certificate is issued for.
///
/// The service decides two things: where the certificate is
/// *installed* (so the server loads it) and which deploy hook runs
/// after issuance (so the server picks it up without a restart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertService {
    /// The system nginx.
    Nginx,
    /// The phpMyAdmin vhost.
    PhpMyAdmin,
    /// Caddy, the app-fleet proxy.
    Caddy,
}

impl CertService {
    /// The value the CLI accepts.
    pub fn as_str(self) -> &'static str {
        match self {
            CertService::Nginx => "nginx",
            CertService::PhpMyAdmin => "phpmyadmin",
            CertService::Caddy => "caddy",
        }
    }

    /// Parse the CLI value.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "nginx" => Some(CertService::Nginx),
            "phpmyadmin" | "pma" => Some(CertService::PhpMyAdmin),
            "caddy" => Some(CertService::Caddy),
            _ => None,
        }
    }

    /// The systemd unit to reload after the certificate is issued.
    ///
    /// Caddy reads its certificates at request time, so it needs no
    /// reload; nginx reads them at startup, so it does.
    pub fn reload_unit(self) -> Option<&'static str> {
        match self {
            CertService::Nginx | CertService::PhpMyAdmin => Some("nginx"),
            CertService::Caddy => None,
        }
    }

    /// The deploy hook certbot runs after a successful issuance.
    pub fn deploy_hook(self) -> Option<String> {
        self.reload_unit()
            .map(|unit| format!("systemctl reload {unit}"))
    }
}

/// How the ACME challenge is proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Challenge {
    /// HTTP-01: certbot writes a token into a webroot that the
    /// server serves at `/.well-known/acme-challenge/`.
    Http01 {
        /// The directory certbot writes the challenge files into.
        webroot: PathBuf,
    },
    /// DNS-01: a DNS provider plugin creates a TXT record. Needed
    /// for wildcard certificates, which HTTP-01 cannot issue.
    Dns01 {
        /// The provider plugin to use.
        provider: DnsProvider,
        /// The credentials file for the plugin.
        credentials: PathBuf,
    },
}

/// The DNS-01 providers the certbot plugins support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsProvider {
    /// certbot's `--dns-cloudflare` plugin.
    Cloudflare,
    /// certbot's `--dns-route53` plugin.
    Route53,
}

impl DnsProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            DnsProvider::Cloudflare => "cloudflare",
            DnsProvider::Route53 => "route53",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cloudflare" => Some(DnsProvider::Cloudflare),
            "route53" | "aws" => Some(DnsProvider::Route53),
            _ => None,
        }
    }

    /// The certbot plugin flag for this provider.
    pub fn plugin_flag(self) -> &'static str {
        match self {
            DnsProvider::Cloudflare => "--dns-cloudflare",
            DnsProvider::Route53 => "--dns-route53",
        }
    }

    /// The certbot flag that points the plugin at its credentials
    /// file.
    pub fn credentials_flag(self) -> &'static str {
        match self {
            DnsProvider::Cloudflare => "--dns-cloudflare-credentials",
            DnsProvider::Route53 => "--dns-route53-credentials",
        }
    }
}

/// A request to issue a certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRequest {
    /// The domain the certificate is for.
    pub domain: String,
    /// Extra domains to put in the same certificate (a SAN list).
    pub extra_domains: Vec<String>,
    /// The service the certificate is installed into.
    pub service: CertService,
    /// How the challenge is proved.
    pub challenge: Challenge,
    /// Use the Let's Encrypt **staging** environment.
    ///
    /// Staging issues untrusted certificates but has no rate limits,
    /// so an operator can rehearse an issuance without burning the
    /// production quota. This is the spec's mitigation for
    /// "certbot rate-limits the design-partner domain".
    pub staging: bool,
    /// The ACME account email, for expiry notices.
    pub email: Option<String>,
    /// The certbot name for the certificate. Stable, so a renewal
    /// finds the existing lineage instead of creating a second one.
    pub cert_name: String,
}

impl IssueRequest {
    /// A request with the usual defaults: HTTP-01 against the
    /// standard webroot, production environment.
    pub fn new(domain: impl Into<String>, service: CertService) -> Self {
        let domain = domain.into();
        Self {
            cert_name: default_cert_name(&domain),
            domain,
            extra_domains: Vec::new(),
            service,
            challenge: Challenge::Http01 {
                webroot: std::path::PathBuf::from(crate::webroot::DEFAULT_WEBROOT),
            },
            staging: false,
            email: None,
        }
    }

    /// The certbot argument list.
    ///
    /// Every invocation is `certonly` and non-interactive: a run that
    /// prompts has nobody to answer it.
    pub fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = vec!["certonly".to_string()];

        match &self.challenge {
            Challenge::Http01 { webroot } => {
                args.push("--webroot".to_string());
                args.push(crate::paths::posix(webroot));
            }
            Challenge::Dns01 {
                provider,
                credentials,
            } => {
                args.push(provider.plugin_flag().to_string());
                args.push(provider.credentials_flag().to_string());
                args.push(crate::paths::posix(credentials));
            }
        }

        args.push("--non-interactive".to_string());
        args.push("--agree-tos".to_string());
        // Re-running an issuance must not replace a working
        // certificate: the operator re-runs this when something is
        // wrong, and an unnecessary replacement costs a rate-limit
        // slot.
        args.push("--keep-until-expiring".to_string());
        args.push("--cert-name".to_string());
        args.push(self.cert_name.clone());

        if let Some(email) = &self.email {
            args.push("--email".to_string());
            args.push(email.clone());
        }

        if self.staging {
            args.push("--staging".to_string());
        }

        args.push("-d".to_string());
        args.push(self.domain.clone());
        for extra in &self.extra_domains {
            args.push("-d".to_string());
            args.push(extra.clone());
        }

        if let Some(hook) = self.service.deploy_hook() {
            args.push("--deploy-hook".to_string());
            args.push(hook);
        }

        args
    }
}

/// The certbot name for a domain.
///
/// certbot's default name is the first domain, which is fine — but
/// an explicit name keeps the lineage stable if the domain list
/// changes order.
pub fn default_cert_name(domain: &str) -> String {
    domain
        .trim()
        .trim_start_matches("*.")
        .replace(['*', '/'], "_")
}

/// The certificate paths certbot writes for a certificate name.
pub fn live_paths(cert_name: &str) -> CertPaths {
    CertPaths {
        base: PathBuf::from("/etc/letsencrypt/live").join(cert_name),
    }
}

/// Where a certificate's files live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertPaths {
    /// The `/etc/letsencrypt/live/<name>` directory.
    pub base: PathBuf,
}

impl CertPaths {
    /// The full chain (the certificate plus the intermediates).
    pub fn fullchain(&self) -> PathBuf {
        self.base.join("fullchain.pem")
    }
    /// The private key.
    pub fn privkey(&self) -> PathBuf {
        self.base.join("privkey.pem")
    }
}

/// The arguments for `certbot renew`.
///
/// `domain` limits the renewal to one certificate; `None` renews
/// everything certbot knows about. `dry_run` asks certbot to test
/// the renewal without actually renewing — the spec's acceptance
/// criterion ("dry-run renewal shows 0 failures for all certs issued
/// by Sovereign").
pub fn renew_args(domain: Option<&str>, dry_run: bool) -> Vec<String> {
    let mut args = vec!["renew".to_string()];
    if let Some(domain) = domain {
        args.push("--cert-name".to_string());
        args.push(default_cert_name(domain));
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

/// Errors from a certbot invocation.
#[derive(Debug, thiserror::Error)]
pub enum LeError {
    /// certbot could not be started.
    #[error("cannot run certbot ({0}); install the certbot client to issue certificates")]
    Spawn(String),
    /// certbot ran and failed.
    #[error("certbot failed: {0}")]
    Failed(String),
    /// The domain is not usable.
    #[error("invalid domain: {0}")]
    InvalidDomain(String),
    /// The provider is not known.
    #[error("unknown DNS provider: {0} (known: cloudflare, route53)")]
    UnknownProvider(String),
    /// The provider's token is not usable.
    #[error("invalid DNS provider token: {0}")]
    InvalidToken(String),
    /// A file could not be written.
    #[error("cannot write {path}: {message}")]
    Write {
        /// The path that could not be written.
        path: String,
        /// Why.
        message: String,
    },
}

/// Validate a domain before it reaches certbot.
///
/// A domain that starts with `-` would be read by certbot as an
/// option — `--staging` issued for a domain called
/// `--non-interactive` would be a very bad afternoon. The check is
/// here so the same rule applies to every entry point.
pub fn validate_domain(domain: &str) -> Result<(), LeError> {
    let d = domain.trim();
    if d.is_empty() {
        return Err(LeError::InvalidDomain("the domain is empty".into()));
    }
    if d.starts_with('-') {
        return Err(LeError::InvalidDomain(format!(
            "`{d}` may not start with `-` (it would be read as an option)"
        )));
    }
    if !d.contains('.') {
        return Err(LeError::InvalidDomain(format!(
            "`{d}` does not look like a domain"
        )));
    }
    if d.contains('/') || d.contains(' ') {
        return Err(LeError::InvalidDomain(format!("`{d}` is not a domain")));
    }
    Ok(())
}

/// Run certbot with the given arguments.
///
/// Returns the combined output on success. On failure the tail of
/// stderr is returned — certbot's errors are the useful part, and
/// the last few lines carry the reason.
pub async fn run_certbot(args: &[String]) -> Result<String, LeError> {
    let output = tokio::process::Command::new("certbot")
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
    let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    let detail = if tail.is_empty() {
        stdout.trim().to_string()
    } else {
        tail.join("\n")
    };
    Err(LeError::Failed(detail))
}

/// Issue a certificate.
pub async fn issue(req: &IssueRequest) -> Result<CertPaths, LeError> {
    validate_domain(&req.domain)?;
    for extra in &req.extra_domains {
        validate_domain(extra)?;
    }
    let args = req.args();
    tracing::info!(domain = %req.domain, service = %req.service.as_str(), staging = req.staging, "issuing a certificate");
    run_certbot(&args).await?;
    Ok(live_paths(&req.cert_name))
}

/// Renew one certificate, or every certificate certbot knows about.
pub async fn renew(domain: Option<&str>, dry_run: bool) -> Result<String, LeError> {
    let args = renew_args(domain, dry_run);
    tracing::info!(domain = ?domain, dry_run, "renewing certificates");
    run_certbot(&args).await
}

/// The arguments for `certbot certificates`.
pub fn list_args() -> Vec<String> {
    vec!["certificates".to_string()]
}

/// List the certificates certbot manages, with their expiry dates.
///
/// certbot owns the lineages, so certbot is the authority on what
/// exists and when it expires. The output is its own, verbatim — an
/// operator reading it recognises it from every other certbot
/// invocation they have ever made.
pub async fn list_certificates() -> Result<String, LeError> {
    run_certbot(&list_args()).await
}

/// A certificate's name and how long it has left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateValidity {
    /// The certbot lineage name (usually the domain).
    pub name: String,
    /// The expiry date, when it could be read.
    pub expires_on: Option<NaiveDate>,
    /// The days until expiry. `None` when the date could not be
    /// read.
    pub days_remaining: Option<i64>,
}

impl CertificateValidity {
    /// A one-line summary for a report.
    pub fn summary(&self) -> String {
        match (self.expires_on, self.days_remaining) {
            (Some(date), Some(days)) => format!("{date} ({days} days)"),
            (Some(date), None) => format!("{date}"),
            (None, _) => "expiry unknown".to_string(),
        }
    }
}

/// The validity of every certificate in a certbot `live` directory.
///
/// The expiry is read from the **certificate itself** with
/// `openssl x509 -enddate`, not from a file Sovereign wrote — so the
/// answer is the certificate's, not a claim about it.
///
/// A directory that does not exist, or holds no certificate, is not
/// an error: "no certificates" is a fact, not a failure.
pub async fn certificate_validity(live_dir: &Path) -> Result<Vec<CertificateValidity>, LeError> {
    let Ok(mut entries) = tokio::fs::read_dir(live_dir).await else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let cert = entry.path().join("fullchain.pem");
        if !cert.exists() {
            continue;
        }
        let expires_on = read_not_after(&cert).await;
        let days_remaining = expires_on.map(|d| (d - Utc::now().date_naive()).num_days());
        out.push(CertificateValidity {
            name,
            expires_on,
            days_remaining,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// A DNS-01 credentials file a certbot renewal depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsCredentialReference {
    /// The certbot lineage name.
    pub name: String,
    /// The provider plugin (e.g. `cloudflare`).
    pub provider: String,
    /// The credentials file the renewal configuration names.
    pub path: PathBuf,
    /// Whether that file is still there.
    ///
    /// This is the failure the runbook describes: "the cert silently
    /// expired because the DNS-01 token rotated 3 weeks ago and
    /// nobody noticed". The renewal configuration still names a
    /// credentials file that has since been deleted.
    pub exists: bool,
}

/// The DNS-01 credentials the certbot renewals depend on.
///
/// Only renewals that **name** a credentials file are reported. A
/// renewal that uses ambient credentials (an AWS profile, say) has
/// no file to check, and guessing one would produce a false alarm.
pub async fn renewal_dns_credentials(
    renewal_dir: &Path,
) -> Result<Vec<DnsCredentialReference>, LeError> {
    let Ok(mut entries) = tokio::fs::read_dir(renewal_dir).await else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !file_name.ends_with(".conf") {
            continue;
        }
        let Ok(body) = tokio::fs::read_to_string(entry.path()).await else {
            continue;
        };
        let Some((provider, path)) = parse_renewal_config(&body) else {
            continue;
        };
        let Some(path) = path else {
            // The renewal uses a DNS plugin but names no credentials
            // file; there is nothing to check.
            continue;
        };
        let exists = path.exists();
        out.push(DnsCredentialReference {
            name: file_name.trim_end_matches(".conf").to_string(),
            provider,
            path,
            exists,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Parse a certbot renewal configuration.
///
/// Returns the DNS-01 provider and the credentials file it names, if
/// the renewal uses a DNS plugin at all.
///
/// The parsing is a pure function so it can be tested against real
/// certbot configurations without a certbot.
pub fn parse_renewal_config(body: &str) -> Option<(String, Option<PathBuf>)> {
    let mut provider: Option<String> = None;
    for line in body.lines() {
        let line = line.trim();
        let Some(value) = line.strip_prefix("authenticator") else {
            continue;
        };
        let Some(value) = value.trim_start().strip_prefix('=') else {
            continue;
        };
        if let Some(p) = value.trim().strip_prefix("dns-") {
            provider = Some(p.trim().to_ascii_lowercase());
        }
    }
    let provider = provider?;

    let mut credentials: Option<PathBuf> = None;
    for line in body.lines() {
        let line = line.trim();
        for prefix in [
            format!("{provider}_credentials"),
            format!("dns_{provider}_credentials"),
        ] {
            let Some(rest) = line.strip_prefix(&prefix) else {
                continue;
            };
            let Some(value) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            credentials = Some(PathBuf::from(value.trim()));
        }
    }
    Some((provider, credentials))
}

/// Read a certificate's expiry date.
async fn read_not_after(cert: &Path) -> Option<NaiveDate> {
    let output = tokio::process::Command::new("openssl")
        .args(["x509", "-enddate", "-noout", "-in"])
        .arg(cert)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().find(|l| l.starts_with("notAfter="))?;
    parse_openssl_date(line.trim_start_matches("notAfter="))
}

/// Parse the date `openssl x509 -enddate` prints.
///
/// The format is `Aug 21 12:00:00 2026 GMT`. The time and the
/// timezone are dropped: a certificate that expires at 00:01 on the
/// 21st is still a certificate that expires on the 21st.
fn parse_openssl_date(value: &str) -> Option<NaiveDate> {
    let mut parts = value.split_whitespace();
    let month = parts.next()?;
    let day = parts.next()?;
    let _time = parts.next()?;
    let year = parts.next()?;
    NaiveDate::parse_from_str(&format!("{month} {day} {year}"), "%b %d %Y").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_issue_args_are_certonly_and_non_interactive() {
        let req = IssueRequest::new("example.com", CertService::Nginx);
        let args = req.args();
        assert_eq!(args[0], "certonly");
        assert!(args.contains(&"--non-interactive".to_string()));
        assert!(args.contains(&"--agree-tos".to_string()));
    }

    /// The domain must be on the command line, once per domain.
    #[test]
    fn every_domain_is_passed_with_d() {
        let mut req = IssueRequest::new("example.com", CertService::Nginx);
        req.extra_domains = vec!["www.example.com".into()];
        let args = req.args();
        let domains: Vec<&String> = args
            .iter()
            .enumerate()
            .filter(|(i, _)| args.get(i.wrapping_sub(1)).map(String::as_str) == Some("-d"))
            .map(|(_, s)| s)
            .collect();
        assert_eq!(domains, vec!["example.com", "www.example.com"]);
    }

    /// A re-issuance must not replace a working certificate: that
    /// costs a rate-limit slot for nothing.
    #[test]
    fn the_issue_args_keep_working_certificates() {
        let req = IssueRequest::new("example.com", CertService::Nginx);
        assert!(req.args().contains(&"--keep-until-expiring".to_string()));
    }

    /// Staging is the operator's rehearsal path: untrusted certs, no
    /// rate limits.
    #[test]
    fn staging_is_opt_in() {
        let mut req = IssueRequest::new("example.com", CertService::Nginx);
        assert!(!req.args().contains(&"--staging".to_string()));
        req.staging = true;
        assert!(req.args().contains(&"--staging".to_string()));
    }

    /// HTTP-01 points certbot at the webroot the server serves.
    #[test]
    fn http01_passes_the_webroot() {
        let req = IssueRequest::new("example.com", CertService::Nginx);
        let args = req.args();
        let i = args
            .iter()
            .position(|a| a == "--webroot")
            .expect("--webroot");
        assert!(args[i + 1].contains("acme-webroot"), "{args:?}");
    }

    /// DNS-01 selects the plugin and points it at its credentials.
    #[test]
    fn dns01_selects_the_provider_plugin() {
        let mut req = IssueRequest::new("example.com", CertService::Nginx);
        req.challenge = Challenge::Dns01 {
            provider: DnsProvider::Cloudflare,
            credentials: PathBuf::from("/etc/sovereign/le/cloudflare.ini"),
        };
        let args = req.args();
        assert!(args.contains(&"--dns-cloudflare".to_string()));
        let i = args
            .iter()
            .position(|a| a == "--dns-cloudflare-credentials")
            .expect("credentials flag");
        assert!(args[i + 1].ends_with("cloudflare.ini"), "{args:?}");
    }

    /// nginx reads its certificates at startup, so it needs a reload
    /// hook; Caddy does not.
    #[test]
    fn the_deploy_hook_reloads_nginx_but_not_caddy() {
        assert_eq!(
            CertService::Nginx.deploy_hook(),
            Some("systemctl reload nginx".to_string())
        );
        assert_eq!(
            CertService::PhpMyAdmin.deploy_hook(),
            Some("systemctl reload nginx".into())
        );
        assert_eq!(CertService::Caddy.deploy_hook(), None);
    }

    /// The renew arguments can target one certificate or all of them,
    /// and can rehearse without renewing.
    #[test]
    fn the_renew_args_target_and_dry_run() {
        assert_eq!(renew_args(None, false), vec!["renew"]);
        assert_eq!(
            renew_args(Some("example.com"), false),
            vec!["renew", "--cert-name", "example.com"]
        );
        assert_eq!(renew_args(None, true), vec!["renew", "--dry-run"]);
    }

    /// The listing command is certbot's own.
    #[test]
    fn the_list_args_are_the_certbot_listing() {
        assert_eq!(list_args(), vec!["certificates"]);
    }

    /// A host with no certificates is not an error — it is a host
    /// that has not issued any yet.
    #[tokio::test]
    async fn a_host_with_no_certificates_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let certs = certificate_validity(dir.path())
            .await
            .expect("must not fail");
        assert!(certs.is_empty(), "an empty directory holds no certificates");
    }

    /// A directory that does not exist at all is the same: "no
    /// certificates" is a fact, not a failure.
    #[tokio::test]
    async fn a_missing_directory_is_not_an_error() {
        let certs = certificate_validity(Path::new("/nonexistent/letsencrypt/live"))
            .await
            .expect("must not fail");
        assert!(certs.is_empty());
    }

    /// The date `openssl x509 -enddate` prints must be parsed.
    #[test]
    fn the_openssl_date_is_parsed() {
        let d = parse_openssl_date("Aug 21 12:00:00 2026 GMT").expect("parsed");
        assert_eq!(d.to_string(), "2026-08-21");
    }

    /// A single-digit day is space-padded by openssl.
    #[test]
    fn a_space_padded_day_is_parsed() {
        let d = parse_openssl_date("Sep  1 00:00:00 2026 GMT").expect("parsed");
        assert_eq!(d.to_string(), "2026-09-01");
    }

    /// A renewal configuration that uses a DNS plugin must yield the
    /// provider and the credentials file it names.
    #[test]
    fn a_dns_renewal_config_is_parsed() {
        let body = "\
[renewalparams]\n\
authenticator = dns-cloudflare\n\
account = 0123456789abcdef\n\
dns_cloudflare_credentials = /etc/sovereign/le/cloudflare.ini\n";
        let (provider, path) = parse_renewal_config(body).expect("a DNS renewal");
        assert_eq!(provider, "cloudflare");
        assert_eq!(
            path,
            Some(PathBuf::from("/etc/sovereign/le/cloudflare.ini"))
        );
    }

    /// A renewal that uses the webroot plugin is not a DNS renewal.
    #[test]
    fn a_webroot_renewal_config_is_not_a_dns_renewal() {
        let body = "\
[renewalparams]\n\
authenticator = webroot\n\
account = 0123456789abcdef\n";
        assert!(parse_renewal_config(body).is_none());
    }

    /// A DNS renewal that names no credentials file has no file to
    /// check — reporting one would be a false alarm.
    #[test]
    fn a_dns_renewal_without_a_credentials_file_yields_no_path() {
        let body = "\
[renewalparams]\n\
authenticator = dns-route53\n";
        let (provider, path) = parse_renewal_config(body).expect("a DNS renewal");
        assert_eq!(provider, "route53");
        assert_eq!(path, None);
    }

    /// A domain that starts with `-` would be read as an option.
    #[test]
    fn a_domain_that_looks_like_an_option_is_rejected() {
        let err = validate_domain("--non-interactive").expect_err("must be rejected");
        assert!(err.to_string().contains("option"), "{err}");
    }

    #[test]
    fn a_domain_must_look_like_a_domain() {
        assert!(validate_domain("example.com").is_ok());
        assert!(validate_domain("*.example.com").is_ok());
        assert!(validate_domain("localhost").is_err());
        assert!(validate_domain("").is_err());
        assert!(validate_domain("ex ample.com").is_err());
    }

    /// The cert name is the lineage key: it must be stable and free
    /// of characters that would be awkward in a path.
    #[test]
    fn the_cert_name_is_stable() {
        assert_eq!(default_cert_name("example.com"), "example.com");
        assert_eq!(default_cert_name("*.example.com"), "example.com");
        assert_eq!(
            default_cert_name("example.com"),
            default_cert_name("example.com")
        );
    }

    #[test]
    fn the_service_names_parse() {
        assert_eq!(CertService::parse("nginx"), Some(CertService::Nginx));
        assert_eq!(CertService::parse("pma"), Some(CertService::PhpMyAdmin));
        assert_eq!(CertService::parse("Caddy"), Some(CertService::Caddy));
        assert_eq!(CertService::parse("postgres"), None);
    }

    #[test]
    fn the_dns_provider_names_parse() {
        assert_eq!(
            DnsProvider::parse("cloudflare"),
            Some(DnsProvider::Cloudflare)
        );
        assert_eq!(DnsProvider::parse("route53"), Some(DnsProvider::Route53));
        assert_eq!(DnsProvider::parse("aws"), Some(DnsProvider::Route53));
        assert_eq!(DnsProvider::parse("dnsmadeeasy"), None);
    }
}
