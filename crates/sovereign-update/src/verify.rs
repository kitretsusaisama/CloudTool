//! Cosign blob verification for self-updates (W3).
//!
//! The manifest that carries `binary_sha256` is fetched from the same
//! endpoint as the binary, so its checksum only proves the download
//! was not corrupted in transit — not that the release was produced
//! by our pipeline. An attacker who controls the manifest endpoint
//! can publish a binary *and* a matching checksum. The trust anchor
//! is therefore the cosign signature that release CI already emits
//! (`.github/workflows/release.yml`).
//!
//! Default mode is **keyless identity pinning**: the artifact must
//! carry a `cosign sign-blob --bundle` output whose certificate was
//! issued to the release workflow of a pinned repository by GitHub's
//! OIDC issuer. Air-gapped installs can point
//! `SOVEREIGN_UPDATE_COSIGN_PUB` at a public key instead; that mode
//! verifies the detached `.sig` without any network access.
//!
//! Verification is delegated to the `cosign` binary rather than
//! re-implemented in-tree: Sigstore verification involves X.509 chain
//! building, Rekor inclusion proofs, and TUF-distributed roots. The
//! process boundary is deliberate — cosign is the reference
//! implementation and its exit status is authoritative. A missing
//! verifier is a *hard failure*, never a warning.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sovereign_core::ports::UpdateError;

/// Default certificate identity: the released workflow on either the
/// public repository or the development fork. `cosign` matches this
/// as an anchored regexp against the certificate's SAN.
pub const DEFAULT_CERT_IDENTITY_REGEXP: &str = concat!(
    r"^https://github\.com/",
    r"(sovereignruntime/sovereign|kitretsusaisama/cloud-tools)",
    r"/\.github/workflows/release\.yml@refs/tags/v.+$"
);

/// Default OIDC issuer: GitHub Actions.
pub const DEFAULT_CERT_OIDC_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// Where trust comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustRoot {
    /// Keyless (Sigstore OIDC): verify the certificate identity and
    /// issuer embedded in the bundle.
    Keyless {
        identity_regexp: String,
        oidc_issuer: String,
    },
    /// Air-gap: verify the detached signature against a public key.
    PublicKey(PathBuf),
}

/// Verification configuration, resolved from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyPolicy {
    pub trust: TrustRoot,
    /// The cosign executable. Overridable for tests and for installs
    /// that keep it outside `PATH`.
    pub cosign_bin: PathBuf,
    /// Pass `--offline` so cosign uses its embedded Sigstore roots.
    pub offline: bool,
}

impl VerifyPolicy {
    pub fn from_env() -> Self {
        let cosign_bin = std::env::var_os("SOVEREIGN_COSIGN_BIN")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_cosign_bin);
        let trust = match std::env::var_os("SOVEREIGN_UPDATE_COSIGN_PUB") {
            Some(p) if !p.is_empty() => TrustRoot::PublicKey(PathBuf::from(p)),
            _ => TrustRoot::Keyless {
                identity_regexp: std::env::var("SOVEREIGN_UPDATE_CERT_IDENTITY_REGEXP")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| DEFAULT_CERT_IDENTITY_REGEXP.to_string()),
                oidc_issuer: std::env::var("SOVEREIGN_UPDATE_CERT_OIDC_ISSUER")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| DEFAULT_CERT_OIDC_ISSUER.to_string()),
            },
        };
        let offline = matches!(
            std::env::var("SOVEREIGN_UPDATE_COSIGN_OFFLINE").as_deref(),
            Ok("1") | Ok("true")
        );
        Self {
            trust,
            cosign_bin,
            offline,
        }
    }

    /// Keyless policy pinned to the given identity/issuer.
    pub fn keyless(identity_regexp: impl Into<String>, oidc_issuer: impl Into<String>) -> Self {
        Self {
            trust: TrustRoot::Keyless {
                identity_regexp: identity_regexp.into(),
                oidc_issuer: oidc_issuer.into(),
            },
            cosign_bin: PathBuf::from("cosign"),
            offline: false,
        }
    }
}

