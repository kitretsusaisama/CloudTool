use std::fmt;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Minimum memory hard cap allowed: 1 MiB (1,048,576 bytes).
pub const MIN_MEMORY_BYTES: u64 = 1_048_576;

/// CPU quota representing fractional or multiple CPU cores.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct CpuQuota(pub f64);

impl CpuQuota {
    /// Create a validated `CpuQuota`. Cores must be strictly positive and finite.
    pub fn from_cores(cores: f64) -> Result<Self, String> {
        if !cores.is_finite() || cores <= 0.0 {
            return Err(format!("cpu quota must be > 0.0, got {cores}"));
        }
        Ok(Self(cores))
    }

    /// Number of CPU cores.
    pub fn cores(&self) -> f64 {
        self.0
    }

    /// Docker `NanoCpus` equivalent (1 core = 1,000,000,000 nanoseconds/second).
    pub fn as_nanos(&self) -> i64 {
        (self.0 * 1_000_000_000.0).round() as i64
    }

    /// systemd `CPUQuota=` percent (1 core = 100%).
    pub fn as_percent(&self) -> u32 {
        (self.0 * 100.0).round() as u32
    }

    /// Parse a string such as "1.5", "1.5 cores", "500m", or "2".
    pub fn parse(s: &str) -> Result<Self, String> {
        let trimmed = s.trim().to_lowercase();
        let stripped = trimmed
            .strip_suffix("cores")
            .or_else(|| trimmed.strip_suffix("core"))
            .unwrap_or(&trimmed)
            .trim();

        if let Some(m) = stripped.strip_suffix('m') {
            let millis: f64 = m
                .trim()
                .parse()
                .map_err(|_| format!("invalid cpu millicore format: '{s}'"))?;
            return Self::from_cores(millis / 1000.0);
        }

        let cores: f64 = stripped
            .parse()
            .map_err(|_| format!("invalid cpu quota format: '{s}'"))?;
        Self::from_cores(cores)
    }
}

impl fmt::Display for CpuQuota {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if (self.0 - 1.0).abs() < f64::EPSILON {
            write!(f, "1 core")
        } else {
            write!(f, "{} cores", self.0)
        }
    }
}

impl FromStr for CpuQuota {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Memory size in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ByteSize(pub u64);

impl ByteSize {
    /// Create a validated `ByteSize`. Must be at least 1 MiB (1,048,576 bytes).
    pub fn from_bytes(bytes: u64) -> Result<Self, String> {
        if bytes < MIN_MEMORY_BYTES {
            return Err(format!(
                "memory must be at least 1 MiB ({MIN_MEMORY_BYTES} bytes), got {bytes}"
            ));
        }
        Ok(Self(bytes))
    }

    /// Number of bytes.
    pub fn as_bytes(&self) -> u64 {
        self.0
    }

    /// Number of MiB.
    pub fn as_mib(&self) -> u64 {
        self.0 / (1024 * 1024)
    }

    /// Parse strings like "64M", "64MiB", "1G", "1GiB", "1048576".
    pub fn parse(s: &str) -> Result<Self, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("empty memory string".to_string());
        }

        let lower = trimmed.to_lowercase();
        let (num_str, multiplier) = if lower.ends_with("tib") || lower.ends_with("tb") {
            let end = if lower.ends_with("tib") { 3 } else { 2 };
            (&trimmed[..trimmed.len() - end], 1024u64 * 1024 * 1024 * 1024)
        } else if lower.ends_with('t') {
            (&trimmed[..trimmed.len() - 1], 1024u64 * 1024 * 1024 * 1024)
        } else if lower.ends_with("gib") || lower.ends_with("gb") {
            let end = if lower.ends_with("gib") { 3 } else { 2 };
            (&trimmed[..trimmed.len() - end], 1024u64 * 1024 * 1024)
        } else if lower.ends_with('g') {
            (&trimmed[..trimmed.len() - 1], 1024u64 * 1024 * 1024)
        } else if lower.ends_with("mib") || lower.ends_with("mb") {
            let end = if lower.ends_with("mib") { 3 } else { 2 };
            (&trimmed[..trimmed.len() - end], 1024u64 * 1024)
        } else if lower.ends_with('m') {
            (&trimmed[..trimmed.len() - 1], 1024u64 * 1024)
        } else if lower.ends_with("kib") || lower.ends_with("kb") {
            let end = if lower.ends_with("kib") { 3 } else { 2 };
            (&trimmed[..trimmed.len() - end], 1024u64)
        } else if lower.ends_with('k') {
            (&trimmed[..trimmed.len() - 1], 1024u64)
        } else if lower.ends_with('b') {
            (&trimmed[..trimmed.len() - 1], 1u64)
        } else {
            (trimmed, 1u64)
        };

