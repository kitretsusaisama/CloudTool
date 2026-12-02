use std::path::Path;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The update channel. V0 supports `Stable` only; `Rc` and `Nightly`
/// are reserved for V1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum UpdateChannel {
    Stable,
    Rc,
    Nightly,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Rc => "rc",
            UpdateChannel::Nightly => "nightly",
        }
    }

    /// Parse a persisted channel name.
    ///
    /// The inverse of [`Self::as_str`], used when reading
    /// `host_update_policy.channel` back out of the database. A name
    /// the schema's CHECK constraint would have rejected is refused
    /// here too: a policy row that cannot be interpreted must not
    /// silently degrade to `stable`, which would tell an operator their
    /// host is following a channel it is not.
    pub fn parse(s: &str) -> Result<Self, UpdateError> {
        match s.trim() {
            "stable" => Ok(UpdateChannel::Stable),
            "rc" => Ok(UpdateChannel::Rc),
            "nightly" => Ok(UpdateChannel::Nightly),
            other => Err(UpdateError::UnknownChannel(other.to_string())),
        }
    }
}

impl std::fmt::Display for UpdateChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A semver-ish version. V0 uses `MAJOR.MINOR.PATCH`; pre-release
/// tags (`-rc1`, `-nightly.20251201`) are parsed but not compared
/// strictly — `0.1.0-rc1` < `0.1.0`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub fn parse(s: &str) -> Result<Self, UpdateError> {
        let s = s.trim().trim_start_matches('v');
        // Allow `0.1.0-rc1` by stripping the suffix.
        let numeric = s.split('-').next().unwrap_or(s);
        let mut parts = numeric.split('.');
        let major = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| UpdateError::BadVersion(s.into()))?;
        let minor = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| UpdateError::BadVersion(s.into()))?;
        let patch = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| UpdateError::BadVersion(s.into()))?;
        Ok(Version(major, minor, patch))
    }

    pub fn as_str(&self) -> String {
        format!("{}.{}.{}", self.0, self.1, self.2)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// A SHA-256 digest, hex-encoded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sha256(pub String);

impl Sha256 {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        use std::fmt::Write;
        let mut s = String::with_capacity(64);
        for b in bytes {
            let _ = write!(&mut s, "{:02x}", b);
        }
        Sha256(s)
    }

    pub fn compute(bytes: &[u8]) -> Self {
        use sha2::{Digest, Sha256 as Sha256Hasher};
        let mut hasher = Sha256Hasher::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        Sha256::from_bytes(&digest)
    }

    pub fn is_hex64(&self) -> bool {
        self.0.len() == 64 && self.0.chars().all(|c| c.is_ascii_hexdigit())
    }
}

impl std::fmt::Display for Sha256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One artifact in a release manifest.
///
/// The manifest the release pipeline publishes carries **two** files
/// per target: the distribution tarball (what `install.sh` consumes)
/// and the raw, signed binary (what `sovereign update` installs).
///
/// Both are needed because the two consumers want different things:
/// `install.sh` wants the tarball (it also ships `install.sh` and the
/// Caddyfile), while the self-updater wants the bare executable. The
/// updater used to be pointed at the tarball, which it would have
/// copied over the running binary — replacing the executable with an
/// archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    /// The tarball's file name (e.g. `sovereign-0.2.0-x86_64-unknown-linux-musl.tar.xz`).
    pub name: String,
    /// The target triple this artifact was built for.
    pub target: String,
    /// The tarball's archive format (`tar.xz`).
    pub format: String,
    /// SHA-256 of the tarball.
    pub sha256: String,
    /// Size of the tarball in bytes.
    pub size_bytes: u64,
    /// Where the tarball is published.
    pub url: String,
    /// The cosign signature over the tarball.
    #[serde(default)]
    pub sig_url: Option<String>,
    /// The cosign bundle over the tarball.
    #[serde(default)]
    pub bundle_url: Option<String>,

    /// Where the **raw binary** is published. This is what
    /// `sovereign update` downloads and installs.
    pub binary_url: String,
    /// SHA-256 of the raw binary.
    pub binary_sha256: String,
    /// Size of the raw binary in bytes.
    #[serde(default)]
    pub binary_size_bytes: u64,
    /// The cosign signature over the raw binary.
    #[serde(default)]
    pub binary_sig_url: Option<String>,
    /// The cosign bundle over the raw binary.
    #[serde(default)]
    pub binary_bundle_url: Option<String>,
}

