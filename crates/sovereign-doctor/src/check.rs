use async_trait::async_trait;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;

/// The diagnostic category. The 6 V0 categories are `System`, `Binary`,
/// `Storage`, `Runtime`, `Proxy`, and `Secrets`. The remaining
/// categories are V1+ but the enum is exhaustive so future code does
/// not have to thread an `Option<CheckCategory>` everywhere.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Hash)]
pub enum CheckCategory {
    System,
    Binary,
    Storage,
    Runtime,
    Proxy,
    Secrets,
    Backup,
    Network,
    Agents,
    Observability,
    Security,
    Sovereignty,
    Performance,
    Cost,
}

impl CheckCategory {
    /// Stable, machine-friendly name.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckCategory::System => "system",
            CheckCategory::Binary => "binary",
            CheckCategory::Storage => "storage",
            CheckCategory::Runtime => "runtime",
            CheckCategory::Proxy => "proxy",
            CheckCategory::Secrets => "secrets",
            CheckCategory::Backup => "backup",
            CheckCategory::Network => "network",
            CheckCategory::Agents => "agents",
            CheckCategory::Observability => "observability",
            CheckCategory::Security => "security",
            CheckCategory::Sovereignty => "sovereignty",
            CheckCategory::Performance => "performance",
            CheckCategory::Cost => "cost",
        }
    }
}

impl std::fmt::Display for CheckCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The outcome of a single check. `Skip` is used when a check is
/// not applicable on the current platform (e.g. a Linux-only check
/// on Windows); it is never counted as `Fail` for exit-code purposes.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Hash)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    /// CLI exit-code weight: 0 = pass, 1 = warn, 2 = fail, 0 = skip.
    pub fn exit_weight(self) -> u8 {
        match self {
            CheckStatus::Pass | CheckStatus::Skip => 0,
            CheckStatus::Warn => 1,
            CheckStatus::Fail => 2,
        }
    }

    /// One-character glyph for the CLI summary.
    pub fn glyph(self) -> &'static str {
        match self {
            CheckStatus::Pass => "OK",
            CheckStatus::Warn => "WN",
            CheckStatus::Fail => "FL",
            CheckStatus::Skip => "--",
        }
    }
}

/// The shared inputs a check needs.
///
/// `data_dir` is the operator's `/var/lib/sovereign` (or override);
/// `binary_path` is the path to the running `sovereign` binary;
/// the rest are cheap to construct in tests.
#[derive(Clone)]
pub struct CheckContext {
    pub data_dir: PathBuf,
    pub binary_path: PathBuf,
    pub binary_version: &'static str,
    pub db_filename: &'static str,
    pub master_key_filename: &'static str,
    /// The **absolute path** of the master key file.
    ///
    /// This is a separate field rather than being derived from
    /// `data_dir` + `master_key_filename` because the two are not the
    /// same thing: `sovereign login` writes the key to a
    /// platform-specific path (`SOVEREIGN_MASTER_KEY_PATH`, or the
    /// per-user data dir off Linux), while `data_dir` is where the
    /// SQLite database lives. When they diverge — which is the normal
    /// case on macOS and Windows, and whenever the operator sets
    /// `SOVEREIGN_MASTER_KEY_PATH` — the derived path names a file
    /// that does not exist, and the doctor reports
    /// `master_key_present` as a hard `Fail` on a correctly
    /// provisioned host.
    pub master_key_path: PathBuf,
    pub docker_socket: PathBuf,
    pub caddy_admin: String,
    pub caddy_binary: PathBuf,
    pub caddy_config: PathBuf,
    /// The directory certbot keeps the issued certificates in.
    ///
    /// The path is a context field rather than a constant so the
    /// certificate checks can be pointed at a fixture. A check that
    /// can only ever read `/etc/letsencrypt/live` cannot be tested.
    pub letsencrypt_live_dir: PathBuf,
    /// The directory certbot keeps its renewal configurations in.
    pub letsencrypt_renewal_dir: PathBuf,
    /// The path of the Sovereign renewal timer unit.
    pub le_timer_unit: PathBuf,
    /// Whether the Let's Encrypt checks apply to this host.
    ///
    /// The flow is a Linux concern — it drives certbot and systemd —
    /// so on another platform the checks skip rather than report a
    /// false failure ("no renewal timer" on a host that has no
    /// systemd).
    ///
    /// It is a context field rather than a hard-coded platform test
    /// so the checks can be pointed at a fixture and actually run.
    pub le_enabled: bool,
    pub runtime: Option<Arc<dyn sovereign_core::ports::RuntimePort>>,
}

impl CheckContext {
    /// Build a context with sensible V0 defaults; tests can override
    /// individual fields by mutating the struct.
    pub fn for_tests(data_dir: PathBuf, binary_path: PathBuf) -> Self {
        let master_key_path = data_dir.join("master.key");
        Self {
            data_dir,
            binary_path,
            binary_version: env!("CARGO_PKG_VERSION"),
            db_filename: "sovereign.db",
            master_key_filename: "master.key",
            master_key_path,
            docker_socket: PathBuf::from("/var/run/docker.sock"),
            caddy_admin: "http://127.0.0.1:2019".into(),
            caddy_binary: PathBuf::from("caddy"),
            caddy_config: PathBuf::from("/etc/caddy/Caddyfile"),
            letsencrypt_live_dir: PathBuf::from("/etc/letsencrypt/live"),
            letsencrypt_renewal_dir: PathBuf::from("/etc/letsencrypt/renewal"),
            le_timer_unit: PathBuf::from("/etc/systemd/system/sovereign-le-renew.timer"),
            // The tests point the Let's Encrypt checks at a fixture,
            // so they run.
            le_enabled: true,
            runtime: None,
        }
    }
}

/// The result of a single check.
pub struct CheckResult {
    pub status: CheckStatus,
    pub message: String,
    pub suggestion: Option<String>,
    /// Optional auto-fix the operator can opt into with `sovereign doctor --fix`.
    pub fix: Option<Box<dyn crate::fix::DoctorFix>>,
}

impl CheckResult {
    pub fn pass(message: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Pass,
            message: message.into(),
            suggestion: None,
            fix: None,
        }
    }

    pub fn warn(message: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Warn,
            message: message.into(),
            suggestion: None,
            fix: None,
        }
    }

    pub fn fail(message: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Fail,
            message: message.into(),
            suggestion: None,
            fix: None,
        }
    }

    pub fn skip(message: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Skip,
            message: message.into(),
            suggestion: None,
            fix: None,
        }
    }

    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    pub fn with_fix(mut self, fix: Box<dyn crate::fix::DoctorFix>) -> Self {
        self.fix = Some(fix);
        self
    }
}

/// A single diagnostic check.
#[async_trait]
pub trait Check: Send + Sync {
    fn name(&self) -> &'static str;
    fn category(&self) -> CheckCategory;
    async fn run(&self, ctx: &CheckContext) -> CheckResult;
}
