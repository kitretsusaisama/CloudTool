//! T3 — update integrity (W3).
//!
//! The manifest and the binary come from the same endpoint, so the
//! checksum field is not a trust anchor. These tests pin the trust
//! model: unsigned artifacts are refused, a verifier rejection
//! removes every staged byte, and only verified bytes reach the
//! destination path.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;

use sovereign_core::ports::update::ReleaseArtifact;
use sovereign_core::ports::{Release, Sha256, UpdateChannel, UpdateError, UpdatePort, Version};
use sovereign_update::verify::{cosign_args, SignatureMaterial, TrustRoot, VerifyPolicy};
use sovereign_update::{
    BlobVerifier, CosignCli, HttpUpdate, MockUpdate, ScriptedVerifier,
};

// --- a minimal HTTP/1.1 server -------------------------------------------

struct LocalServer {
    base: String,
    _thread: thread::JoinHandle<()>,
}

impl LocalServer {
    fn serve(routes: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let addr = listener.local_addr().expect("listener addr");
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_end_matches('/')
                    .to_string();
                let body = routes.get(&path).cloned().unwrap_or_default();
                let status = if routes.contains_key(&path) {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Self {
            base: format!("http://{addr}"),
            _thread: thread,
        }
    }
}

// --- a scripted verifier --------------------------------------------------
//
// `ScriptedVerifier` lives in the crate (`sovereign_update::test_support`)
// rather than here, because V11 made `MockUpdate` consult a verifier too
// and this file is not the only one that needs it.

fn release_pointing_at(base: &str, body: &[u8], signed: bool) -> Release {
    Release {
        manifest_version: 1,
        version: "9.9.9".into(),
        channel: "stable".into(),
        released_at: "2026-10-24T00:00:00Z".into(),
        artifacts: vec![ReleaseArtifact {
            name: "sovereign-9.9.9-x86_64-unknown-linux-musl.tar.xz".into(),
            target: "x86_64-unknown-linux-musl".into(),
            format: "tar.xz".into(),
            sha256: Sha256::compute(b"tarball").to_string(),
            size_bytes: 7,
            url: format!("{base}/tarball.tar.xz"),
            sig_url: None,
            bundle_url: None,
            binary_url: format!("{base}/sovereign"),
            binary_sha256: Sha256::compute(body).to_string(),
            binary_size_bytes: body.len() as u64,
            binary_sig_url: signed.then(|| format!("{base}/sovereign.sig")),
            binary_bundle_url: signed.then(|| format!("{base}/sovereign.bundle")),
        }],
        sbom_url: None,
        notes_url: None,
        protocol: 1,
        min_protocol: 1,
    }
}

fn signed_routes(body: &[u8]) -> HashMap<String, Vec<u8>> {
    HashMap::from([
        ("/sovereign".to_string(), body.to_vec()),
        ("/sovereign.sig".to_string(), b"detached-signature".to_vec()),
        ("/sovereign.bundle".to_string(), b"sigstore-bundle".to_vec()),
    ])
}

const TARGET: &str = "x86_64-unknown-linux-musl";

// --- tests ----------------------------------------------------------------

#[tokio::test]
async fn unsigned_release_is_refused_before_any_download() {
    // Port 9 is discard: if the implementation touched the network we
    // would get `Network`, not `UnsignedArtifact`.
    let release = release_pointing_at("http://127.0.0.1:9", b"SIGNED-BYTES", false);
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let port = HttpUpdate::new("http://127.0.0.1:9")
        .with_verifier(ScriptedVerifier::accepting());

    let err = port.fetch(&release, TARGET, &dest).await.unwrap_err();
    assert!(
        matches!(err, UpdateError::UnsignedArtifact(_)),
        "expected UnsignedArtifact, got {err:?}"
    );
    assert!(!dest.exists(), "an unsigned release must not be written");
}

#[tokio::test]
async fn verifier_rejection_removes_every_staged_byte() {
    let body = b"UNTRUSTED-BINARY";
    let server = LocalServer::serve(signed_routes(body));
    let release = release_pointing_at(&server.base, body, true);
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let verifier = ScriptedVerifier::rejecting("certificate identity mismatch");

    let port = HttpUpdate::new(&server.base).with_verifier(verifier.clone());
    let err = port.fetch(&release, TARGET, &dest).await.unwrap_err();

    match err {
        UpdateError::SignatureInvalid(reason) => {
            assert!(reason.contains("identity mismatch"), "got {reason}");
        }
        other => panic!("expected SignatureInvalid, got {other:?}"),
    }
    assert!(!dest.exists(), "rejected bytes must never reach dest");
    assert!(!sidecar(&dest, ".part").exists(), "staged download left behind");
    assert!(!sidecar(&dest, ".sig").exists(), "signature sidecar left behind");
    assert!(!sidecar(&dest, ".bundle").exists(), "bundle sidecar left behind");

    let calls = verifier.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.signature.is_some());
    assert!(calls[0].1.bundle.is_some());
}

