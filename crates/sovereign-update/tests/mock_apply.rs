use sovereign_core::ports::{
    update::ReleaseArtifact, Release, Sha256, UpdateChannel, UpdateError, UpdatePort, Version,
};
use sovereign_update::{MockUpdate, ScriptedVerifier};
use tempfile::tempdir;
use tokio::io::AsyncWriteExt;

/// A release with one artifact, for the mock-update tests.
///
/// Signed, and carrying the real digest of the bytes [`MockUpdate`]
/// stages, because V11 gave the mock the same trust checks as
/// `HttpUpdate`: an entry with no signature material at all, or a
/// digest that does not match, is refused before any byte reaches the
/// destination. A test that wants to see those refusals must declare
/// them — `update_trust.rs` holds those cases.
fn release_with_artifact(target: &str) -> Release {
    Release {
        manifest_version: 1,
        version: "0.5.0".into(),
        channel: "stable".into(),
        released_at: "2026-01-01T00:00:00Z".into(),
        artifacts: vec![ReleaseArtifact {
            name: format!("sovereign-0.5.0-{target}.tar.xz"),
            target: target.to_string(),
            format: "tar.xz".into(),
            sha256: "MOCK-TARBALL".into(),
            size_bytes: 4096,
            url: format!("https://example.com/sovereign-0.5.0-{target}.tar.xz"),
            sig_url: None,
            bundle_url: None,
            binary_url: format!("https://example.com/sovereign-0.5.0-{target}/sovereign"),
            binary_sha256: Sha256::compute(b"MOCK-UPDATE-BINARY").to_string(),
            binary_size_bytes: 18,
            binary_sig_url: Some(format!(
                "https://example.com/sovereign-0.5.0-{target}/sovereign.sig"
            )),
            binary_bundle_url: Some(format!(
                "https://example.com/sovereign-0.5.0-{target}/sovereign.bundle"
            )),
        }],
        sbom_url: None,
        notes_url: None,
        protocol: 1,
        min_protocol: 1,
    }
}

#[tokio::test]
async fn mock_current_version_matches_constructor() {
    let m = MockUpdate::new(Version(0, 5, 0));
    assert_eq!(m.current_version().await.unwrap(), Version(0, 5, 0));
}

#[tokio::test]
async fn mock_latest_returns_what_was_set() {
    let release = release_with_artifact("x86_64-unknown-linux-musl");
    let m = MockUpdate::new(Version(0, 1, 0)).with_manifest(UpdateChannel::Stable, release);
    let latest = m.latest(UpdateChannel::Stable).await.unwrap();
    assert_eq!(latest.version, "0.5.0");
}

#[tokio::test]
async fn mock_latest_errors_on_unknown_channel() {
    let m = MockUpdate::new(Version(0, 1, 0));
    let err = m.latest(UpdateChannel::Rc).await.unwrap_err();
    assert!(matches!(err, UpdateError::Network(_)));
}

/// The mock must fetch the **raw binary** URL, not the tarball URL:
/// installing a tarball would replace the executable with an archive.
#[tokio::test]
async fn mock_fetch_uses_the_raw_binary_url() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("sovereign-new");
    let release = release_with_artifact("x86_64-unknown-linux-musl");
    let m = MockUpdate::new(Version(0, 1, 0))
        .with_verifier(ScriptedVerifier::accepting())
        .with_manifest(UpdateChannel::Stable, release);
    m.fetch(
        &m.latest(UpdateChannel::Stable).await.unwrap(),
        "x86_64-unknown-linux-musl",
        &dest,
    )
    .await
    .unwrap();
    let log = m.fetch_log.lock().unwrap();
    let (url, _) = log.first().expect("a fetch must be logged");
    assert!(
        url.ends_with("/sovereign"),
        "the updater must fetch the raw binary, not the tarball: {url}"
    );
    assert!(
        !url.ends_with(".tar.xz"),
        "the updater must never install a tarball: {url}"
    );
}

#[tokio::test]
async fn mock_fetch_writes_expected_bytes() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("sovereign-new");
    let release = release_with_artifact("x86_64-unknown-linux-musl");
    let verifier = ScriptedVerifier::accepting();
    let m = MockUpdate::new(Version(0, 1, 0))
        .with_verifier(verifier.clone())
        .with_manifest(UpdateChannel::Stable, release);
    let sha = m
        .fetch(
            &m.latest(UpdateChannel::Stable).await.unwrap(),
            "x86_64-unknown-linux-musl",
            &dest,
        )
        .await
        .unwrap();
    let bytes = tokio::fs::read(&dest).await.unwrap();
    assert_eq!(bytes, b"MOCK-UPDATE-BINARY");
    assert_eq!(sha.to_string().len(), 64);
    // Bytes only reached `dest` because a verifier said so (V11).
    assert_eq!(
        verifier.call_count(),
        1,
        "the mock must consult the verifier before installing anything"
    );
}

/// An unknown target triple must be refused rather than silently
/// fetching the wrong architecture.
#[tokio::test]
async fn mock_fetch_rejects_an_unknown_target() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("sovereign-new");
    let release = release_with_artifact("x86_64-unknown-linux-musl");
    let m = MockUpdate::new(Version(0, 1, 0)).with_manifest(UpdateChannel::Stable, release);
    let err = m
        .fetch(
            &m.latest(UpdateChannel::Stable).await.unwrap(),
            "riscv64-unknown-linux-gnu",
            &dest,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, UpdateError::UnsupportedTriple(_)));
}

