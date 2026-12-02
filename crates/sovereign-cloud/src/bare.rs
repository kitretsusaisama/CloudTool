//! The `BareProvider` adapter. Sovereign runs on a VPS the
//! operator already has SSH access to; the V1 multi-server story
//! extends that to "any number of VPSes the operator has SSH
//! access to". The `BareProvider` is the catch-all: it does not
//! actually provision anything, it just records what the
//! operator told it about. The provisioning work (running
//! `sovereign agent enroll` on the box) is done by the SSH
//! library in `sovereign-systemd`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmInfo, VmPricing, SHORTHAND_BARE,
};

/// The bare-metal provider. Stateless: every method reads the
/// current operator-supplied list from disk.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct BareProvider;

#[async_trait]
impl CloudProvider for BareProvider {
    fn shorthand(&self) -> &'static str {
        SHORTHAND_BARE
    }

    fn display_name(&self) -> &'static str {
        "Bare-metal (recorder)"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            list: true,
            create: false,
            destroy: false,
            resize: false,
            pricing: false,
            ssh_keys: false,
        }
    }

    async fn list_vms(&self, _filter: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
        // The bare provider has no SDK to call. The list of
        // registered bare boxes lives in the `server` table on
        // the control plane; the CLI surfaces it through
        // `sovereign server list`, not through this port.
        Ok(vec![])
    }

    async fn create_vm(&self, _req: CreateVmRequest) -> Result<VmInfo, AppError> {
        Err(AppError::validation("bare provider is a recorder, not a VM provisioner"))
    }

    async fn destroy_vm(&self, _id: &str) -> Result<(), AppError> {
        Err(AppError::validation("bare provider cannot destroy operator-owned hosts"))
    }

    async fn resize_vm(&self, _id: &str, _new_size: &str) -> Result<(), AppError> {
        Err(AppError::validation("bare provider cannot resize operator-owned hosts"))
    }

    async fn pricing(&self, _region: &str, _size: &str) -> Result<VmPricing, AppError> {
        Err(AppError::validation("bare provider does not publish cloud pricing"))
    }

    async fn provision_ssh_key(&self, _public_key: &str, _label: &str) -> Result<String, AppError> {
        Err(AppError::validation("bare provider cannot provision cloud SSH keys"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bare_provider_shorthand() {
        let p = BareProvider;
        assert_eq!(p.shorthand(), "bare");
        assert_eq!(p.display_name(), "Bare-metal (recorder)");
        assert!(!p.is_implemented());
        assert!(p.capabilities().list);
        assert!(!p.capabilities().create);
    }

    #[tokio::test]
    async fn bare_provider_refuses_unimplemented_operations() {
        let p = BareProvider;
        let request = CreateVmRequest {
            region: "fsn1".to_string(),
            size: "cx22".to_string(),
            image: None,
            label: "my-vps".to_string(),
            ssh_key_ids: vec![],
            labels: std::collections::BTreeMap::new(),
        };
        assert!(p.create_vm(request).await.is_err());
        assert!(p.destroy_vm("bare:my-vps").await.is_err());
        assert!(p.pricing("fsn1", "cx22").await.is_err());
        assert!(p.provision_ssh_key("ssh-ed25519 abc", "my-vps").await.is_err());
    }
}