#[tokio::test]
async fn verified_download_is_installed_and_sidecars_are_cleaned() {
    let body = b"TRUSTED-BINARY";
    let server = LocalServer::serve(signed_routes(body));
    let release = release_pointing_at(&server.base, body, true);
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let verifier = ScriptedVerifier::accepting();

    let port = HttpUpdate::new(&server.base).with_verifier(verifier.clone());
    let sha = port.fetch(&release, TARGET, &dest).await.expect("fetch");

    assert_eq!(sha, Sha256::compute(body));
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), body);
    assert!(!sidecar(&dest, ".part").exists());
    assert!(!sidecar(&dest, ".sig").exists());
    assert!(!sidecar(&dest, ".bundle").exists());
    assert_eq!(verifier.call_count(), 1);
}

#[tokio::test]
async fn checksum_mismatch_never_reaches_the_verifier() {
    let served = b"ENDPOINT-SAID-THIS";
    let server = LocalServer::serve(signed_routes(served));
    let mut release = release_pointing_at(&server.base, served, true);
    release.artifacts[0].binary_sha256 = Sha256::compute(b"actual-release").to_string();
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let verifier = ScriptedVerifier::accepting();

    let port = HttpUpdate::new(&server.base).with_verifier(verifier.clone());
    let err = port.fetch(&release, TARGET, &dest).await.unwrap_err();

    assert!(matches!(err, UpdateError::ChecksumMismatch { .. }), "got {err:?}");
    assert!(!dest.exists());
    assert!(!sidecar(&dest, ".part").exists());
    assert!(
        verifier.call_count() == 0,
        "signature verification must not run on bytes that failed the checksum"
    );
}

// --- the mock obeys the same rules ---------------------------------------
//
// V11 (`docs/plans/features/06-version-maintenance.md` §06.1.4). The
// production port refuses unsigned artifacts and honours the verifier
// verdict; `MockUpdate` used to write bytes straight to disk. A test
// double that skips the security check is a test suite asserting a
// property the production path does not have, so these cases run the
// same assertions against both implementations.

/// A release the mock will serve. The mock has no network, so the URLs
/// are placeholders: what matters is the signature material present (or
/// absent) and the digest of the bytes it stages, which are always
/// `MOCK-UPDATE-BINARY`.
fn mock_release(signed: bool) -> Release {
    Release {
        manifest_version: 1,
        version: "9.9.9".into(),
        channel: "stable".into(),
        released_at: "2026-10-24T00:00:00Z".into(),
        artifacts: vec![ReleaseArtifact {
            name: "sovereign-9.9.9-x86_64-unknown-linux-musl.tar.xz".into(),
            target: TARGET.into(),
            format: "tar.xz".into(),
            sha256: Sha256::compute(b"tarball").to_string(),
            size_bytes: 7,
            url: "https://example.test/tarball.tar.xz".into(),
            sig_url: None,
            bundle_url: None,
            binary_url: "https://example.test/sovereign".into(),
            binary_sha256: Sha256::compute(b"MOCK-UPDATE-BINARY").to_string(),
            binary_size_bytes: 18,
            binary_sig_url: signed.then(|| "https://example.test/sovereign.sig".into()),
            binary_bundle_url: signed.then(|| "https://example.test/sovereign.bundle".into()),
        }],
        sbom_url: None,
        notes_url: None,
        protocol: 1,
        min_protocol: 1,
    }
}