/// REGRESSION: the manifest parser must accept the manifest the
/// release pipeline actually publishes.
///
/// The parser used to expect `binaries: { <triple>: {...} }`, a shape
/// no published manifest has ever had — the pipeline writes
/// `artifacts: [...]`. So `sovereign update check` failed with
/// `ManifestParse` against every real release. This test pins the
/// published shape.
#[test]
fn parses_the_published_manifest_shape() {
    let json = r#"{
      "manifest_version": 1,
      "version": "0.2.0",
      "released_at": "2026-07-01T00:00:00Z",
      "channel": "stable",
      "notes_url": "https://github.com/sovereignruntime/sovereign/releases/tag/v0.2.0",
      "artifacts": [
        {
          "name": "sovereign-0.2.0-x86_64-unknown-linux-musl.tar.xz",
          "target": "x86_64-unknown-linux-musl",
          "format": "tar.xz",
          "sha256": "aaa",
          "size_bytes": 4096,
          "url": "https://releases.sovereignruntime.dev/0.2.0/sovereign-0.2.0-x86_64-unknown-linux-musl.tar.xz",
          "sig_url": "https://releases.sovereignruntime.dev/0.2.0/sovereign-0.2.0-x86_64-unknown-linux-musl.tar.xz.sig",
          "bundle_url": "https://releases.sovereignruntime.dev/0.2.0/sovereign-0.2.0-x86_64-unknown-linux-musl.tar.xz.bundle",
          "binary_url": "https://releases.sovereignruntime.dev/0.2.0/x86_64-unknown-linux-musl/sovereign",
          "binary_sha256": "bbb",
          "binary_size_bytes": 7000000,
          "binary_sig_url": "https://releases.sovereignruntime.dev/0.2.0/x86_64-unknown-linux-musl/sovereign.sig",
          "binary_bundle_url": "https://releases.sovereignruntime.dev/0.2.0/x86_64-unknown-linux-musl/sovereign.bundle"
        }
      ],
      "sbom_url": "https://releases.sovereignruntime.dev/0.2.0/sovereign.cdx.json"
    }"#;
    let release: Release = serde_json::from_str(json).expect("the published manifest must parse");
    assert_eq!(release.version, "0.2.0");
    assert_eq!(release.channel, "stable");
    assert_eq!(release.manifest_version, 1);
    assert_eq!(release.artifacts.len(), 1);
    let artifact = release
        .artifact_for("x86_64-unknown-linux-musl")
        .expect("the artifact must be found by target");
    assert_eq!(artifact.binary_sha256, "bbb");
    assert!(artifact.binary_url.ends_with("/sovereign"));
    assert!(release.artifact_for("riscv64-unknown-linux-gnu").is_none());
    assert_eq!(release.targets(), vec!["x86_64-unknown-linux-musl"]);
}

/// The `version` field of a release must be a parseable semver —
/// `sovereign update check` compares it against the running version.
#[test]
fn release_version_parses_as_semver() {
    let release = release_with_artifact("x86_64-unknown-linux-musl");
    let parsed = Version::parse(&release.version).expect("the version must parse");
    assert_eq!(parsed, Version(0, 5, 0));
}

/// REGRESSION: `Version::as_str` printed the major component twice, so
/// `0.1.2` came out as `0.0.2` — the version recorded in the update
/// history and shown to the operator was wrong.
#[test]
fn version_as_str_prints_each_component_once() {
    assert_eq!(Version(0, 1, 2).as_str(), "0.1.2");
    assert_eq!(Version(1, 2, 3).as_str(), "1.2.3");
    assert_eq!(Version(10, 20, 30).as_str(), "10.20.30");
}

#[tokio::test]
#[cfg_attr(
    target_os = "windows",
    ignore = "windows locks the running test binary"
)]
async fn apply_then_rollback_round_trip() {
    let dir = tempdir().unwrap();
    let current = dir.path().join("sovereign");
    let backup = dir.path().join("backups");
    tokio::fs::create_dir(&backup).await.unwrap();
    let mut f = tokio::fs::File::create(&current).await.unwrap();
    f.write_all(b"OLD-BINARY-BYTES").await.unwrap();
    f.flush().await.unwrap();
    drop(f);
    let new = dir.path().join("sovereign-new");
    tokio::fs::write(&new, b"NEW-BINARY-BYTES").await.unwrap();
    let m = MockUpdate::new(Version(0, 1, 0));
    let mut release = release_with_artifact("x86_64-unknown-linux-musl");
    release.version = "0.1.1".into();
    let record = m.apply(&new, &current, &backup, &release).await.unwrap();
    let bytes_after_apply = tokio::fs::read(&current).await.unwrap();
    assert_eq!(bytes_after_apply, b"NEW-BINARY-BYTES");
    assert!(tokio::fs::metadata(&record.backup_path).await.is_ok());
    // Regression: the to_version field must be the real semver
    // from the release, not a SHA-256 prefix placeholder.
    assert_eq!(
        record.to_version, "0.1.1",
        "to_version must come from release.version, not sha256"
    );
    assert_eq!(
        record.channel, "stable",
        "channel must come from release.channel"
    );
    // The mock's rollback reads the backup file we just wrote, so
    // it should restore the OLD bytes.
    m.rollback(&record).await.unwrap();
    let bytes_after_rollback = tokio::fs::read(&current).await.unwrap();
    assert_eq!(bytes_after_rollback, b"OLD-BINARY-BYTES");
}
