// Integration test: reading a real certificate's expiry.
//
// The unit tests cover the *parsing* of the date `openssl` prints.
// This test covers the whole path: a real X.509 certificate on disk,
// read by `openssl x509 -enddate`, parsed, and turned into a number
// of days.
//
// It needs `openssl` on the PATH, and it needs no network and no
// domain — so it runs anywhere openssl is installed.
//
// These tests are `#[ignore]`d because the test host may not have
// `openssl` (a Windows dev box typically does not), and a test that
// silently passes when it did not run is worse than no test. Run
// them with:
//
//     cargo test -p sovereign-le --test certificate_validity -- --ignored
//
// On the Linux hosts Sovereign actually runs on, openssl is always
// present — certbot requires it.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Whether `openssl` is available on this host.
fn openssl_available() -> bool {
    Command::new("openssl")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Write a self-signed certificate that expires in `days` days.
///
/// Returns the path of the `fullchain.pem` in a directory named after
/// the lineage — the layout certbot uses.
fn make_certificate(dir: &Path, name: &str, days: i64) -> Option<PathBuf> {
    let lineage = dir.join(name);
    std::fs::create_dir_all(&lineage).ok()?;
    let cert = lineage.join("fullchain.pem");
    let key = lineage.join("privkey.pem");

    let output = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .arg("-days")
        .arg(days.to_string())
        .args(["-nodes", "-subj", "/CN=example.com"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(cert)
}

/// A certificate that expires in 90 days reads back as about 90
/// days.
#[tokio::test]
#[ignore = "needs openssl; run with --ignored"]
async fn a_certificate_that_expires_in_90_days_reads_back_as_about_90_days() {
    assert!(openssl_available(), "openssl is required for this test");
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(
        make_certificate(dir.path(), "example.com", 90).is_some(),
        "openssl could not mint a certificate"
    );

    let certs = sovereign_le::certbot::certificate_validity(dir.path())
        .await
        .expect("validity");

    assert_eq!(certs.len(), 1, "one certificate, one entry");
    let c = &certs[0];
    assert_eq!(c.name, "example.com");
    let days = c.days_remaining.expect("the expiry must be readable");
    // The certificate expires `now + 90 days`, so the number of
    // *whole* days left is 89 or 90 depending on the time of day.
    assert!(
        (89..=90).contains(&days),
        "expected about 90 days, got {days}"
    );
    assert!(c.expires_on.is_some(), "the expiry date must be parsed");
    assert!(c.summary().contains("days"), "{}", c.summary());
}

/// A certificate that expires soon reads back as a few days — which
/// is the case the doctor's `le_certificates_valid` check fails on.
#[tokio::test]
#[ignore = "needs openssl; run with --ignored"]
async fn a_certificate_that_expires_soon_reads_back_as_a_few_days() {
    assert!(openssl_available(), "openssl is required for this test");
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(
        make_certificate(dir.path(), "soon.example.com", 3).is_some(),
        "openssl could not mint a certificate"
    );

    let certs = sovereign_le::certbot::certificate_validity(dir.path())
        .await
        .expect("validity");
    let days = certs[0]
        .days_remaining
        .expect("the expiry must be readable");
    assert!((2..=3).contains(&days), "expected about 3 days, got {days}");
}

/// A lineage directory with no certificate in it is not a
/// certificate.
#[tokio::test]
async fn a_directory_with_no_certificates_is_empty_not_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("empty.example.com")).expect("mkdir");
    let certs = sovereign_le::certbot::certificate_validity(dir.path())
        .await
        .expect("validity");
    assert!(certs.is_empty(), "{certs:?}");
}