/// The full release manifest, as published by the release pipeline.
///
/// This mirrors `dist/manifest.json` byte for byte. It used to be a
/// different shape (`binaries: { <triple>: {...} }`), which no
/// published manifest has ever had — so `sovereign update check`
/// failed with `ManifestParse` against every real release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// The manifest schema version.
    #[serde(default = "default_manifest_version")]
    pub manifest_version: u32,
    /// The release version, without the leading `v` (e.g. `0.2.0`).
    pub version: String,
    /// The release channel (`stable`).
    pub channel: String,
    /// When the release was published.
    #[serde(default)]
    pub released_at: String,
    /// One entry per built target.
    pub artifacts: Vec<ReleaseArtifact>,
    /// Where the SBOM is published.
    #[serde(default)]
    pub sbom_url: Option<String>,
    /// Where the release notes are published.
    #[serde(default)]
    pub notes_url: Option<String>,
    /// The protocol version this release speaks.
    #[serde(default = "default_protocol_version")]
    pub protocol: u32,
    /// The minimum protocol version this release supports communicating with.
    #[serde(default = "default_min_protocol_version")]
    pub min_protocol: u32,
}

fn default_manifest_version() -> u32 {
    1
}

fn default_protocol_version() -> u32 {
    crate::domain::PROTOCOL_VERSION
}

fn default_min_protocol_version() -> u32 {
    1
}

impl Release {
    /// Whether this release can communicate with a host running `protocol`.
    ///
    /// The manifest advertises an inclusive compatibility interval. An
    /// inverted interval is always rejected; treating malformed metadata as
    /// compatible would turn a release-manifest error into an unsafe update.
    pub fn supports_protocol(&self, protocol: u32) -> bool {
        self.min_protocol <= self.protocol
            && self.min_protocol <= protocol
            && protocol <= self.protocol
    }

    /// The artifact for a target triple, if the release has one.
    ///
    /// `target_triple` is matched **verbatim** against
    /// [`ReleaseArtifact::target`], which the release pipeline keys by
    /// the Rust target triple it passed to `cargo build --target` (V4
    /// — see `crates/sovereign/build.rs`, which republishes that same
    /// value as `SOVEREIGN_TARGET_TRIPLE`). There is deliberately no
    /// normalisation, canonicalisation or fallback here: a fuzzy match
    /// would install a foreign build on a host the artifact was never
    /// compiled for, and `UnsupportedTriple` is the correct answer
    /// when the keys differ.
    pub fn artifact_for(&self, target_triple: &str) -> Option<&ReleaseArtifact> {
        self.artifacts.iter().find(|a| a.target == target_triple)
    }

    /// Every target triple this release was built for.
    pub fn targets(&self) -> Vec<&str> {
        self.artifacts.iter().map(|a| a.target.as_str()).collect()
    }
}

/// An entry in the `update_history` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRecord {
    pub from_version: String,
    pub to_version: String,
    pub channel: String,
    pub sha256: String,
    pub applied_at: String,
    pub backup_path: String,
    /// When this update was undone, RFC 3339, or `None` while it is
    /// still in force.
    ///
    /// **V6** (`docs/plans/features/06-version-maintenance.md` §06.1.3).
    /// This column has existed since `0004` but was never read back:
    /// `list_updates` filtered on `WHERE rolled_back_at IS NULL`, so a
    /// rolled-back update *disappeared from history entirely*. An
    /// operator debugging "we rolled back last night and I can't see
    /// what we rolled back from" was shown an empty list, and the
    /// audit story had a hole exactly where the incident was. History
    /// now returns every row with its rollback stamp, and
    /// `StoragePort::last_update` — the rollback target selector — is
    /// the one query that still excludes rolled-back rows.
    ///
    /// Set by `mark_update_rolled_back`, never by the insert that
    /// records the update itself.
    #[serde(default)]
    pub rolled_back_at: Option<String>,
    /// What was undone (the version rolled back from).
    #[serde(default)]
    pub rolled_back_from: Option<String>,
    /// Why this rollback happened.
    #[serde(default)]
    pub rollback_reason: Option<String>,
    /// Who authorized/triggered the rollback.
    #[serde(default)]
    pub rolled_back_by: Option<String>,
}