        let num: f64 = num_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid memory number: '{s}'"))?;
        let bytes = (num * (multiplier as f64)).round() as u64;
        Self::from_bytes(bytes)
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        if b >= 1024 * 1024 * 1024 && b % (1024 * 1024 * 1024) == 0 {
            write!(f, "{}GiB", b / (1024 * 1024 * 1024))
        } else if b >= 1024 * 1024 && b % (1024 * 1024) == 0 {
            write!(f, "{}MiB", b / (1024 * 1024))
        } else {
            write!(f, "{}B", b)
        }
    }
}

impl FromStr for ByteSize {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// User namespace mapping mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UsernsMode {
    /// Host user namespace (default).
    #[default]
    Host,
    /// Remap user namespace.
    Remap,
}

impl UsernsMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Remap => "remap",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "host" => Ok(Self::Host),
            "remap" => Ok(Self::Remap),
            other => Err(format!(
                "invalid userns mode '{other}': expected 'host' or 'remap'"
            )),
        }
    }
}

impl fmt::Display for UsernsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Outbound egress rule specifying allowed CIDR and optional port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressRule {
    pub cidr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// Workload network policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum NetworkPolicy {
    /// No external egress, isolated bridge network.
    #[default]
    Isolated,
    /// Egress allowed to specific CIDRs/ports.
    Egress { allow: Vec<EgressRule> },
}

impl NetworkPolicy {
    pub fn is_isolated(&self) -> bool {
        matches!(self, Self::Isolated)
    }
}

/// Port publishing and bind policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PortPolicy {
    /// No exposed/allowlisted ports.
    #[default]
    None,
    /// Specific allowed ports.
    Allowlist(Vec<u16>),
}

impl PortPolicy {
    /// Check whether a given port is allowed under this policy.
    pub fn is_port_allowed(&self, port: u16) -> bool {
        match self {
            Self::None => false,
            Self::Allowlist(ports) => ports.contains(&port),
        }
    }
}

/// A volume or bind mount specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    /// Source path on the host, validated to be under the app's data root.
    #[serde(alias = "host_path")]
    pub source: String,
    /// Target path inside the container / unit.
    #[serde(alias = "container_path")]
    pub target: String,
    /// Mount as read-only.
    #[serde(default)]
    pub read_only: bool,
}

impl MountSpec {
    pub fn new(source: impl Into<String>, target: impl Into<String>, read_only: bool) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            read_only,
        }
    }

    /// Accessor for host path for backwards compatibility.
    pub fn host_path(&self) -> &str {
        &self.source
    }

    /// Accessor for container target path for backwards compatibility.
    pub fn container_path(&self) -> &str {
        &self.target
    }

    /// Validate that the host source path does not traverse out of the app's data directory.
    pub fn validate_source(&self, app_name: &str) -> Result<(), String> {
        let p = Path::new(&self.source);

        // Disallow directory traversal components
        for comp in p.components() {
            if matches!(comp, std::path::Component::ParentDir) {
                return Err(format!(
                    "mount source '{}' must not contain '..' traversal",
                    self.source
                ));
            }
        }

        let s = self.source.replace('\\', "/");

        // System directories that must never be mounted
        let forbidden_prefixes = [
            "/etc", "/usr", "/root", "/sys", "/proc", "/dev", "/boot", "/bin", "/sbin", "/lib",
            "/lib64", "/var/run",
        ];
        for forbidden in forbidden_prefixes {
            if s == forbidden || s.starts_with(&format!("{forbidden}/")) {
                return Err(format!(
                    "mount source '{}' is a forbidden system path",
                    self.source
                ));
            }
        }

        // If source is absolute, verify it resides in the app data root
        if s.starts_with('/') {
            let allowed_roots = [
                format!("/opt/sovereign/apps/{app_name}"),
                format!("/var/lib/sovereign/apps/{app_name}"),
                format!("/var/lib/sovereign/data/{app_name}"),
            ];
            let is_under_allowed = allowed_roots
                .iter()
                .any(|root| s == *root || s.starts_with(&format!("{root}/")));

            if !is_under_allowed {
                return Err(format!(
                    "mount source '{}' must reside under app data root '/opt/sovereign/apps/{app_name}'",
                    self.source
                ));
            }
        }

        // Target path must be absolute and non-empty
        let t = self.target.replace('\\', "/");
        if !t.starts_with('/') {
            return Err(format!(
                "mount target '{}' must be an absolute path starting with '/'",
                self.target
            ));
        }

        Ok(())
    }
}

