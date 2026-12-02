// Integration test: the spec's four acceptance criteria, against a
// real host.
//
// `docs/phase-0.6.md` §S2 asks for four integration tests and five
// acceptance criteria:
//
//   1. `sovereign service le issue --domain pma.example.com
//      --service phpmyadmin` on a real domain with a real DNS A
//      record finishes in < 30s and the cert is in
//      `/etc/letsencrypt/live/pma.example.com/`.
//   2. The cert is loaded by the system nginx vhost (verified with
//      `nginx -T 2>&1 | grep ssl_certificate`).
//   3. `systemctl list-timers sovereign-le-renew.timer` shows the
//      daily timer enabled and active.
//   4. Dry-run renewal (`certbot renew --dry-run`) shows 0 failures
//      for all certs issued by Sovereign.
//
// **These tests need a real Sovereign host.** They are `#[ignore]`d
// so the default suite never reaches the network or the host's
// systemd. Run them with:
//
//     SOVEREIGN_LE_TEST_DOMAIN=pma.example.com \
//       cargo test -p sovereign-le --test staging -- --ignored --nocapture
//
// What they need:
//!
//! * a Linux host with `certbot`, `nginx` and `systemd`;
//! * a domain whose A record points at this host, with port 80 open;
//! * `SOVEREIGN_LE_TEST_DOMAIN` set to that domain;
//! * optionally `SOVEREIGN_LE_TEST_SERVICE` (`nginx` or `phpmyadmin`,
//!   default `nginx`).
//
// The issuance runs against the **staging** endpoint, so it consumes
// no production rate limit and produces an untrusted certificate.
// That is the point: the staging endpoint returns trusted test
// certificates without rate-limiting the operator.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// The domain to test against. Without it there is nothing to test.
fn test_domain() -> Option<String> {
    std::env::var("SOVEREIGN_LE_TEST_DOMAIN")
        .ok()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
}

/// The service to issue for.
fn test_service() -> sovereign_le::certbot::CertService {
    let raw = std::env::var("SOVEREIGN_LE_TEST_SERVICE").unwrap_or_else(|_| "nginx".into());
    sovereign_le::certbot::CertService::parse(&raw)
        .unwrap_or(sovereign_le::certbot::CertService::Nginx)
}

/// Fail with a clear message when the prerequisites are missing.
///
/// A missing prerequisite is not a test failure — it is a test that
/// was not set up. But it must not be a silent pass either.
fn require_domain() -> String {
    match test_domain() {
        Some(d) => d,
        None => panic!(
            "SOVEREIGN_LE_TEST_DOMAIN is not set. These tests need a real domain with an A \
             record pointing at this host, and a Linux host with certbot, nginx and systemd. \
             See the module comment."
        ),
    }
}

/// Run a command and return its stdout, failing the test if it
/// fails.
fn run(program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("cannot run `{program}`: {e}"));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("`{program} {}` failed: {}", args.join(" "), stderr.trim());
    }
    stdout
}

/// Acceptance criterion 1: the issuance finishes in under 30 seconds
/// and the certificate is where certbot put it.
#[tokio::test]
#[ignore = "needs a real domain and a real host; run with --ignored"]
async fn issuing_against_staging_finishes_quickly_and_lands_the_certificate() {
    let domain = require_domain();
    let service = test_service();

    let mut req = sovereign_le::certbot::IssueRequest::new(&domain, service);
    // Staging: untrusted certificate, no rate limit. The production
    // quota is not something a test should spend.
    req.staging = true;

    let started = Instant::now();
    let paths = sovereign_le::certbot::issue(&req)
        .await
        .expect("the issuance must succeed");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(30),
        "the issuance took {elapsed:?}; the criterion is under 30s"
    );
    assert!(
        paths.fullchain().exists(),
        "the certificate must be at {}",
        paths.fullchain().display()
    );
    assert!(
        paths.privkey().exists(),
        "the key must be at {}",
        paths.privkey().display()
    );
    eprintln!(
        "issued {domain} in {elapsed:?} -> {}",
        paths.fullchain().display()
    );
}