/// How a host is allowed to move to a new version (D5).
///
/// `Auto` is parsed, persisted and *refused at run time*: the daemon
/// never swaps its own binary unattended in this release. Storing it
/// rather than omitting it from the schema is what makes the decision
/// auditable later — a migration would otherwise be needed the moment
/// it is enabled, and the refusal would have to be invented fresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApplyPolicy {
    /// Never apply. `update apply` is refused outright.
    Never,
    /// Apply only when an operator asks (the V0 default).
    OnRequest,
    /// Apply without being asked. **Not permitted in this release.**
    Auto,
}

impl ApplyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            ApplyPolicy::Never => "never",
            ApplyPolicy::OnRequest => "on_request",
            ApplyPolicy::Auto => "auto",
        }
    }

    /// Parse a persisted policy name. Round-trips with [`Self::as_str`].
    pub fn parse(s: &str) -> Result<Self, UpdateError> {
        match s.trim() {
            "never" => Ok(ApplyPolicy::Never),
            "on_request" => Ok(ApplyPolicy::OnRequest),
            "auto" => Ok(ApplyPolicy::Auto),
            other => Err(UpdateError::PolicyRefused(format!(
                "unknown apply policy '{other}' (expected never, on_request or auto)"
            ))),
        }
    }
}

impl std::fmt::Display for ApplyPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What this host is allowed to follow, persisted in
/// `host_update_policy` (migration `0033`).
///
/// This is host state, not a CLI flag. Before it existed, every
/// `update apply --channel X` was an independent decision, so nothing
/// stopped a cron line or a half-remembered runbook snippet from
/// pointing a host at a channel it was never meant to follow — the
/// host had no opinion of its own, it just did whatever the last
/// command said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostUpdatePolicy {
    /// Which channel this host follows.
    pub channel: UpdateChannel,
    /// Hold at exactly this version, or `None` to follow the channel.
    pub pinned_version: Option<String>,
    /// How new versions may be installed.
    pub apply_policy: ApplyPolicy,
    /// How often the scheduled check (phase 06.4) runs. Floor 1 h.
    pub check_interval_secs: u64,
    /// When this policy was last changed, unix seconds.
    pub updated_at: i64,
    /// Who changed it — the audit trail for the policy itself.
    pub updated_by: String,
}

impl Default for HostUpdatePolicy {
    fn default() -> Self {
        Self {
            channel: UpdateChannel::Stable,
            pinned_version: None,
            apply_policy: ApplyPolicy::OnRequest,
            check_interval_secs: 86_400,
            updated_at: 0,
            updated_by: "default".to_string(),
        }
    }
}

/// The floor for [`HostUpdatePolicy::check_interval_secs`].
///
/// Below this a scheduled check is a busy loop against the release
/// endpoint, not a health check.
pub const MIN_CHECK_INTERVAL_SECS: u64 = 3_600;

/// Why the host's own policy refused an apply.
///
/// Kept as a type rather than a string so the refusal is assertable in
/// tests without matching on prose, and so the CLI can attach the right
/// escape hatch (`--force`) to the right case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyViolation {
    /// The requested channel is not the one this host follows.
    WrongChannel { requested: UpdateChannel, host: UpdateChannel },
    /// The release is older than the pinned version. The pin is a
    /// floor: this host may move forward, but it is never moved
    /// backwards past a version it has already chosen to be at.
    NotPinned { requested: String, pinned: String },
    /// `apply_policy = never`: this host does not apply updates.
    ApplyNever,
    /// `apply_policy = auto`: parsed, stored, and refused (D5).
    AutoNotPermitted,
}

impl std::fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PolicyViolation::WrongChannel { requested, host } => write!(
                f,
                "this host follows channel '{host}', not '{requested}'; \
                 change it with `sovereign update policy set --channel {requested}` \
                 or override with --force"
            ),
            PolicyViolation::NotPinned { requested, pinned } => write!(
                f,
                "this host is pinned to {pinned}, and {requested} is older than \
                 that; the pin is a floor, so move it with \
                 `sovereign update pin <version>` or override with --force"
            ),
            PolicyViolation::ApplyNever => write!(
                f,
                "this host's apply_policy is 'never'; set it with \
                 `sovereign update policy set --apply-policy on_request` or \
                 override with --force"
            ),
            PolicyViolation::AutoNotPermitted => write!(
                f,
                "apply_policy 'auto' is not permitted in this release: the daemon \
                 never applies an update unattended (D5)"
            ),
        }
    }
}