/// Unified runtime configuration for both container and native workloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppRuntimeConfig {
    /// CPU limit (e.g. 1.5 cores).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_quota: Option<CpuQuota>,

    /// Memory limit hard cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<ByteSize>,

    /// Maximum task/PID limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_max: Option<u32>,

    /// Network egress policy (default: Isolated).
    #[serde(default)]
    pub network: NetworkPolicy,

    /// Workload port publishing policy (default: None).
    #[serde(default)]
    pub ports: PortPolicy,

    /// User namespace mode (default: Host).
    #[serde(default)]
    pub userns: UsernsMode,

    /// Read-only root filesystem.
    #[serde(default)]
    pub read_only_root: bool,

    /// Declared volume/bind mounts.
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
}

impl Default for AppRuntimeConfig {
    fn default() -> Self {
        Self {
            cpu_quota: None,
            memory_max: None,
            pids_max: None,
            network: NetworkPolicy::Isolated,
            ports: PortPolicy::None,
            userns: UsernsMode::Host,
            read_only_root: false,
            mounts: Vec::new(),
        }
    }
}

impl AppRuntimeConfig {
    /// Validate all runtime configuration values and mount paths.
    pub fn validate(&self, app_name: &str) -> Result<(), String> {
        if let Some(quota) = self.cpu_quota {
            if quota.0 <= 0.0 || !quota.0.is_finite() {
                return Err(format!("cpu quota must be > 0.0, got {}", quota.0));
            }
        }
        if let Some(mem) = self.memory_max {
            if mem.0 < MIN_MEMORY_BYTES {
                return Err(format!(
                    "memory_max must be >= {MIN_MEMORY_BYTES} bytes, got {}",
                    mem.0
                ));
            }
        }
        if let Some(pids) = self.pids_max {
            if pids < 1 {
                return Err("pids_max must be >= 1".to_string());
            }
        }
        for mount in &self.mounts {
            mount.validate_source(app_name)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cpu_quotas() {
        assert_eq!(CpuQuota::parse("1.5").unwrap().cores(), 1.5);
        assert_eq!(CpuQuota::parse("2 cores").unwrap().cores(), 2.0);
        assert_eq!(CpuQuota::parse("500m").unwrap().cores(), 0.5);
        assert_eq!(CpuQuota::parse("1500m").unwrap().cores(), 1.5);
        assert!(CpuQuota::parse("0").is_err());
        assert!(CpuQuota::parse("-1").is_err());
        assert!(CpuQuota::parse("bad").is_err());
    }

    #[test]
    fn parse_byte_sizes() {
        assert_eq!(ByteSize::parse("64M").unwrap().as_mib(), 64);
        assert_eq!(ByteSize::parse("64MiB").unwrap().as_mib(), 64);
        assert_eq!(ByteSize::parse("1G").unwrap().as_mib(), 1024);
        assert_eq!(ByteSize::parse("1GiB").unwrap().as_mib(), 1024);
        assert_eq!(ByteSize::parse("1048576").unwrap().as_bytes(), 1048576);
        assert!(ByteSize::parse("512k").is_err()); // below 1 MiB minimum
        assert!(ByteSize::parse("0").is_err());
        assert!(ByteSize::parse("invalid").is_err());
    }

    #[test]
    fn mount_source_validation() {
        let valid_relative = MountSpec::new("data/storage", "/app/data", false);
        assert!(valid_relative.validate_source("testapp").is_ok());

        let valid_absolute = MountSpec::new("/opt/sovereign/apps/testapp/data", "/app/data", false);
        assert!(valid_absolute.validate_source("testapp").is_ok());

        let invalid_traversal = MountSpec::new("../etc/passwd", "/app/data", false);
        assert!(invalid_traversal.validate_source("testapp").is_err());

        let invalid_system = MountSpec::new("/etc/shadow", "/app/data", false);
        assert!(invalid_system.validate_source("testapp").is_err());

        let invalid_root = MountSpec::new("/root/.ssh", "/app/data", false);
        assert!(invalid_root.validate_source("testapp").is_err());

        let invalid_other_app = MountSpec::new("/opt/sovereign/apps/otherapp/data", "/app/data", false);
        assert!(invalid_other_app.validate_source("testapp").is_err());
    }
}

