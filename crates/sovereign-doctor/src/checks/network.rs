// The `network` checks: the TLS the system servers serve.
//
// Caddy handles the **app fleet's** TLS, and renews it itself. These
// checks are about the *system* servers — the operator's own nginx
// vhosts and the phpMyAdmin vhost — whose certificates Sovereign
// issued with Let's Encrypt.
//
// The three checks are one story, in the order it fails:
//
//   1. `le_renewal_timer` — is the renewal **scheduled**?
//   2. `le_certificates_valid` — are the certificates **valid**?
//   3. `le_dns_credentials` — can the renewal actually **run**?
//
// A certificate that is about to expire is a Sev1 page. The runbook
// says so, and this is the check that makes it true: before this
// group existed, `sovereign doctor` — the on-call's first command —
// said nothing at all about certificates.
//
// Each check separates the *gathering* (which touches the host) from
// the *verdict* (which is a pure function of the facts). That is what
// makes the thresholds testable.

use async_trait::async_trait;

use crate::check::{Check, CheckCategory, CheckContext, CheckResult};
use sovereign_le::certbot::{CertificateValidity, DnsCredentialReference};

/// The number of days before expiry that makes a certificate a
/// **failure**.
///
/// Seven days is the margin that leaves time for a renewal to fail
/// and be retried before the certificate dies.
pub const CERT_FAIL_DAYS: i64 = 7;

/// The number of days before expiry that makes a certificate a
/// **warning**.
///
/// The runbook's CertExpiring alert fires at 14 days. Twenty-one
/// days warns a week before that, so the operator has a working week
/// rather than a working weekend.
pub const CERT_WARN_DAYS: i64 = 21;

/// `le_renewal_timer` — the renewal timer is installed and enabled.
///
/// Without the timer, nothing renews anything. The certificate looks
/// fine right up until the day it does not.
pub struct LeRenewalTimerCheck;

#[async_trait]
impl Check for LeRenewalTimerCheck {
    fn name(&self) -> &'static str {
        "le_renewal_timer"
    }
    fn category(&self) -> CheckCategory {
        CheckCategory::Network
    }
    async fn run(&self, ctx: &CheckContext) -> CheckResult {
        if !ctx.le_enabled {
            return CheckResult::skip(
                "the Let's Encrypt renewal timer is a systemd unit; this host is not Linux",
            );
        }
        match sovereign_le::install::renewal_timer_status_at(&ctx.le_timer_unit).await {
            Ok((installed, enabled)) => renewal_timer_verdict(installed, enabled),
            Err(e) => CheckResult::skip(format!("could not read the renewal timer status: {e}")),
        }
    }
}

/// The verdict for the renewal timer, given whether it is installed
/// and whether it is enabled.
///
/// A pure function so every combination can be asserted on without a
/// systemd.
pub fn renewal_timer_verdict(installed: bool, enabled: bool) -> CheckResult {
    let unit = format!("{}.timer", sovereign_le::RENEW_TIMER_NAME);
    match (installed, enabled) {
        (true, true) => CheckResult::pass(format!("{unit} is installed and enabled")),
        (true, false) => CheckResult::warn(format!(
            "{unit} is installed but not enabled; nothing will renew the certificates"
        ))
        .with_suggestion(format!("enable it: `systemctl enable --now {unit}`")),
        (false, _) => CheckResult::fail(format!(
            "{unit} is not installed; no certificate will ever be renewed"
        ))
        .with_suggestion(
            "issue or renew a certificate to register the timer: \
             `sovereign service le issue --domain <host>`",
        ),
    }
}

/// `le_certificates_valid` — the issued certificates are not about to
/// expire.
pub struct LeCertificatesValidCheck;

#[async_trait]
impl Check for LeCertificatesValidCheck {
    fn name(&self) -> &'static str {
        "le_certificates_valid"
    }
    fn category(&self) -> CheckCategory {
        CheckCategory::Network
    }
    async fn run(&self, ctx: &CheckContext) -> CheckResult {
        if !ctx.le_enabled {
            return CheckResult::skip(
                "the Let's Encrypt certificates are a Linux host concern; this host is not Linux",
            );
        }
        match sovereign_le::certbot::certificate_validity(&ctx.letsencrypt_live_dir).await {
            Ok(certs) => certificates_verdict(&certs),
            Err(e) => CheckResult::skip(format!("could not read the certificates: {e}")),
        }
    }
}