impl HostUpdatePolicy {
    /// Whether this host admits applying `release_version` on
    /// `channel`.
    ///
    /// `force` bypasses the channel and pin checks — it is how an
    /// operator says "I know, do it anyway", and the caller is
    /// expected to have asked for an audit reason with it. It does
    /// **not** bypass `never` or `auto`: those are statements about
    /// what the host is allowed to do at all, not about one release.
    pub fn admit(
        &self,
        channel: UpdateChannel,
        release_version: &str,
        force: bool,
    ) -> Result<(), PolicyViolation> {
        // `auto` is refused before the force check on purpose: a
        // policy that is not implemented must not be routable around,
        // because there is nothing on the other side to route to.
        if self.apply_policy == ApplyPolicy::Auto {
            return Err(PolicyViolation::AutoNotPermitted);
        }
        if self.apply_policy == ApplyPolicy::Never {
            return Err(PolicyViolation::ApplyNever);
        }
        if force {
            return Ok(());
        }
        if channel != self.channel {
            return Err(PolicyViolation::WrongChannel {
                requested: channel,
                host: self.channel,
            });
        }
        if let Some(pinned) = self.pinned_version.as_deref() {
            // The pin is a **floor**, not a hold: the host may move
            // forward, but it is never moved backwards past a version
            // it has already decided to be at. Comparing as strings
            // would put `0.10.0` below `0.9.0`.
            let pinned_v = Version::parse(pinned).map_err(|_| PolicyViolation::NotPinned {
                requested: release_version.to_string(),
                pinned: pinned.to_string(),
            })?;
            let requested_v =
                Version::parse(release_version).map_err(|_| PolicyViolation::NotPinned {
                    requested: release_version.to_string(),
                    pinned: pinned.to_string(),
                })?;
            if requested_v < pinned_v {
                return Err(PolicyViolation::NotPinned {
                    requested: release_version.to_string(),
                    pinned: pinned.to_string(),
                });
            }
        }
        Ok(())
    }
}

/// The policy port: the host's update policy, read and written through
/// a port rather than a CLI-local config file.
///
/// It is deliberately *not* part of [`UpdatePort`]: `HttpUpdate` talks
/// to a release endpoint and knows nothing about this host, and a
/// policy that lived on the network port would move with the manifest
/// instead of staying with the machine.
#[async_trait]
pub trait UpdatePolicyPort: Send + Sync {
    /// The host's policy. A host that has never set one gets
    /// [`HostUpdatePolicy::default`] rather than an error: "no row yet"
    /// is a valid state, not a fault.
    async fn policy(&self) -> Result<HostUpdatePolicy, UpdateError>;

    /// Replace the host's policy. Creates the singleton row on first
    /// write; there is exactly one policy per host.
    async fn set_policy(&self, policy: &HostUpdatePolicy) -> Result<(), UpdateError>;
}

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("bad version string: {0}")]
    BadVersion(String),
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("binary at {0} is not a regular file")]
    NotAFile(String),
    #[error("could not read binary at {0}: {1}")]
    ReadFailed(String, String),
    #[error("backup directory is not writable: {0}")]
    BackupNotWritable(String),
    #[error("no previous version to roll back to")]
    NoPreviousVersion,
    #[error("network error: {0}")]
    Network(String),
    #[error("manifest parse error: {0}")]
    ManifestParse(String),
    #[error("unsupported target triple: {0}")]
    UnsupportedTriple(String),
    /// The release artifact carries no cosign signature/bundle. An
    /// unsigned update is never installed: the manifest endpoint is
    /// not a trust root on its own (W3).
    #[error("release artifact `{0}` is unsigned; refusing to install it")]
    UnsignedArtifact(String),
    /// The signature or bundle was present but cosign rejected it.
    #[error("signature verification failed: {0}")]
    SignatureInvalid(String),
    /// The verifier could not run at all (cosign missing, bad key
    /// path, ...). Fail closed: an unverifiable update is refused.
    #[error("signature verifier unavailable: {0}")]
    VerifierUnavailable(String),
    /// A pre-update snapshot was required but could not be written.
    #[error("pre-update snapshot failed: {0}")]
    Preflight(String),
    /// A channel name that is not one of `stable`/`rc`/`nightly`.
    #[error("unknown update channel: {0}")]
    UnknownChannel(String),
    /// The host's own policy refuses this apply: a channel it does not
    /// follow, or a version that is not the one it is pinned to. The
    /// string is the human-readable reason and is what the operator
    /// sees; it is never folded into a generic "apply failed".
    #[error("refused by host update policy: {0}")]
    PolicyRefused(String),
    /// `apply_policy = auto` is stored in the schema but not
    /// implemented (D5: manual apply only). Fail loudly rather than
    /// silently doing nothing — an unimplemented policy must not look
    /// like an idle one.
    #[error("apply_policy=auto is not permitted in this release; the daemon never applies an update unattended")]
    AutoApplyNotPermitted,
    /// The host's policy row could not be read or written. Distinct
    /// from [`Self::Network`] on purpose: a broken policy store is a
    /// local fault, and an operator should not go looking for a
    /// firewall rule because of it.
    #[error("update policy store failed: {0}")]
    PolicyStore(String),
}

