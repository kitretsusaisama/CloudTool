//! Stub adapter for Amazon Web Services. Built only when the
//! `aws` feature is on.

use async_trait::async_trait;

use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmInfo, VmPricing, SHORTHAND_AWS,
};

#[derive(Debug, Default, Clone)]
pub struct AwsProvider;

impl AwsProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CloudProvider for AwsProvider {
    fn shorthand(&self) -> &'static str {
        SHORTHAND_AWS
    }
    fn display_name(&self) -> &'static str {
        "Amazon Web Services"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::none()
    }

    async fn list_vms(&self, _: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
        Err(AppError::Upstream(
            "aws is not implemented in this build".to_string(),
        ))
    }
    async fn create_vm(&self, _: CreateVmRequest) -> Result<VmInfo, AppError> {
        Err(AppError::Upstream(
            "aws is not implemented in this build".to_string(),
        ))
    }
    async fn destroy_vm(&self, _: &str) -> Result<(), AppError> {
        Err(AppError::Upstream(
            "aws is not implemented in this build".to_string(),
        ))
    }
    async fn resize_vm(&self, _: &str, _: &str) -> Result<(), AppError> {
        Err(AppError::Upstream(
            "aws is not implemented in this build".to_string(),
        ))
    }
    async fn pricing(&self, _: &str, _: &str) -> Result<VmPricing, AppError> {
        Err(AppError::Upstream(
            "aws is not implemented in this build".to_string(),
        ))
    }
    async fn provision_ssh_key(&self, _: &str, _: &str) -> Result<String, AppError> {
        Err(AppError::Upstream(
            "aws is not implemented in this build".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_reports_unavailable() {
        let p = AwsProvider::new();
        assert!(!p.is_implemented());
        assert_eq!(p.capabilities(), ProviderCapabilities::none());
        assert!(p.list_vms(None).await.is_err());
        assert!(p.pricing("us-east-1", "t3.small").await.is_err());
        assert!(p.provision_ssh_key("key", "lbl").await.is_err());
    }
}
