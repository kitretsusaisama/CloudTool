use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

/// Immutable image identity admitted to the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImagePin {
    /// Canonical OCI reference ending in `@sha256:<64 hex characters>`.
    pub reference: String,
    /// SHA-256 digest of the platform manifest.
    pub manifest_digest: String,
    /// OCI operating system, normally `linux`.
    pub os: String,
    /// OCI architecture, for example `amd64` or `arm64`.
    pub architecture: String,
}

/// Process configuration inside a workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessSpec {
    /// Image entrypoint; must be non-empty.
    pub entrypoint: Vec<String>,
    /// Arguments appended to entrypoint.
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional working directory inside rootfs.
    pub working_directory: Option<String>,
    /// UID inside the workload user namespace.
    pub uid: u32,
    /// GID inside the workload user namespace.
    pub gid: u32,
}

/// Environment value source. Secret values are referenced, never embedded in
/// this JSON protocol; a later FD-passing secret channel will deliver bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", content = "value", rename_all = "snake_case")]
pub enum EnvironmentSource {
    /// Non-sensitive literal configuration value.
    Literal(String),
    /// Versioned secret reference resolved outside the public JSON request.
    Secret {
        /// Secret identifier in Sovereign's secret store.
        secret_id: Uuid,
        /// Immutable secret version.
        version: u64,
    },
}

/// One environment variable declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentVariable {
    /// POSIX environment variable name.
    pub name: String,
    /// Literal or immutable secret reference.
    pub value: EnvironmentSource,
}

/// Logical I/O budget for a workload. Device major/minor numbers are deliberately
/// absent: the privileged runtime resolves the workload's actual backing block
/// devices from its admitted mounts and applies this budget to those devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IoBudget {
    /// Maximum read throughput in bytes per second.
    pub read_bytes_per_second: Option<u64>,
    /// Maximum write throughput in bytes per second.
    pub write_bytes_per_second: Option<u64>,
    /// Maximum read operations per second.
    pub read_iops: Option<u64>,
    /// Maximum write operations per second.
    pub write_iops: Option<u64>,
}

impl IoBudget {
    /// Validate that the budget contains at least one positive finite limit.
    pub fn validate(&self) -> Result<(), String> {
        let values = [self.read_bytes_per_second, self.write_bytes_per_second, self.read_iops, self.write_iops];
        if values.iter().all(Option::is_none) {
            return Err("I/O budget must contain at least one finite limit".into());
        }
        if values.iter().flatten().any(|value| *value == 0) {
            return Err("I/O budget values must be greater than zero".into());
        }
        if values.iter().flatten().any(|value| *value > (1u64 << 60)) {
            return Err("I/O budget value exceeds the supported bound".into());
        }
        Ok(())
    }
}

/// Resource limits applied before the workload process is released.
///
/// Newly added fields have serde defaults so previously persisted v1 workload
/// documents remain readable. The runtime still validates the complete result
/// before creating any kernel resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// Hard memory limit in bytes. `None` is represented for compatibility but rejected by workload v1 admission.
    pub memory_max_bytes: Option<u64>,
    /// Reclaim/throttling threshold in bytes, must not exceed hard limit.
    pub memory_high_bytes: Option<u64>,
    /// Maximum swap usage in bytes. Defaults to zero for deterministic isolation.
    #[serde(default = "default_memory_swap_max_bytes")]
    pub memory_swap_max_bytes: Option<u64>,
    /// CPU quota in microseconds per period. `None` is rejected by workload v1 admission.
    pub cpu_quota_us: Option<u64>,
    /// CPU period in microseconds.
    pub cpu_period_us: u64,
    /// cgroup v2 CPU weight, 1 through 10000.
    pub cpu_weight: u16,
    /// Maximum number of tasks in the workload cgroup. `None` is rejected by workload v1 admission.
    pub pids_max: Option<u32>,
    /// Logical I/O budget; physical devices are resolved by trusted runtime code.
    #[serde(default)]
    pub io_budget: Option<IoBudget>,
    /// cgroup v2 I/O weight, 1 through 10000, when the io controller is enabled.
    #[serde(default = "default_io_weight")]
    pub io_weight: u16,
}