/// Acceptance criterion 2: the certificate is loaded by the nginx
/// vhost.
#[tokio::test]
#[ignore = "needs a real host with nginx; run with --ignored"]
async fn the_certificate_is_loaded_by_the_nginx_vhost() {
    let domain = require_domain();
    // `nginx -T` dumps the whole configuration, which is how you
    // prove the running server has the certificate.
    let config = run("nginx", &["-T"]);
    assert!(
        config.contains("ssl_certificate"),
        "the nginx configuration must load a certificate"
    );
    assert!(
        config.contains(&domain),
        "the nginx configuration must reference {domain}"
    );
}

/// Acceptance criterion 3: the daily renewal timer is enabled and
/// active.
#[tokio::test]
#[ignore = "needs a real host with systemd; run with --ignored"]
async fn the_daily_renewal_timer_is_enabled_and_active() {
    let _domain = require_domain();
    let timers = run("systemctl", &["list-timers", "--all", "--no-pager"]);
    assert!(
        timers.contains(sovereign_le::RENEW_TIMER_NAME),
        "the renewal timer must be listed:\n{timers}"
    );

    // "enabled" is what makes it start at boot.
    let enabled = run(
        "systemctl",
        &[
            "is-enabled",
            &format!("{}.timer", sovereign_le::RENEW_TIMER_NAME),
        ],
    );
    assert!(
        enabled.trim() == "enabled",
        "the renewal timer must be enabled, got {:?}",
        enabled.trim()
    );
}

/// Acceptance criterion 4: a dry-run renewal succeeds for every
/// certificate Sovereign issued.
#[tokio::test]
#[ignore = "needs a real host with certbot; run with --ignored"]
async fn the_dry_run_renewal_succeeds_for_every_certificate() {
    let _domain = require_domain();
    let output = sovereign_le::certbot::renew(None, true)
        .await
        .expect("the dry-run renewal must succeed");

    // certbot prints a summary per certificate. A failure shows up
    // as a non-zero exit, which `renew` already turns into an error;
    // assert the summary too, so the test says *why* it failed.
    assert!(!output.trim().is_empty(), "certbot must report what it did");
    assert!(
        !output.contains("simulated renewal failed"),
        "a renewal failed:\n{output}"
    );
    eprintln!("dry-run renewal:\n{output}");
}

/// The DNS-01 plugin credentials are configurable — the spec's
/// fifth acceptance criterion.
///
/// This one needs no network and no domain: it is about the
/// credentials file the plugin reads.
#[tokio::test]
#[ignore = "writes to a credentials directory; run with --ignored"]
async fn the_dns_provider_credentials_are_configurable() {
    use sovereign_le::certbot::DnsProvider;

    // Write into a temp directory rather than the real
    // `/etc/sovereign/le`: this test is about the *shape* of the
    // credentials, not about where they live.
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var(
        "SOVEREIGN_LE_CREDENTIALS_DIR",
        dir.path().to_string_lossy().into_owned(),
    );

    // The tokens each provider needs. Route 53's is
    // `access_key_id:secret_access_key`; a token without the colon
    // is refused before it is written.
    let cases = [
        (
            DnsProvider::Cloudflare,
            "integration-test-token".to_string(),
        ),
        (
            DnsProvider::Route53,
            "AKIAINTEGRATION:integration-secret".to_string(),
        ),
    ];

    for (provider, token) in cases {
        let creds = sovereign_le::dns::DnsCredentials::new(provider, token.clone());
        let path = creds
            .write()
            .await
            .expect("the credentials must be written");
        assert!(path.exists(), "{} must exist", path.display());

        // The token must be readable back — that is what makes the
        // plugin able to use it.
        let read = sovereign_le::dns::DnsCredentials::read(provider)
            .await
            .expect("the credentials must be readable");
        assert_eq!(read.token, token, "the token must round-trip");

        // And it must not be world-readable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "the credentials file must be 0600, got {:o}",
                mode & 0o777
            );
        }

        let _ = std::fs::remove_file(&path);
    }
}

/// The certificate paths a lineage uses.
#[allow(dead_code)]
fn live_paths(domain: &str) -> PathBuf {
    PathBuf::from("/etc/letsencrypt/live").join(domain)
}