/// The verdict for the certificates, given their validity.
///
/// A pure function so the thresholds can be asserted on without a
/// certificate.
pub fn certificates_verdict(certs: &[CertificateValidity]) -> CheckResult {
    if certs.is_empty() {
        return CheckResult::skip("this host has no Let's Encrypt certificates");
    }

    let mut failing: Vec<&CertificateValidity> = Vec::new();
    let mut warning: Vec<&CertificateValidity> = Vec::new();
    let mut unknown: Vec<&CertificateValidity> = Vec::new();
    for cert in certs {
        match cert.days_remaining {
            Some(days) if days < CERT_FAIL_DAYS => failing.push(cert),
            Some(days) if days < CERT_WARN_DAYS => warning.push(cert),
            Some(_) => {}
            None => unknown.push(cert),
        }
    }

    // The worst certificate is the one that decides the verdict: a
    // host with one expiring certificate and nine healthy ones is not
    // healthy.
    let worst = failing
        .iter()
        .chain(warning.iter())
        .chain(unknown.iter())
        .min_by_key(|c| c.days_remaining.unwrap_or(i64::MAX))
        .copied();

    let Some(worst) = worst else {
        let names: Vec<&str> = certs.iter().map(|c| c.name.as_str()).collect();
        return CheckResult::pass(format!(
            "{} certificate(s) valid: {}",
            certs.len(),
            names.join(", ")
        ));
    };

    let detail = format!("{} ({})", worst.name, worst.summary());

    if !failing.is_empty() {
        let names: Vec<&str> = failing.iter().map(|c| c.name.as_str()).collect();
        return CheckResult::fail(format!(
            "{} certificate(s) expire within {CERT_FAIL_DAYS} days: {} (the worst is {detail})",
            failing.len(),
            names.join(", ")
        ))
        .with_suggestion(format!(
            "renew it now: `sovereign service le renew --domain {}`",
            worst.name
        ));
    }

    if !warning.is_empty() {
        let names: Vec<&str> = warning.iter().map(|c| c.name.as_str()).collect();
        return CheckResult::warn(format!(
            "{} certificate(s) expire within {CERT_WARN_DAYS} days: {}",
            warning.len(),
            names.join(", ")
        ))
        .with_suggestion(format!(
            "renew it before it becomes an outage: `sovereign service le renew --domain {}`",
            worst.name
        ));
    }

    // Every expiry could not be read. That is not a pass: an
    // unreadable expiry is an unknown expiry.
    CheckResult::warn(format!(
        "could not read the expiry of {} certificate(s): {}",
        unknown.len(),
        unknown
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// `le_dns_credentials` — the DNS-01 credentials the renewals depend
/// on are still there.
///
/// This is the failure the runbook names: "the cert silently expired
/// because the DNS-01 token rotated 3 weeks ago and nobody noticed".
/// The renewal configuration still points at a credentials file that
/// has since been deleted — and nothing says so until the renewal
/// fails, 80 days later.
pub struct LeDnsCredentialsCheck;

#[async_trait]
impl Check for LeDnsCredentialsCheck {
    fn name(&self) -> &'static str {
        "le_dns_credentials"
    }
    fn category(&self) -> CheckCategory {
        CheckCategory::Network
    }
    async fn run(&self, ctx: &CheckContext) -> CheckResult {
        if !ctx.le_enabled {
            return CheckResult::skip(
                "the certbot renewal configurations are a Linux host concern; this host is not Linux",
            );
        }
        match sovereign_le::certbot::renewal_dns_credentials(&ctx.letsencrypt_renewal_dir).await {
            Ok(refs) => dns_credentials_verdict(&refs),
            Err(e) => CheckResult::skip(format!(
                "could not read the certbot renewal configurations: {e}"
            )),
        }
    }
}

/// The verdict for the DNS-01 credentials, given the references the
/// renewals make.
pub fn dns_credentials_verdict(refs: &[DnsCredentialReference]) -> CheckResult {
    if refs.is_empty() {
        return CheckResult::pass("no certificate renewal depends on a DNS-01 credentials file");
    }
    let missing: Vec<&DnsCredentialReference> = refs.iter().filter(|r| !r.exists).collect();
    if missing.is_empty() {
        return CheckResult::pass(format!("{} DNS-01 credentials file(s) present", refs.len()));
    }
    let detail = missing
        .iter()
        .map(|r| format!("{} ({})", r.name, r.path.display()))
        .collect::<Vec<_>>()
        .join(", ");
    CheckResult::fail(format!(
        "{} DNS-01 credentials file(s) are missing: {detail}; the renewal will fail",
        missing.len()
    ))
    .with_suggestion(
        "re-add the provider token: `sovereign service le dns set --provider <provider> --token <t>`",
    )
}

pub fn basic_checks() -> Vec<Box<dyn Check>> {
    vec![
        Box::new(LeRenewalTimerCheck),
        Box::new(LeCertificatesValidCheck),
        Box::new(LeDnsCredentialsCheck),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use std::path::PathBuf;

    fn cert(name: &str, days: Option<i64>) -> CertificateValidity {
        let expires_on =
            days.map(|d| NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Duration::days(d));
        CertificateValidity {
            name: name.to_string(),
            expires_on,
            days_remaining: days,
        }
    }

    fn reference(name: &str, exists: bool) -> DnsCredentialReference {
        DnsCredentialReference {
            name: name.to_string(),
            provider: "cloudflare".to_string(),
            path: PathBuf::from("/etc/sovereign/le/cloudflare.ini"),
            exists,
        }
    }

    /// A healthy certificate is a pass.
    #[test]
    fn a_healthy_certificate_passes() {
        let r = certificates_verdict(&[cert("example.com", Some(60))]);
        assert_eq!(r.status, crate::check::CheckStatus::Pass);
    }

    /// A certificate that expires inside the warning window is a
    /// warning — and the message names it.
    #[test]
    fn an_expiring_certificate_warns() {
        let r = certificates_verdict(&[cert("example.com", Some(14))]);
        assert_eq!(r.status, crate::check::CheckStatus::Warn);
        assert!(r.message.contains("example.com"), "{}", r.message);
    }

    /// A certificate inside the failure window is a failure.
    #[test]
    fn a_certificate_about_to_expire_fails() {
        let r = certificates_verdict(&[cert("example.com", Some(3))]);
        assert_eq!(r.status, crate::check::CheckStatus::Fail);
        assert!(r.message.contains("example.com"), "{}", r.message);
    }

    /// The **worst** certificate decides. A host with one expiring
    /// certificate and nine healthy ones is not healthy — that is the
    /// whole point of the check.
    #[test]
    fn the_worst_certificate_decides_the_verdict() {
        let certs = vec![
            cert("healthy.example.com", Some(80)),
            cert("dying.example.com", Some(2)),
            cert("fine.example.com", Some(45)),
        ];
        let r = certificates_verdict(&certs);
        assert_eq!(r.status, crate::check::CheckStatus::Fail);
        assert!(r.message.contains("dying.example.com"), "{}", r.message);
    }

    /// A host with no certificates is a skip, not a pass and not a
    /// failure: there is nothing to be wrong about.
    #[test]
    fn no_certificates_is_a_skip() {
        let r = certificates_verdict(&[]);
        assert_eq!(r.status, crate::check::CheckStatus::Skip);
    }

    /// An expiry that cannot be read is an *unknown* expiry, and an
    /// unknown expiry is not a pass.
    #[test]
    fn an_unreadable_expiry_is_not_a_pass() {
        let r = certificates_verdict(&[cert("example.com", None)]);
        assert_eq!(r.status, crate::check::CheckStatus::Warn);
    }

    /// The timer must be both installed and enabled.
    #[test]
    fn the_timer_verdict_covers_every_combination() {
        assert_eq!(
            renewal_timer_verdict(true, true).status,
            crate::check::CheckStatus::Pass
        );
        assert_eq!(
            renewal_timer_verdict(true, false).status,
            crate::check::CheckStatus::Warn
        );
        assert_eq!(
            renewal_timer_verdict(false, false).status,
            crate::check::CheckStatus::Fail
        );
        assert_eq!(
            renewal_timer_verdict(false, true).status,
            crate::check::CheckStatus::Fail
        );
    }

    /// A missing timer is a failure with a fix suggestion: nothing
    /// will ever renew the certificates.
    #[test]
    fn a_missing_timer_says_what_to_do() {
        let r = renewal_timer_verdict(false, false);
        let suggestion = r.suggestion.expect("a suggestion");
        assert!(suggestion.contains("sovereign service le"), "{suggestion}");
    }

    /// A DNS-01 credentials file that has gone is a failure — this is
    /// the exact scenario the runbook describes.
    #[test]
    fn a_missing_dns_credentials_file_fails() {
        let r = dns_credentials_verdict(&[reference("example.com", false)]);
        assert_eq!(r.status, crate::check::CheckStatus::Fail);
        assert!(r.message.contains("cloudflare.ini"), "{}", r.message);
    }

    /// Every credentials file present is a pass.
    #[test]
    fn present_dns_credentials_pass() {
        let r = dns_credentials_verdict(&[reference("example.com", true)]);
        assert_eq!(r.status, crate::check::CheckStatus::Pass);
    }

    /// No DNS-01 renewals at all is a pass: there is nothing to
    /// break.
    #[test]
    fn no_dns_renewals_passes() {
        let r = dns_credentials_verdict(&[]);
        assert_eq!(r.status, crate::check::CheckStatus::Pass);
    }

    #[test]
    fn basic_checks_returns_three() {
        assert_eq!(basic_checks().len(), 3);
    }

    /// A context pointed at a fixture, with the Let's Encrypt checks
    /// enabled.
    fn fixture_ctx(dir: &std::path::Path) -> CheckContext {
        let mut ctx = CheckContext::for_tests(dir.to_path_buf(), dir.join("sovereign"));
        ctx.le_enabled = true;
        ctx.letsencrypt_live_dir = dir.join("live");
        ctx.letsencrypt_renewal_dir = dir.join("renewal");
        ctx.le_timer_unit = dir.join("sovereign-le-renew.timer");
        ctx
    }

    /// A host with the timer unit on disk and systemd saying it is
    /// enabled is healthy.
    ///
    /// The "enabled" half comes from `systemctl`, which the test host
    /// does not have — so the assertion is on the *installed* half,
    /// which is the filesystem half and the one a missing unit would
    /// break.
    #[tokio::test]
    async fn an_installed_timer_is_not_a_missing_timer() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("sovereign-le-renew.timer"), "[Timer]\n").expect("write");
        let ctx = fixture_ctx(dir.path());
        let result = LeRenewalTimerCheck.run(&ctx).await;
        assert_ne!(
            result.status,
            crate::check::CheckStatus::Fail,
            "an installed timer unit must not be reported as missing: {}",
            result.message
        );
    }

    /// A host with no timer unit fails: nothing will ever renew the
    /// certificates.
    #[tokio::test]
    async fn a_missing_timer_unit_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = fixture_ctx(dir.path());
        let result = LeRenewalTimerCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Fail);
    }

    /// A renewal that names a DNS-01 credentials file which is still
    /// there passes.
    #[tokio::test]
    async fn a_present_dns_credentials_file_passes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let renewal = dir.path().join("renewal");
        std::fs::create_dir_all(&renewal).expect("mkdir");
        let creds = dir.path().join("cloudflare.ini");
        std::fs::write(&creds, "dns_cloudflare_api_token = t\n").expect("write");
        std::fs::write(
            renewal.join("example.com.conf"),
            format!(
                "[renewalparams]\nauthenticator = dns-cloudflare\ndns_cloudflare_credentials = {}\n",
                creds.display()
            ),
        )
        .expect("write");
        let ctx = fixture_ctx(dir.path());
        let result = LeDnsCredentialsCheck.run(&ctx).await;
        assert_eq!(
            result.status,
            crate::check::CheckStatus::Pass,
            "{}",
            result.message
        );
    }

    /// The scenario the runbook names: the renewal configuration
    /// still points at a credentials file that has been deleted.
    #[tokio::test]
    async fn a_deleted_dns_credentials_file_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let renewal = dir.path().join("renewal");
        std::fs::create_dir_all(&renewal).expect("mkdir");
        std::fs::write(
            renewal.join("example.com.conf"),
            "[renewalparams]\nauthenticator = dns-cloudflare\n\
             dns_cloudflare_credentials = /etc/sovereign/le/gone.ini\n",
        )
        .expect("write");
        let ctx = fixture_ctx(dir.path());
        let result = LeDnsCredentialsCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Fail);
        assert!(result.message.contains("gone.ini"), "{}", result.message);
    }

    /// A host with no certificates at all is a skip, not a failure.
    #[tokio::test]
    async fn no_certificates_skips_rather_than_failing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = fixture_ctx(dir.path());
        let result = LeCertificatesValidCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Skip);
    }

    /// On a host that does not run the flow, the checks skip rather
    /// than reporting a false failure.
    #[tokio::test]
    async fn the_checks_skip_when_the_flow_does_not_apply() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctx = fixture_ctx(dir.path());
        ctx.le_enabled = false;
        for check in basic_checks() {
            let result = check.run(&ctx).await;
            assert_eq!(
                result.status,
                crate::check::CheckStatus::Skip,
                "{} must skip when the flow does not apply, got {}",
                check.name(),
                result.message
            );
        }
    }
}