fn default_memory_swap_max_bytes() -> Option<u64> { Some(0) }
fn default_io_weight() -> u16 { 100 }

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            memory_max_bytes: Some(512 * 1024 * 1024),
            memory_high_bytes: Some(384 * 1024 * 1024),
            memory_swap_max_bytes: Some(0),
            cpu_quota_us: Some(100_000),
            cpu_period_us: 100_000,
            cpu_weight: 100,
            pids_max: Some(256),
            io_budget: None,
            io_weight: 100,
        }
    }
}

/// Isolation backend selected for a workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationClass {
    /// Host-kernel namespaces, cgroups, seccomp and LSM controls.
    HostKernelNamespace,
    /// gVisor application-kernel boundary.
    Gvisor,
    /// Hardware-virtualized microVM boundary.
    MicroVm,
}

/// Security requirements that must be enforced by the selected runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolationRequirements {
    /// Selected isolation implementation.
    pub class: IsolationClass,
    /// Require a remapped user namespace.
    pub require_user_namespace: bool,
    /// Require `PR_SET_NO_NEW_PRIVS` before exec.
    pub no_new_privileges: bool,
    /// Require an allowlisted seccomp policy.
    pub require_seccomp: bool,
    /// Require read-only root filesystem.
    pub read_only_rootfs: bool,
    /// Capabilities that policy explicitly permits; empty is safest default.
    #[serde(default)]
    pub permitted_capabilities: Vec<String>,
}

/// Source of a workload mount. Arbitrary host paths are intentionally absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum MountSource {
    /// Sovereign-managed persistent volume.
    Volume {
        /// Volume identifier resolved by the broker through a trusted registry.
        volume_id: Uuid,
    },
    /// Bounded ephemeral tmpfs.
    Tmpfs {
        /// Maximum bytes.
        size_bytes: u64,
    },
}

/// Mount requested inside the container filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadMount {
    /// Source handle.
    pub source: MountSource,
    /// Absolute normalized target path inside rootfs.
    pub target: String,
    /// Mount read-only.
    pub read_only: bool,
}

/// Filesystem policy for the workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesystemSpec {
    /// Require a read-only image root.
    pub read_only_rootfs: bool,
    /// Application writable mounts only.
    #[serde(default)]
    pub mounts: Vec<WorkloadMount>,
    /// Whether to expose a private `/tmp` tmpfs.
    pub private_tmp: bool,
}

/// Workload networking mode; host networking is deliberately not expressible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    /// No network interface or external connectivity.
    Isolated,
    /// Workload-specific managed bridge.
    ManagedBridge,
}

/// An outbound destination rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressRule {
    /// IPv4 or IPv6 CIDR.
    pub cidr: String,
    /// Optional destination port; `None` means all ports in the CIDR.
    pub port: Option<u16>,
}

/// Published TCP/UDP port request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedPort {
    /// Port inside the workload.
    pub container_port: u16,
    /// TCP or UDP.
    pub protocol: TransportProtocol,
}

/// Supported transport protocol for published ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportProtocol {
    /// Transmission Control Protocol.
    Tcp,
    /// User Datagram Protocol.
    Udp,
}

/// Network restrictions for the workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSpec {
    /// Workload network mode.
    pub mode: NetworkMode,
    /// Explicit egress allowlist; empty means deny all egress.
    #[serde(default)]
    pub egress_allow: Vec<EgressRule>,
    /// Ports that Sovereign's ingress controller may publish.
    #[serde(default)]
    pub published_ports: Vec<PublishedPort>,
}

/// Restart behavior after workload exit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", content = "max_retries", rename_all = "snake_case")]
pub enum RestartPolicy {
    /// Never restart automatically.
    Never,
    /// Restart after any exit.
    Always,
    /// Restart only after non-zero exit, optionally bounded.
    OnFailure(Option<u32>),
}

/// Complete, versioned workload contract owned by Sovereign.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadSpec {
    /// Contract version, currently `v1`.
    pub schema_version: String,
    /// Stable workload id.
    pub workload_id: Uuid,
    /// Tenant owning the workload.
    pub tenant_id: Uuid,
    /// Sovereign application id.
    pub app_id: Uuid,
    /// Deployment/release id.
    pub deployment_id: Uuid,
    /// Immutable image identity.
    pub image: ImagePin,
    /// Process configuration.
    pub process: ProcessSpec,
    /// Environment declarations.
    #[serde(default)]
    pub environment: Vec<EnvironmentVariable>,
    /// Resource limits.
    pub resources: ResourceLimits,
    /// Isolation requirements.
    pub isolation: IsolationRequirements,
    /// Filesystem policy.
    pub filesystem: FilesystemSpec,
    /// Network policy.
    pub network: NetworkSpec,
    /// Restart policy.
    pub restart: RestartPolicy,
}