/// The abstract interface for fetching and applying updates. The
/// in-tree `HttpUpdate` implementation is the V0 default; tests
/// inject a `MockUpdate` so they do not need a network.
#[async_trait]
pub trait UpdatePort: Send + Sync {
    /// The version of the currently running binary.
    async fn current_version(&self) -> Result<Version, UpdateError>;

    /// The latest release available for the given channel.
    async fn latest(&self, channel: UpdateChannel) -> Result<Release, UpdateError>;

    /// Fetch the binary for `target_triple` from `release` to `dest`.
    /// Returns the SHA-256 of the bytes that were written.
    async fn fetch(
        &self,
        release: &Release,
        target_triple: &str,
        dest: &Path,
    ) -> Result<Sha256, UpdateError>;

    /// Apply the binary at `new_binary` to the running installation.
    /// `current_binary` is the path of the running binary (the one
    /// we are updating in place). `backup_dir` is the directory the
    /// old binary is copied to. Returns the `UpdateRecord` that was
    /// written to the database.
    async fn apply(
        &self,
        new_binary: &Path,
        current_binary: &Path,
        backup_dir: &Path,
        release: &Release,
    ) -> Result<UpdateRecord, UpdateError>;

    /// Roll back to the previous binary per the given `UpdateRecord`.
    async fn rollback(&self, record: &UpdateRecord) -> Result<(), UpdateError>;
}

// --- tests -----------------------------------------------------------------
//
// The policy is a pure function of (host policy, requested channel,
// release version), so it is assertable here with no database, no
// network and no daemon — which is what makes it safe to put in front
// of the highest-privilege mutation the product performs.

#[cfg(test)]
mod policy_tests {
    use super::*;

    fn policy() -> HostUpdatePolicy {
        HostUpdatePolicy::default()
    }

    #[test]
    fn release_protocol_range_is_inclusive_and_rejects_inverted_ranges() {
        let mut release = Release {
            manifest_version: 1,
            version: "1.0.0".into(),
            channel: "stable".into(),
            released_at: String::new(),
            artifacts: Vec::new(),
            sbom_url: None,
            notes_url: None,
            protocol: 4,
            min_protocol: 2,
        };
        assert!(release.supports_protocol(2));
        assert!(release.supports_protocol(3));
        assert!(release.supports_protocol(4));
        assert!(!release.supports_protocol(1));
        assert!(!release.supports_protocol(5));

        release.min_protocol = 5;
        assert!(!release.supports_protocol(5), "an inverted range is invalid");
    }

    #[test]
    fn a_fresh_host_admits_a_stable_release() {
        assert_eq!(policy().admit(UpdateChannel::Stable, "9.9.9", false), Ok(()));
    }

    /// The 06.2 exit criterion: an `rc` host refuses `stable`.
    #[test]
    fn an_rc_host_refuses_a_stable_apply() {
        let host = HostUpdatePolicy {
            channel: UpdateChannel::Rc,
            ..HostUpdatePolicy::default()
        };
        let err = host.admit(UpdateChannel::Stable, "9.9.9", false).unwrap_err();
        assert_eq!(
            err,
            PolicyViolation::WrongChannel {
                requested: UpdateChannel::Stable,
                host: UpdateChannel::Rc,
            }
        );
        // ...and the message names the command that fixes it, because
        // a refusal an operator cannot act on is just an obstacle.
        let msg = err.to_string();
        assert!(msg.contains("policy set --channel stable"), "{msg}");
    }

    #[test]
    fn force_bypasses_the_channel_check() {
        let host = HostUpdatePolicy {
            channel: UpdateChannel::Rc,
            ..HostUpdatePolicy::default()
        };
        assert_eq!(host.admit(UpdateChannel::Stable, "9.9.9", true), Ok(()));
    }