/// The case the plan names: the mock serving an unsigned artifact must
/// fail the apply, exactly as the HTTP port does.
#[tokio::test]
async fn mock_refuses_an_unsigned_artifact() {
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let m = MockUpdate::new(Version(0, 1, 0))
        .with_verifier(ScriptedVerifier::accepting())
        .with_manifest(UpdateChannel::Stable, mock_release(false));

    let err = m
        .fetch(&mock_release(false), TARGET, &dest)
        .await
        .unwrap_err();

    assert!(
        matches!(err, UpdateError::UnsignedArtifact(_)),
        "the mock must refuse an unsigned artifact too, got {err:?}"
    );
    assert!(!dest.exists(), "an unsigned release must not be written");
    assert!(
        !sidecar(&dest, ".part").exists(),
        "staged bytes must be removed, not left beside the destination"
    );
}

#[tokio::test]
async fn mock_verifier_rejection_installs_nothing() {
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let verifier = ScriptedVerifier::rejecting("certificate identity mismatch");
    let m = MockUpdate::new(Version(0, 1, 0))
        .with_verifier(verifier.clone())
        .with_manifest(UpdateChannel::Stable, mock_release(true));

    let err = m.fetch(&mock_release(true), TARGET, &dest).await.unwrap_err();

    match err {
        UpdateError::SignatureInvalid(reason) => {
            assert!(reason.contains("identity mismatch"), "got {reason}");
        }
        other => panic!("expected SignatureInvalid, got {other:?}"),
    }
    assert!(!dest.exists(), "rejected bytes must never reach dest");
    assert!(!sidecar(&dest, ".part").exists(), "staged download left behind");
    assert!(!sidecar(&dest, ".sig").exists(), "signature sidecar left behind");
    assert!(!sidecar(&dest, ".bundle").exists(), "bundle sidecar left behind");
    assert_eq!(verifier.call_count(), 1);
}

#[tokio::test]
async fn mock_verified_artifact_is_installed() {
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let verifier = ScriptedVerifier::accepting();
    let m = MockUpdate::new(Version(0, 1, 0))
        .with_verifier(verifier.clone())
        .with_manifest(UpdateChannel::Stable, mock_release(true));

    let sha = m.fetch(&mock_release(true), TARGET, &dest).await.expect("fetch");

    assert_eq!(sha, Sha256::compute(b"MOCK-UPDATE-BINARY"));
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"MOCK-UPDATE-BINARY");
    assert!(!sidecar(&dest, ".part").exists());
    assert!(!sidecar(&dest, ".sig").exists());
    assert!(!sidecar(&dest, ".bundle").exists());

    // The verifier was handed the same shape the HTTP port hands it:
    // a blob plus both sidecars.
    let calls = verifier.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.signature.is_some());
    assert!(calls[0].1.bundle.is_some());
}

#[tokio::test]
async fn mock_checksum_mismatch_never_reaches_the_verifier() {
    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("sovereign-new");
    let verifier = ScriptedVerifier::accepting();
    let mut release = mock_release(true);
    release.artifacts[0].binary_sha256 = Sha256::compute(b"something-else").to_string();
    let m = MockUpdate::new(Version(0, 1, 0))
        .with_verifier(verifier.clone())
        .with_manifest(UpdateChannel::Stable, release.clone());

    let err = m.fetch(&release, TARGET, &dest).await.unwrap_err();

    assert!(matches!(err, UpdateError::ChecksumMismatch { .. }), "got {err:?}");
    assert!(!dest.exists());
    assert!(!sidecar(&dest, ".part").exists());
    assert_eq!(
        verifier.call_count(),
        0,
        "verification must not run on bytes that failed the checksum"
    );
}