impl WorkloadSpec {
    /// Validate all portable invariants before a host-specific admission check.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.schema_version != "v1" {
            errors.push("schema_version must be 'v1'".into());
        }
        for (name, id) in [
            ("workload_id", self.workload_id),
            ("tenant_id", self.tenant_id),
            ("app_id", self.app_id),
            ("deployment_id", self.deployment_id),
        ] {
            if id.is_nil() { errors.push(format!("{name} must not be nil")); }
        }
        if !valid_sha256_digest(&self.image.manifest_digest) {
            errors.push("image.manifest_digest must be a sha256 digest".into());
        }
        if !self.image.reference.ends_with(&format!("@{}", self.image.manifest_digest))
            || self.image.reference.split('@').next().is_none_or(str::is_empty)
            || self.image.reference.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
        {
            errors.push("image.reference must be a non-empty OCI reference pinned to image.manifest_digest".into());
        }
        if self.image.os != "linux" {
            errors.push("only linux OCI images are supported by this runtime contract".into());
        }
        if self.image.architecture.is_empty() || !self.image.architecture.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            errors.push("image.architecture is invalid".into());
        }
        if self.process.entrypoint.is_empty() || self.process.entrypoint[0].is_empty() {
            errors.push("process.entrypoint must contain a non-empty executable".into());
        }
        if self.process.entrypoint.len() + self.process.args.len() > 256 {
            errors.push("process argv exceeds 256 elements".into());
        }
        let argv_bytes: usize = self.process.entrypoint.iter().chain(self.process.args.iter()).map(String::len).sum();
        if self.process.entrypoint.iter().chain(self.process.args.iter()).any(|s| s.len() > 32 * 1024 || s.contains('\0')) {
            errors.push("process argv element exceeds 32 KiB or contains NUL".into());
        }
        if argv_bytes > 256 * 1024 {
            errors.push("aggregate process argv exceeds 256 KiB".into());
        }
        if let Some(path) = &self.process.working_directory {
            validate_container_path(path, "process.working_directory", &mut errors);
        }
        if self.resources.memory_max_bytes.is_none() {
            errors.push("memory_max_bytes must be set; unbounded tenant memory is not admitted".into());
        }
        if self.resources.pids_max.is_none() {
            errors.push("pids_max must be set; unbounded task creation is not admitted".into());
        }
        if self.resources.cpu_quota_us.is_none() {
            errors.push("cpu_quota_us must be set; unbounded tenant CPU is not admitted".into());
        }
        if self.resources.memory_max_bytes.is_some_and(|n| !(1024 * 1024..=(1u64 << 60)).contains(&n)) {
            errors.push("memory_max_bytes must be between 1 MiB and 1 EiB".into());
        }
        if self.resources.memory_swap_max_bytes.is_none() {
            errors.push("memory_swap_max_bytes must be bounded for workload v1".into());
        }
        if let (Some(high), Some(max)) = (self.resources.memory_high_bytes, self.resources.memory_max_bytes) {
            if !(1024 * 1024..=max).contains(&high) {
                errors.push("memory_high_bytes must be between 1 MiB and memory_max_bytes when configured".into());
            }
        }
        if self.resources.memory_swap_max_bytes.is_some_and(|n| n > (1u64 << 60)) {
            errors.push("memory_swap_max_bytes exceeds the supported bound".into());
        }
        if !(1..=10_000).contains(&self.resources.io_weight) {
            errors.push("io_weight must be between 1 and 10000".into());
        }
        if let Some(budget) = &self.resources.io_budget {
            if let Err(error) = budget.validate() { errors.push(format!("io_budget: {error}")); }
        }
        if self.resources.cpu_period_us < 1_000 || self.resources.cpu_period_us > 1_000_000 {
            errors.push("cpu_period_us must be between 1000 and 1000000".into());
        }
        if self.resources.cpu_quota_us.is_some_and(|q| q == 0 || q > 1_000_000_000) {
            errors.push("cpu_quota_us must be between 1 and 1000000000".into());
        }
        if !(1..=10_000).contains(&self.resources.cpu_weight) {
            errors.push("cpu_weight must be between 1 and 10000".into());
        }
        if self.resources.pids_max.is_some_and(|n| n == 0) {
            errors.push("pids_max must be greater than zero".into());
        }
        if self.resources.pids_max.is_some_and(|n| n > 1_000_000) {
            errors.push("pids_max exceeds the v1 contract hard ceiling of 1000000".into());
        }
        if !self.isolation.no_new_privileges {
            errors.push("no_new_privileges is mandatory for workload v1".into());
        }
        if !self.isolation.require_user_namespace {
            errors.push("user namespace remapping is mandatory for workload v1".into());
        }
        if self.isolation.class == IsolationClass::HostKernelNamespace && !self.isolation.require_seccomp {
            errors.push("seccomp is mandatory for host-kernel namespace isolation".into());
        }
        let mut env_names = std::collections::BTreeSet::new();
        let mut environment_bytes = 0usize;
        if self.environment.len() > 512 { errors.push("environment exceeds 512 variables".into()); }
        for item in &self.environment {
            if !valid_env_name(&item.name) { errors.push(format!("invalid environment name '{}'; expected POSIX identifier", item.name)); }
            if !env_names.insert(item.name.as_str()) { errors.push(format!("duplicate environment variable '{}'", item.name)); }
            if let EnvironmentSource::Literal(value) = &item.value {
                environment_bytes = environment_bytes.saturating_add(item.name.len()).saturating_add(value.len());
                if value.len() > 64 * 1024 || value.contains('\0') {
                    errors.push(format!("literal environment value for '{}' exceeds bounds or contains NUL", item.name));
                }
            } else {
                environment_bytes = environment_bytes.saturating_add(item.name.len()).saturating_add(128);
            }
            if let EnvironmentSource::Secret { secret_id, version } = &item.value {
                if secret_id.is_nil() || *version == 0 { errors.push(format!("secret reference for '{}' is invalid", item.name)); }
            }
        }
        if environment_bytes > 512 * 1024 {
            errors.push("aggregate environment payload exceeds 512 KiB".into());
        }
        if self.filesystem.mounts.len() > 64 { errors.push("workload may declare at most 64 mounts".into()); }
        let mut mount_targets = std::collections::BTreeSet::new();
        let mut tmpfs_total = 0u64;
        for mount in &self.filesystem.mounts {
            validate_container_path(&mount.target, "mount target", &mut errors);
            if mount.target == "/" || mount.target == "/proc" || mount.target.starts_with("/proc/") || mount.target == "/sys" || mount.target.starts_with("/sys/") || mount.target == "/dev" || mount.target.starts_with("/dev/") {
                errors.push(format!("mount target '{}' is reserved", mount.target));
            }
            if !mount_targets.insert(mount.target.as_str()) { errors.push(format!("duplicate mount target '{}'", mount.target)); }
            if let MountSource::Tmpfs { size_bytes } = &mount.source {
                if *size_bytes == 0 || *size_bytes > 16 * 1024 * 1024 * 1024 {
                    errors.push(format!("tmpfs mount '{}' size must be between 1 byte and 16 GiB", mount.target));
                }
                tmpfs_total = tmpfs_total.saturating_add(*size_bytes);
            }
            if let MountSource::Volume { volume_id } = &mount.source {
                if volume_id.is_nil() { errors.push(format!("volume id for '{}' must not be nil", mount.target)); }
            }
        }
        if self.resources.memory_max_bytes.is_some_and(|max| tmpfs_total > max) {
            errors.push("aggregate tmpfs size must not exceed memory_max_bytes".into());
        }
        if !self.filesystem.read_only_rootfs && self.isolation.class == IsolationClass::HostKernelNamespace {
            errors.push("host-kernel namespace workloads must use a read-only rootfs".into());
        }
        if self.filesystem.read_only_rootfs != self.isolation.read_only_rootfs {
            errors.push("filesystem and isolation read_only_rootfs settings must agree".into());
        }
        if self.network.egress_allow.len() > 256 { errors.push("network egress allowlist exceeds 256 rules".into()); }
        if self.network.published_ports.len() > 128 { errors.push("published port list exceeds 128 entries".into()); }
        let mut ports = std::collections::BTreeSet::new();
        for port in &self.network.published_ports {
            if port.container_port == 0 { errors.push("published container ports must be non-zero".into()); }
            if !ports.insert((port.container_port, port.protocol as u8)) { errors.push(format!("duplicate published port {}", port.container_port)); }
        }
        if self.network.mode == NetworkMode::Isolated && !self.network.egress_allow.is_empty() {
            errors.push("isolated network mode cannot include egress allow rules".into());
        }
        if self.network.mode == NetworkMode::Isolated && !self.network.published_ports.is_empty() {
            errors.push("isolated network mode cannot publish ports".into());
        }
        for rule in &self.network.egress_allow {
            if !valid_cidr(&rule.cidr) { errors.push(format!("invalid egress CIDR '{}'", rule.cidr)); }
            if rule.port == Some(0) { errors.push("egress destination port must be non-zero".into()); }
        }
        let mut capabilities = std::collections::BTreeSet::new();
        for capability in &self.isolation.permitted_capabilities {
            if capability.is_empty() || !capability.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') {
                errors.push(format!("invalid Linux capability name '{capability}'"));
            }
            if !tenant_capability_allowed(capability) {
                errors.push(format!("capability '{capability}' is outside the tenant workload allowlist"));
            }
            if !capabilities.insert(capability) { errors.push(format!("duplicate capability '{capability}'")); }
        }
        if matches!(self.restart, RestartPolicy::OnFailure(Some(0))) {
            errors.push("OnFailure max_retries must be greater than zero".into());
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

fn tenant_capability_allowed(capability: &str) -> bool {
    matches!(capability,
        "CAP_CHOWN" | "CAP_DAC_OVERRIDE" | "CAP_FOWNER" | "CAP_FSETID" |
        "CAP_KILL" | "CAP_SETGID" | "CAP_SETUID" | "CAP_SETPCAP" |
        "CAP_NET_BIND_SERVICE" | "CAP_NET_RAW" | "CAP_SYS_CHROOT" |
        "CAP_MKNOD" | "CAP_AUDIT_WRITE" | "CAP_SETFCAP")
}

/// Validate a SHA-256 content digest in OCI notation.
pub fn valid_sha256_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else { return false; };
    // OCI digest encodings are canonical lowercase hexadecimal. Accepting
    // uppercase here would create multiple textual identities for one blob.
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_container_path(path: &str, label: &str, errors: &mut Vec<String>) {
    if !path.starts_with('/') || path.contains('\0') || path.contains('\\') {
        errors.push(format!("{label} must be an absolute POSIX path"));
        return;
    }
    if path.split('/').any(|part| part == ".." || part == ".") {
        errors.push(format!("{label} must not contain dot or parent components"));
    }
    if path.len() > 1 && (path.contains("//") || path.ends_with('/')) {
        errors.push(format!("{label} must be normalized without repeated or trailing separators"));
    }
    if path.len() > 4096 { errors.push(format!("{label} exceeds PATH_MAX")); }
}

fn valid_cidr(value: &str) -> bool {
    let Some((address, prefix_text)) = value.split_once('/') else { return false; };
    if prefix_text.is_empty() || prefix_text.contains('/') { return false; }
    let Ok(ip) = address.parse::<IpAddr>() else { return false; };
    let Ok(prefix) = prefix_text.parse::<u8>() else { return false; };
    if prefix.to_string() != prefix_text || ip.to_string() != address {
        return false;
    }
    match ip {
        IpAddr::V4(ip) if prefix <= 32 => {
            let raw = u32::from(ip);
            let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
            raw & mask == raw
        }
        IpAddr::V6(ip) if prefix <= 128 => {
            let raw = u128::from(ip);
            let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
            raw & mask == raw
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_spec() -> WorkloadSpec {
        let digest = format!("sha256:{}", "a".repeat(64));
        WorkloadSpec {
            schema_version: "v1".into(),
            workload_id: Uuid::new_v4(), tenant_id: Uuid::new_v4(), app_id: Uuid::new_v4(), deployment_id: Uuid::new_v4(),
            image: ImagePin { reference: format!("registry.example/app@{digest}"), manifest_digest: digest, os: "linux".into(), architecture: "amd64".into() },
            process: ProcessSpec { entrypoint: vec!["/app/server".into()], args: vec![], working_directory: Some("/app".into()), uid: 0, gid: 0 },
            environment: vec![EnvironmentVariable { name: "RUST_LOG".into(), value: EnvironmentSource::Literal("info".into()) }],
            resources: ResourceLimits::default(),
            isolation: IsolationRequirements { class: IsolationClass::HostKernelNamespace, require_user_namespace: true, no_new_privileges: true, require_seccomp: true, read_only_rootfs: true, permitted_capabilities: vec![] },
            filesystem: FilesystemSpec { read_only_rootfs: true, mounts: vec![WorkloadMount { source: MountSource::Volume { volume_id: Uuid::new_v4() }, target: "/app/data".into(), read_only: false }], private_tmp: true },
            network: NetworkSpec { mode: NetworkMode::ManagedBridge, egress_allow: vec![EgressRule { cidr: "203.0.113.0/24".into(), port: Some(443) }], published_ports: vec![PublishedPort { container_port: 8080, protocol: TransportProtocol::Tcp }] },
            restart: RestartPolicy::OnFailure(Some(3)),
        }
    }

    #[test]
    fn valid_spec_passes() { assert!(valid_spec().validate().is_ok()); }

    #[test]
    fn rejects_mutable_tags_or_digest_mismatch() {
        let mut spec = valid_spec();
        spec.image.reference = "registry.example/app:latest".into();
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("pinned")));
    }

    #[test]
    fn rejects_host_root_mapping_policy_downgrades() {
        let mut spec = valid_spec();
        spec.isolation.require_user_namespace = false;
        spec.isolation.no_new_privileges = false;
        assert_eq!(spec.validate().unwrap_err().len(), 2);
    }

    #[test]
    fn rejects_path_traversal_and_reserved_mounts() {
        let mut spec = valid_spec();
        spec.filesystem.mounts[0].target = "/app/../etc".into();
        assert!(spec.validate().is_err());
        spec.filesystem.mounts[0].target = "/proc".into();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn rejects_noncanonical_digest_and_cidr_host_bits() {
        let mut spec = valid_spec();
        spec.image.manifest_digest = format!("sha256:{}", "A".repeat(64));
        spec.image.reference = format!("registry.example/app@{}", spec.image.manifest_digest);
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("sha256 digest")));

        let mut spec = valid_spec();
        spec.network.egress_allow[0].cidr = "203.0.113.7/24".into();
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("CIDR")));
    }

    #[test]
    fn isolated_network_cannot_publish_ports() {
        let mut spec = valid_spec();
        spec.network.mode = NetworkMode::Isolated;
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("cannot publish ports")));
    }

    #[test]
    fn rejects_unbounded_or_oversized_resource_values() {
        let mut spec = valid_spec();
        spec.resources.memory_max_bytes = Some(1u64 << 61);
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("memory_max_bytes must be between")));

        let mut spec = valid_spec();
        spec.resources.memory_swap_max_bytes = None;
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("memory_swap_max_bytes must be bounded")));
    }

    #[test]
    fn rejects_empty_or_zero_io_budget() {
        let mut spec = valid_spec();
        spec.resources.io_budget = Some(IoBudget {
            read_bytes_per_second: None, write_bytes_per_second: None,
            read_iops: None, write_iops: None,
        });
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("I/O budget must contain")));
        spec.resources.io_budget = Some(IoBudget {
            read_bytes_per_second: Some(0), write_bytes_per_second: None,
            read_iops: None, write_iops: None,
        });
        assert!(spec.validate().unwrap_err().iter().any(|e| e.contains("I/O budget values")));
    }

    #[test]
    fn old_resource_documents_receive_safe_swap_and_io_defaults() {
        let json = serde_json::json!({
            "memory_max_bytes": 100000000, "memory_high_bytes": 80000000,
            "cpu_quota_us": 100000, "cpu_period_us": 100000,
            "cpu_weight": 100, "pids_max": 128
        });
        let limits: ResourceLimits = serde_json::from_value(json).unwrap();
        assert_eq!(limits.memory_swap_max_bytes, Some(0));
        assert_eq!(limits.io_budget, None);
        assert_eq!(limits.io_weight, 100);
    }

    #[test]
    fn rejects_bad_cidrs_and_duplicate_environment() {
        let mut spec = valid_spec();
        spec.network.egress_allow[0].cidr = "0.0.0.0/99".into();
        spec.environment.push(spec.environment[0].clone());
        let errors = spec.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("CIDR")));
        assert!(errors.iter().any(|e| e.contains("duplicate environment")));
    }
}
