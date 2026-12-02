//! Stub adapter for Linode (Akamai). Built only when the
//! `linode` feature is on.

use async_trait::async_trait;

use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmInfo, VmPricing, SHORTHAND_LINODE,
};

#[derive(Debug, Default, Clone)]
pub struct LinodeProvider;

impl LinodeProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CloudProvider for LinodeProvider {
    fn shorthand(&self) -> &'static str {
        SHORTHAND_LINODE
    }
    fn display_name(&self) -> &'static str {
        "Linode (Akamai)"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::none()
    }

    async fn list_vms(&self, _: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
        Err(AppError::Upstream(
            "linode is not implemented in this build".to_string(),
        ))
    }
    async fn create_vm(&self, _: CreateVmRequest) -> Result<VmInfo, AppError> {
        Err(AppError::Upstream(
            "linode is not implemented in this build".to_string(),
        ))
    }
    async fn destroy_vm(&self, _: &str) -> Result<(), AppError> {
        Err(AppError::Upstream(
            "linode is not implemented in this build".to_string(),
        ))
    }
    async fn resize_vm(&self, _: &str, _: &str) -> Result<(), AppError> {
        Err(AppError::Upstream(
            "linode is not implemented in this build".to_string(),
        ))
    }
    async fn pricing(&self, _: &str, _: &str) -> Result<VmPricing, AppError> {
        Err(AppError::Upstream(
            "linode is not implemented in this build".to_string(),
        ))
    }
    async fn provision_ssh_key(&self, _: &str, _: &str) -> Result<String, AppError> {
        Err(AppError::Upstream(
            "linode is not implemented in this build".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_reports_unavailable() {
        let p = LinodeProvider::new();
        assert!(!p.is_implemented());
        assert_eq!(p.capabilities(), ProviderCapabilities::none());
        assert!(p.list_vms(None).await.is_err());
        assert!(p.pricing("us-east", "g6-nanode-1").await.is_err());
        assert!(p.provision_ssh_key("key", "lbl").await.is_err());
    }
}
