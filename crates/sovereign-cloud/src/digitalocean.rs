//! Stub adapter for DigitalOcean. Built only when the
//! `digitalocean` feature is on.

use async_trait::async_trait;

use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmInfo, VmPricing, SHORTHAND_DO,
};

#[derive(Debug, Default, Clone)]
pub struct DoProvider;

impl DoProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CloudProvider for DoProvider {
    fn shorthand(&self) -> &'static str {
        SHORTHAND_DO
    }
    fn display_name(&self) -> &'static str {
        "DigitalOcean"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::none()
    }

    async fn list_vms(&self, _: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
        Err(AppError::Upstream(
            "digitalocean is not implemented in this build".to_string(),
        ))
    }
    async fn create_vm(&self, _: CreateVmRequest) -> Result<VmInfo, AppError> {
        Err(AppError::Upstream(
            "digitalocean is not implemented in this build".to_string(),
        ))
    }
    async fn destroy_vm(&self, _: &str) -> Result<(), AppError> {
        Err(AppError::Upstream(
            "digitalocean is not implemented in this build".to_string(),
        ))
    }
    async fn resize_vm(&self, _: &str, _: &str) -> Result<(), AppError> {
        Err(AppError::Upstream(
            "digitalocean is not implemented in this build".to_string(),
        ))
    }
    async fn pricing(&self, _: &str, _: &str) -> Result<VmPricing, AppError> {
        Err(AppError::Upstream(
            "digitalocean is not implemented in this build".to_string(),
        ))
    }
    async fn provision_ssh_key(&self, _: &str, _: &str) -> Result<String, AppError> {
        Err(AppError::Upstream(
            "digitalocean is not implemented in this build".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_reports_unavailable() {
        let p = DoProvider::new();
        assert!(!p.is_implemented());
        assert_eq!(p.capabilities(), ProviderCapabilities::none());
        assert!(p.list_vms(None).await.is_err());
        assert!(p.pricing("nyc1", "s-1vcpu-1gb").await.is_err());
        assert!(p.provision_ssh_key("key", "lbl").await.is_err());
    }
}