#[test]
fn missing_cosign_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let blob = dir.path().join("sovereign");
    std::fs::write(&blob, b"binary").unwrap();
    let sig = dir.path().join("sovereign.sig");
    std::fs::write(&sig, b"sig").unwrap();
    let bundle = dir.path().join("sovereign.bundle");
    std::fs::write(&bundle, b"bundle").unwrap();
    let missing_bin = dir.path().join("definitely-not-cosign");

    let mut policy = VerifyPolicy::keyless("^https://example\\.test/.*$", "https://issuer.test");
    policy.cosign_bin = missing_bin;
    let verifier = CosignCli::new(policy);
    let material = SignatureMaterial {
        signature: Some(sig),
        bundle: Some(bundle),
    };

    let err = verifier.verify(&blob, &material).unwrap_err();
    assert!(
        matches!(err, UpdateError::VerifierUnavailable(_)),
        "a missing verifier must fail closed, got {err:?}"
    );
}

#[test]
fn keyless_args_pin_identity_and_issuer() {
    let policy = VerifyPolicy::keyless(
        "^https://github\\.com/acme/widgets/.*$",
        "https://token.actions.githubusercontent.com",
    );
    let blob = PathBuf::from("/tmp/sovereign");
    let material = SignatureMaterial {
        signature: None,
        bundle: Some(PathBuf::from("/tmp/sovereign.bundle")),
    };
    let args: Vec<String> = cosign_args(&policy, &blob, &material)
        .unwrap()
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert_eq!(args[0], "verify-blob");
    assert!(args.contains(&"--bundle".to_string()));
    assert!(args.contains(&"/tmp/sovereign.bundle".to_string()));
    let identity_at = args
        .iter()
        .position(|a| a == "--certificate-identity-regexp")
        .expect("identity flag");
    assert_eq!(args[identity_at + 1], "^https://github\\.com/acme/widgets/.*$");
    let issuer_at = args
        .iter()
        .position(|a| a == "--certificate-oidc-issuer")
        .expect("issuer flag");
    assert_eq!(args[issuer_at + 1], "https://token.actions.githubusercontent.com");
    assert_eq!(args[args.len() - 2], "--");
    assert_eq!(args[args.len() - 1], "/tmp/sovereign");
}

#[test]
fn key_mode_uses_detached_signature_without_tlog() {
    let mut policy = VerifyPolicy::keyless("unused", "unused");
    policy.trust = TrustRoot::PublicKey(PathBuf::from("/etc/sovereign/cosign.pub"));
    let blob = PathBuf::from("/tmp/sovereign");
    let material = SignatureMaterial {
        signature: Some(PathBuf::from("/tmp/sovereign.sig")),
        bundle: None,
    };
    let args: Vec<String> = cosign_args(&policy, &blob, &material)
        .unwrap()
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(args.contains(&"--key".to_string()));
    assert!(args.contains(&"/etc/sovereign/cosign.pub".to_string()));
    assert!(args.contains(&"--signature".to_string()));
    assert!(args.contains(&"/tmp/sovereign.sig".to_string()));
    assert!(!args.contains(&"--bundle".to_string()));
}

#[test]
fn keyless_without_bundle_is_refused() {
    let policy = VerifyPolicy::keyless("unused", "unused");
    let material = SignatureMaterial {
        signature: Some(PathBuf::from("/tmp/sovereign.sig")),
        bundle: None,
    };
    let err = cosign_args(&policy, &PathBuf::from("/tmp/sovereign"), &material).unwrap_err();
    assert!(matches!(err, UpdateError::UnsignedArtifact(_)), "got {err:?}");
}

fn sidecar(dest: &Path, suffix: &str) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}
