//! The cloud-provider port. A `CloudProvider` knows how to enumerate
//! VMs, create / destroy / resize them, fetch live pricing, and
//! provision SSH credentials on a freshly-provisioned box. The
//! trait is intentionally small: every cloud (AWS, Azure, GCP,
//! Hetzner, DO, Oracle, Linode, plus a `bare` adapter for boxes
//! the operator already has SSH access to) implements the same
//! surface, so the CLI can speak to any of them uniformly.
//!
//! CloudProvider is async because every cloud SDK uses
//! async-network I/O. Errors are surfaced as
//! `sovereign_core::error::AppError` (Upstream variant) so the
//! caller gets a single error type across the workspace.

use crate::error::AppError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// The shorthand a cloud adapter registers. Used to look up the
/// provider from a CLI flag: `sovereign server add aws:...`
/// resolves the `aws` adapter.
pub const SHORTHAND_AWS: &str = "aws";
pub const SHORTHAND_AZURE: &str = "azure";
pub const SHORTHAND_GCP: &str = "gcp";
pub const SHORTHAND_HETZNER: &str = "hetzner";
pub const SHORTHAND_DO: &str = "do";
pub const SHORTHAND_ORACLE: &str = "oracle";
pub const SHORTHAND_LINODE: &str = "linode";
pub const SHORTHAND_BARE: &str = "bare";

/// A live or historic VM. The fields are intentionally the
/// intersection of every cloud SDK: id, region, size, public IP,
/// and the current state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VmInfo {
    /// Cloud-side VM id (e.g. `i-0123...` for EC2).
    pub id: String,
    /// Human label the operator gave the VM, if any.
    pub label: Option<String>,
    /// Cloud region the VM lives in.
    pub region: String,
    /// Size / machine type (e.g. `t3.small`, `Standard_B1s`).
    pub size: String,
    /// Public IP, if the cloud has assigned one yet.
    pub public_ip: Option<String>,
    /// Private IP within the cloud network.
    pub private_ip: Option<String>,
    /// Current state the cloud knows about.
    pub state: VmState,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Pending,
    Running,
    Stopped,
    Terminated,
    Unknown,
}

impl std::fmt::Display for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Terminated => "terminated",
            Self::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

/// Request to create a new VM. The cloud adapter fills in any
/// provider-specific defaults (e.g. the default image).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateVmRequest {
    pub region: String,
    pub size: String,
    pub image: Option<String>,
    pub label: String,
    /// Provider-issued SSH key identifiers authorized on the new VM.
    /// The control plane uploads its public key first and passes the
    /// returned provider reference here (for Hetzner, a numeric key ID).
    pub ssh_key_ids: Vec<String>,
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub list: bool,
    pub create: bool,
    pub destroy: bool,
    pub resize: bool,
    pub pricing: bool,
    pub ssh_keys: bool,
}

impl ProviderCapabilities {
    pub const fn all() -> Self {
        Self {
            list: true,
            create: true,
            destroy: true,
            resize: true,
            pricing: true,
            ssh_keys: true,
        }
    }

    pub const fn none() -> Self {
        Self {
            list: false,
            create: false,
            destroy: false,
            resize: false,
            pricing: false,
            ssh_keys: false,
        }
    }
}

/// Per-region pricing for a size, in USD per hour. The cloud
/// adapter fetches this on demand; the CLI caches for 1 hour.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VmPricing {
    pub region: String,
    pub size: String,
    pub usd_per_hour: f64,
}

#[async_trait]
pub trait CloudProvider: Send + Sync {
    /// Stable shorthand: `aws`, `hetzner`, `bare`, etc. The CLI
    /// uses this to look up the provider from a flag.
    fn shorthand(&self) -> &'static str;

    /// Human-readable name for `sovereign cloud ls`.
    fn display_name(&self) -> &'static str;

    /// What this provider adapter can actually perform.
    fn capabilities(&self) -> ProviderCapabilities;

    /// Whether this provider is implemented in this build.
    fn is_implemented(&self) -> bool {
        self.capabilities().create
    }

    /// List VMs visible to the configured credentials. The
    /// filter is optional and cloud-specific; `None` returns
    /// everything in the default project/account.
    async fn list_vms(&self, filter: Option<&str>) -> Result<Vec<VmInfo>, AppError>;

    /// Create a new VM. The returned `VmInfo` has
    /// `state = Pending`; the operator polls `list_vms` or
    /// waits for the agent to enrol.
    async fn create_vm(&self, req: CreateVmRequest) -> Result<VmInfo, AppError>;

    /// Destroy a VM. Idempotent: destroying a Terminated VM
    /// is a no-op.
    async fn destroy_vm(&self, id: &str) -> Result<(), AppError>;

    /// Resize a VM. The cloud may require it to be Stopped
    /// first; the adapter handles that.
    async fn resize_vm(&self, id: &str, new_size: &str) -> Result<(), AppError>;

    /// Fetch pricing. Cloud APIs are slow; the CLI caches
    /// results for 1 hour.
    async fn pricing(&self, region: &str, size: &str) -> Result<VmPricing, AppError>;

    /// Provision a new SSH key on the cloud (returns the
    /// cloud-side key id). Used at `sovereign server add` time
    /// so the freshly-created VM trusts the control plane.
    async fn provision_ssh_key(&self, public_key: &str, label: &str) -> Result<String, AppError>;
}

/// Returned when the user passes a shorthand the binary does
/// not have a provider registered for.
pub fn unknown_provider(shorthand: &str) -> AppError {
    AppError::validation(format!(
        "no cloud provider registered for shorthand `{shorthand}`"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vm_state_display() {
        assert_eq!(VmState::Running.to_string(), "running");
        assert_eq!(VmState::Terminated.to_string(), "terminated");
    }
    #[test]
    fn unknown_provider_error_is_descriptive() {
        let e = unknown_provider("aws");
        let s = format!("{e}");
        assert!(s.contains("aws"));
    }
}