    /// The pin is a floor: forward is fine, backwards is refused.
    #[test]
    fn a_pin_refuses_an_older_release_and_allows_a_newer_one() {
        let host = HostUpdatePolicy {
            pinned_version: Some("0.5.0".into()),
            ..HostUpdatePolicy::default()
        };
        assert_eq!(host.admit(UpdateChannel::Stable, "0.4.9", false), Err(
            PolicyViolation::NotPinned {
                requested: "0.4.9".into(),
                pinned: "0.5.0".into(),
            }
        ));
        assert_eq!(host.admit(UpdateChannel::Stable, "0.6.0", false), Ok(()));
        assert_eq!(host.admit(UpdateChannel::Stable, "0.5.0", false), Ok(()));
    }

    /// Comparing versions as strings would put `0.10.0` *below*
    /// `0.9.0`, so a host pinned to `0.9.0` would refuse the next
    /// minor release forever.
    #[test]
    fn a_pin_compares_versions_and_not_strings() {
        let host = HostUpdatePolicy {
            pinned_version: Some("0.9.0".into()),
            ..HostUpdatePolicy::default()
        };
        assert_eq!(
            host.admit(UpdateChannel::Stable, "0.10.0", false),
            Ok(()),
            "0.10.0 is newer than 0.9.0; a string comparison would refuse it"
        );
    }

    /// D5: the daemon never swaps its own binary unattended. `auto` is
    /// stored, parsed and **refused** — including under `--force`,
    /// because there is no implemented behaviour for force to route
    /// around to.
    #[test]
    fn auto_is_refused_even_with_force() {
        let host = HostUpdatePolicy {
            apply_policy: ApplyPolicy::Auto,
            ..HostUpdatePolicy::default()
        };
        assert_eq!(
            host.admit(UpdateChannel::Stable, "9.9.9", false),
            Err(PolicyViolation::AutoNotPermitted)
        );
        assert_eq!(
            host.admit(UpdateChannel::Stable, "9.9.9", true),
            Err(PolicyViolation::AutoNotPermitted),
            "an unimplemented policy must not be routable around"
        );
    }

    /// `never` is a statement about the host, not about one release,
    /// so `--force` does not override it either.
    #[test]
    fn never_is_refused_even_with_force() {
        let host = HostUpdatePolicy {
            apply_policy: ApplyPolicy::Never,
            ..HostUpdatePolicy::default()
        };
        assert_eq!(
            host.admit(UpdateChannel::Stable, "9.9.9", true),
            Err(PolicyViolation::ApplyNever)
        );
    }

    #[test]
    fn force_does_not_override_a_pin_it_overrides_the_direction() {
        let host = HostUpdatePolicy {
            pinned_version: Some("0.5.0".into()),
            ..HostUpdatePolicy::default()
        };
        assert_eq!(host.admit(UpdateChannel::Stable, "0.4.0", true), Ok(()));
    }

    // --- parsing round-trips -------------------------------------------------

    #[test]
    fn channel_names_round_trip() {
        for c in [UpdateChannel::Stable, UpdateChannel::Rc, UpdateChannel::Nightly] {
            assert_eq!(UpdateChannel::parse(c.as_str()).unwrap(), c);
        }
    }

    /// A channel the schema's CHECK would reject is refused on the way
    /// back in too — a policy row that cannot be interpreted must not
    /// silently become `stable`.
    #[test]
    fn an_unknown_channel_is_refused_not_defaulted() {
        assert!(matches!(
            UpdateChannel::parse("beta"),
            Err(UpdateError::UnknownChannel(_))
        ));
    }

    #[test]
    fn apply_policy_names_round_trip() {
        for p in [
            ApplyPolicy::Never,
            ApplyPolicy::OnRequest,
            ApplyPolicy::Auto,
        ] {
            assert_eq!(ApplyPolicy::parse(p.as_str()).unwrap(), p);
        }
        assert!(ApplyPolicy::parse("sometimes").is_err());
    }

    #[test]
    fn the_default_policy_is_the_one_the_schema_defaults_to() {
        let d = HostUpdatePolicy::default();
        assert_eq!(d.channel, UpdateChannel::Stable);
        assert_eq!(d.apply_policy, ApplyPolicy::OnRequest);
        assert_eq!(d.pinned_version, None, "a fresh host follows its channel");
        assert_eq!(d.check_interval_secs, 86_400, "the documented 24 h default");
        assert!(
            d.check_interval_secs >= MIN_CHECK_INTERVAL_SECS,
            "the default must already respect the floor"
        );
    }
}