/// Resolve the verifier without trusting `PATH` first: `sovereign
/// update` usually runs as root, and a `cosign` earlier in `PATH`
/// would be attacker-controlled. The bare name is only a last resort
/// for installs that keep it elsewhere.
fn default_cosign_bin() -> PathBuf {
    #[cfg(unix)]
    {
        for candidate in ["/usr/local/bin/cosign", "/usr/bin/cosign"] {
            if Path::new(candidate).is_file() {
                return PathBuf::from(candidate);
            }
        }
    }
    PathBuf::from("cosign")
}

/// The signature files downloaded alongside the binary. Either may be
/// absent; the policy decides which ones are required.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignatureMaterial {
    pub signature: Option<PathBuf>,
    pub bundle: Option<PathBuf>,
}

impl SignatureMaterial {
    pub fn is_empty(&self) -> bool {
        self.signature.is_none() && self.bundle.is_none()
    }
}

/// Something that can decide whether `blob` is authentic.
///
/// Implementors must **fail closed**: any doubt is an error. Tests
/// inject a scripted verifier; production uses [`CosignCli`].
pub trait BlobVerifier: Send + Sync + std::fmt::Debug {
    fn verify(&self, blob: &Path, material: &SignatureMaterial)
        -> Result<(), UpdateError>;
}

/// The production verifier: shells out to `cosign verify-blob`.
#[derive(Debug, Clone)]
pub struct CosignCli {
    policy: VerifyPolicy,
}

impl CosignCli {
    pub fn new(policy: VerifyPolicy) -> Self {
        Self { policy }
    }

    pub fn from_env() -> Self {
        Self::new(VerifyPolicy::from_env())
    }

    pub fn policy(&self) -> &VerifyPolicy {
        &self.policy
    }
}

/// Build the `cosign verify-blob` argv (excluding argv[0]).
///
/// Split out from execution so the pinned-identity flags are testable
/// without a cosign installation or network.
pub fn cosign_args(
    policy: &VerifyPolicy,
    blob: &Path,
    material: &SignatureMaterial,
) -> Result<Vec<OsString>, UpdateError> {
    let mut args: Vec<OsString> = vec!["verify-blob".into()];
    match &policy.trust {
        TrustRoot::Keyless {
            identity_regexp,
            oidc_issuer,
        } => {
            // A bundle is required for keyless: it carries the signing
            // certificate and the Rekor inclusion proof. A bare `.sig`
            // cannot establish identity.
            let bundle = material.bundle.as_ref().ok_or_else(|| {
                UpdateError::UnsignedArtifact(blob.display().to_string())
            })?;
            args.push("--bundle".into());
            args.push(bundle.as_os_str().to_os_string());
            args.push("--certificate-identity-regexp".into());
            args.push(identity_regexp.into());
            args.push("--certificate-oidc-issuer".into());
            args.push(oidc_issuer.into());
            if policy.offline {
                args.push("--offline".into());
            }
        }
        TrustRoot::PublicKey(key) => {
            let signature = material.signature.as_ref().ok_or_else(|| {
                UpdateError::UnsignedArtifact(blob.display().to_string())
            })?;
            args.push("--key".into());
            args.push(key.as_os_str().to_os_string());
            args.push("--signature".into());
            args.push(signature.as_os_str().to_os_string());
            // Key mode is the air-gap path: no Rekor lookup, no TUF.
        }
    }
    args.push("--".into());
    args.push(blob.as_os_str().to_os_string());
    Ok(args)
}

impl BlobVerifier for CosignCli {
    fn verify(
        &self,
        blob: &Path,
        material: &SignatureMaterial,
    ) -> Result<(), UpdateError> {
        if material.is_empty() {
            return Err(UpdateError::UnsignedArtifact(
                blob.display().to_string(),
            ));
        }
        let args = cosign_args(&self.policy, blob, material)?;
        let output = Command::new(&self.policy.cosign_bin)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                UpdateError::VerifierUnavailable(format!(
                    "could not run {}: {e}",
                    self.policy.cosign_bin.display()
                ))
            })?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        Err(UpdateError::SignatureInvalid(if detail.is_empty() {
            format!("cosign exited with {}", output.status)
        } else {
            detail.to_string()
        }))
    }
}
