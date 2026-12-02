//! Hetzner Cloud adapter. Hetzner has a clean REST API with a
//! simple bearer-token auth; the adapter is one of the smallest
//! non-trivial cloud implementations (compared to the AWS SDK's
//! multi-MB dependency tree).
//!
//! The Hetzner Cloud API is documented at
//! <https://docs.hetzner.cloud/>. The endpoints we need:
//!
//!   * `GET    /v1/servers`       list VMs
//!   * `POST   /v1/servers`       create VM
//!   * `DELETE /v1/servers/{id}`  destroy VM
//!   * `POST   /v1/ssh_keys`      provision SSH key
//!
//! Pricing is fetched from a static table in this file (Hetzner
//! does not expose a pricing endpoint; the CLI caches for 24h).

use async_trait::async_trait;
use serde::Deserialize;
use std::sync::{Arc, RwLock};
use secrecy::{ExposeSecret, SecretString};

use sovereign_core::error::AppError;
use sovereign_core::ports::cloud::{
    CloudProvider, CreateVmRequest, ProviderCapabilities, VmInfo, VmPricing, VmState, SHORTHAND_HETZNER,
};
use crate::registry::CredentialResolver;

/// Static Hetzner price list (USD/hour, fetched from
/// <https://www.hetzner.com/cloud> at build time). Kept in code
/// so the adapter works offline. The CLI caches for 24h anyway.
fn pricing_table() -> &'static [(&'static str, &'static str, f64)] {
    &[
        // (region, size, USD/hour)
        ("fsn1", "cx22", 0.005),
        ("fsn1", "cx32", 0.010),
        ("fsn1", "cx42", 0.020),
        ("fsn1", "cx52", 0.040),
        ("nbg1", "cx22", 0.005),
        ("nbg1", "cx32", 0.010),
        ("nbg1", "cx42", 0.020),
        ("hel1", "cx22", 0.006),
        ("ash", "cx22", 0.007),
        ("hil", "cx22", 0.007),
    ]
}

#[derive(Clone)]
pub struct HetznerProvider {
    /// Optional bootstrap token. SecretString zeroizes its allocation
    /// when the final provider clone is dropped.
    token: Arc<RwLock<Option<SecretString>>>,
    resolver: Option<CredentialResolver>,
    base_url: String,
}

impl std::fmt::Debug for HetznerProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HetznerProvider")
            .field("base_url", &self.base_url)
            .field("has_resolver", &self.resolver.is_some())
            .finish()
    }
}

impl Default for HetznerProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl HetznerProvider {
    pub fn new() -> Self {
        Self {
            token: Arc::new(RwLock::new(None)),
            resolver: None,
            base_url: "https://api.hetzner.cloud/v1".to_string(),
        }
    }

    pub fn with_resolver(resolver: CredentialResolver) -> Self {
        Self {
            token: Arc::new(RwLock::new(None)),
            resolver: Some(resolver),
            base_url: "https://api.hetzner.cloud/v1".to_string(),
        }
    }

    pub fn with_token(token: impl Into<String>) -> Self {
        Self {
            token: Arc::new(RwLock::new(Some(SecretString::new(token.into().into_boxed_str())))),
            resolver: None,
            base_url: "https://api.hetzner.cloud/v1".to_string(),
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    async fn auth_header(&self) -> Result<String, AppError> {
        if let Some(token) = self.token.read().unwrap().as_ref() {
            let trimmed = token.expose_secret().trim();
            if !trimmed.is_empty() {
                return Ok(format!("Bearer {trimmed}"));
            }
        }
        if let Some(resolver) = &self.resolver {
            if let Some(token) = resolver("hetzner") {
                let trimmed = token.expose_secret().trim();
                if !trimmed.is_empty() {
                    return Ok(format!("Bearer {trimmed}"));
                }
            }
        }
        // Environment variables remain a deliberate bootstrap fallback.
        if let Ok(env) = std::env::var("HCLOUD_TOKEN") {
            let token = SecretString::new(env.into_boxed_str());
            let trimmed = token.expose_secret().trim();
            if !trimmed.is_empty() {
                return Ok(format!("Bearer {trimmed}"));
            }
        }
        Err(AppError::validation(
            "unavailable: no credential for hetzner; use `sovereign cloud auth set --provider hetzner` or set HCLOUD_TOKEN for bootstrap",
        ))
    }

    fn client() -> Result<reqwest::Client, AppError> {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|error| AppError::internal(format!("cannot build Hetzner HTTP client: {error}")))
    }

    async fn wait_for_action(
        &self,
        client: &reqwest::Client,
        auth: &str,
        action: HetznerAction,
        operation: &str,
    ) -> Result<(), AppError> {
        if action.id <= 0 {
            return Err(AppError::Upstream(format!("Hetzner returned an invalid {operation} action ID")));
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        loop {
            let response = client
                .get(format!("{}/actions/{}", self.base_url, action.id))
                .header("Authorization", auth)
                .send()
                .await
                .map_err(|error| AppError::Upstream(format!(
                    "cannot verify Hetzner {operation} action {}; outcome remains uncertain: {error}", action.id
                )))?;
            if !response.status().is_success() {
                return Err(AppError::Upstream(format!(
                    "Hetzner {operation} action {} inspection returned {}", action.id, response.status()
                )));
            }
            let current: HetznerActionWrapper = response.json().await
                .map_err(|error| AppError::Upstream(format!(
                    "Hetzner {operation} action {} response is invalid: {error}", action.id
                )))?;
            match current.action.status.as_str() {
                "success" => return Ok(()),
                "error" => {
                    let reason = current.action.error
                        .map(|error| format!("{}: {}", error.code, error.message))
                        .unwrap_or_else(|| "provider reported an unspecified action failure".to_string());
                    return Err(AppError::Upstream(format!(
                        "Hetzner {operation} action {} failed: {reason}", action.id
                    )));
                }
                "running" => {}
                status => return Err(AppError::Upstream(format!(
                    "Hetzner {operation} action {} returned unknown status `{status}`", action.id
                ))),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AppError::Upstream(format!(
                    "Hetzner {operation} action {} exceeded the 180-second verification deadline", action.id
                )));
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
}

#[derive(Debug, Deserialize)]
struct HetznerServerList {
    servers: Vec<HetznerServer>,
}

#[derive(Debug, Deserialize)]
struct HetznerServer {
    id: i64,
    name: String,
    datacenter: HetznerDatacenter,
    server_type: HetznerServerType,
    public_net: HetznerPublicNet,
    status: String,
}

#[derive(Debug, Deserialize)]
struct HetznerDatacenter {
    location: HetznerLocation,
}

#[derive(Debug, Deserialize)]
struct HetznerLocation {
    name: String,
}

#[derive(Debug, Deserialize)]
struct HetznerServerType {
    name: String,
}

#[derive(Debug, Deserialize)]
struct HetznerPublicNet {
    ipv4: Option<HetznerIp>,
}

#[derive(Debug, Deserialize)]
struct HetznerIp {
    ip: String,
}

impl HetznerServer {
    fn to_vm_info(&self) -> VmInfo {
        let state = match self.status.as_str() {
            "initializing" | "starting" => VmState::Pending,
            "running" => VmState::Running,
            "stopping" | "off" => VmState::Stopped,
            "deleting" => VmState::Terminated,
            _ => VmState::Unknown,
        };
        VmInfo {
            id: self.id.to_string(),
            label: Some(self.name.clone()),
            region: self.datacenter.location.name.clone(),
            size: self.server_type.name.clone(),
            public_ip: self.public_net.ipv4.as_ref().map(|i| i.ip.clone()),
            private_ip: None,
            state,
        }
    }
}

#[async_trait]
impl CloudProvider for HetznerProvider {
    fn shorthand(&self) -> &'static str {
        SHORTHAND_HETZNER
    }

    fn display_name(&self) -> &'static str {
        "Hetzner Cloud"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::all()
    }

    async fn list_vms(&self, filter: Option<&str>) -> Result<Vec<VmInfo>, AppError> {
        let auth = self.auth_header().await?;
        let client = Self::client()?;
        let mut request = client
            .get(format!("{}/servers", self.base_url))
            .header("Authorization", auth);
        if let Some(selector) = filter.map(str::trim).filter(|value| !value.is_empty()) {
            request = request.query(&[("label_selector", selector)]);
        }
        let resp = request
            .send()
            .await
            .map_err(|e| AppError::Upstream(format!("hetzner list: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::Upstream(format!(
                "hetzner list returned {}",
                resp.status()
            )));
        }
        let parsed: HetznerServerList = resp
            .json()
            .await
            .map_err(|e| AppError::Upstream(format!("hetzner list parse: {e}")))?;
        Ok(parsed.servers.into_iter().map(|s| s.to_vm_info()).collect())
    }

    async fn create_vm(&self, req: CreateVmRequest) -> Result<VmInfo, AppError> {
        if req.region.trim().is_empty() || req.size.trim().is_empty() || req.label.trim().is_empty() {
            return Err(AppError::validation("Hetzner region, server type and VM name are required"));
        }
        if req.ssh_key_ids.is_empty() {
            return Err(AppError::validation("managed Hetzner VM creation requires at least one control-plane SSH key"));
        }
        if req.labels.get("sovereign-server").is_none_or(|value| value.trim().is_empty()) {
            return Err(AppError::validation("managed Hetzner VM creation requires a non-empty sovereign-server ownership label"));
        }
        let auth = self.auth_header().await?;
        let client = Self::client()?;
        let mut ssh_key_ids = Vec::with_capacity(req.ssh_key_ids.len());
        for key_id in &req.ssh_key_ids {
            let parsed = key_id.parse::<i64>().map_err(|_| {
                AppError::validation("Hetzner SSH key reference must be a numeric provider key ID")
            })?;
            if parsed <= 0 {
                return Err(AppError::validation("Hetzner SSH key ID must be positive"));
            }
            ssh_key_ids.push(parsed);
        }
        let mut body = serde_json::json!({
            "name": req.label,
            "server_type": req.size,
            "location": req.region,
            "image": req.image.unwrap_or_else(|| "ubuntu-24.04".to_string()),
            "ssh_keys": ssh_key_ids,
        });
        body["labels"] = serde_json::to_value(&req.labels)
            .map_err(|error| AppError::validation(format!("invalid Hetzner ownership labels: {error}")))?;
        let resp = client
            .post(format!("{}/servers", self.base_url))
            .header("Authorization", auth)
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Upstream(format!("hetzner create: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::Upstream(format!(
                "hetzner create returned {}",
                resp.status()
            )));
        }
        let parsed: HetznerServerWrapper = resp
            .json()
            .await
            .map_err(|e| AppError::Upstream(format!("hetzner create parse: {e}")))?;
        Ok(parsed.server.to_vm_info())
    }

    async fn destroy_vm(&self, id: &str) -> Result<(), AppError> {
        let server_id = id.parse::<i64>().map_err(|_| {
            AppError::validation("Hetzner server ID must be a positive numeric provider ID")
        })?;
        if server_id <= 0 {
            return Err(AppError::validation("Hetzner server ID must be positive"));
        }
        let auth = self.auth_header().await?;
        let client = Self::client()?;
        let response = client
            .delete(format!("{}/servers/{server_id}", self.base_url))
            .header("Authorization", auth.clone())
            .send()
            .await
            .map_err(|error| AppError::Upstream(format!("hetzner destroy request outcome is uncertain: {error}")))?;
        if response.status().as_u16() == 404 {
            return Ok(());
        }
        if !response.status().is_success() {
            return Err(AppError::Upstream(format!(
                "hetzner destroy returned {}",
                response.status()
            )));
        }

        // A successful DELETE response only starts the asynchronous action.
        // Callers may revoke local credentials only once the provider confirms it.
        let action: HetznerActionWrapper = response.json().await
            .map_err(|error| AppError::Upstream(format!("Hetzner destroy action parse failed; deletion outcome may be pending: {error}")))?;
        self.wait_for_action(&client, &auth, action.action, "delete").await
    }

    async fn resize_vm(&self, id: &str, new_size: &str) -> Result<(), AppError> {
        let server_id = id.parse::<i64>().map_err(|_| {
            AppError::validation("Hetzner server ID must be a positive numeric provider ID")
        })?;
        if server_id <= 0 || new_size.trim().is_empty() {
            return Err(AppError::validation("Hetzner server ID and target size must be valid"));
        }
        let auth = self.auth_header().await?;
        let client = Self::client()?;
        let response = client
            .post(format!("{}/servers/{server_id}/actions/change_type", self.base_url))
            .header("Authorization", auth.clone())
            .json(&serde_json::json!({ "server_type": new_size, "upgrade_disk": false }))
            .send()
            .await
            .map_err(|error| AppError::Upstream(format!("Hetzner resize outcome is uncertain: {error}")))?;
        if !response.status().is_success() {
            return Err(AppError::Upstream(format!("Hetzner resize returned {}", response.status())));
        }
        let action: HetznerActionWrapper = response.json().await
            .map_err(|error| AppError::Upstream(format!("Hetzner resize action parse failed: {error}")))?;
        self.wait_for_action(&client, &auth, action.action, "resize").await
    }

    async fn pricing(&self, region: &str, size: &str) -> Result<VmPricing, AppError> {
        for (r, s, p) in pricing_table() {
            if *r == region && *s == size {
                return Ok(VmPricing {
                    region: region.to_string(),
                    size: size.to_string(),
                    usd_per_hour: *p,
                });
            }
        }
        Err(AppError::validation(format!(
            "no Hetzner pricing for {region}/{size}"
        )))
    }

    async fn provision_ssh_key(&self, public_key: &str, label: &str) -> Result<String, AppError> {
        if public_key.trim().is_empty() || label.trim().is_empty() {
            return Err(AppError::validation("SSH public key and label are required"));
        }
        if let Some(existing) = self.find_ssh_key(label, public_key).await? {
            return Ok(existing);
        }

        let auth = self.auth_header().await?;
        let body = serde_json::json!({ "name": label, "public_key": public_key });
        let response = Self::client()?
            .post(format!("{}/ssh_keys", self.base_url))
            .header("Authorization", auth)
            .json(&body)
            .send()
            .await;

        match response {
            Ok(response) if response.status().is_success() => {
                let parsed: HetznerSshKeyWrapper = response.json().await
                    .map_err(|error| AppError::Upstream(format!("hetzner ssh_key parse: {error}")))?;
                Ok(parsed.ssh_key.id.to_string())
            }
            Ok(response) => {
                let status = response.status();
                match self.find_ssh_key(label, public_key).await {
                    Ok(Some(id)) => Ok(id),
                    Ok(None) => Err(AppError::Upstream(format!(
                        "hetzner ssh_key create returned {status}; no matching key is visible for safe adoption"
                    ))),
                    Err(inspect_error) => Err(AppError::Upstream(format!(
                        "hetzner ssh_key create returned {status} and reconciliation failed: {inspect_error}"
                    ))),
                }
            }
            Err(create_error) => match self.find_ssh_key(label, public_key).await {
                Ok(Some(id)) => Ok(id),
                Ok(None) => Err(AppError::Upstream(format!(
                    "hetzner ssh_key create outcome is ambiguous and no matching key is visible: {create_error}"
                ))),
                Err(inspect_error) => Err(AppError::Upstream(format!(
                    "hetzner ssh_key create outcome is ambiguous; reconciliation failed ({inspect_error}); original error: {create_error}"
                ))),
            },
        }
    }
}

#[derive(Debug, Deserialize)]
struct HetznerActionWrapper {
    action: HetznerAction,
}

#[derive(Debug, Deserialize)]
struct HetznerAction {
    id: i64,
    status: String,
    error: Option<HetznerActionError>,
}

#[derive(Debug, Deserialize)]
struct HetznerActionError {
    code: String,
    message: String,
}

#[derive(Debug, Deserialize)]
struct HetznerServerWrapper {
    server: HetznerServer,
}

#[derive(Debug, Deserialize)]
struct HetznerSshKeyWrapper {
    ssh_key: HetznerSshKey,
}

#[derive(Debug, Deserialize)]
struct HetznerSshKeyList {
    ssh_keys: Vec<HetznerSshKey>,
}

#[derive(Debug, Deserialize)]
struct HetznerSshKey {
    id: i64,
    name: Option<String>,
    public_key: Option<String>,
}

impl HetznerProvider {
    async fn find_ssh_key(&self, label: &str, public_key: &str) -> Result<Option<String>, AppError> {
        let auth = self.auth_header().await?;
        let response = Self::client()?
            .get(format!("{}/ssh_keys", self.base_url))
            .header("Authorization", auth)
            .query(&[("name", label)])
            .send()
            .await
            .map_err(|error| AppError::Upstream(format!("hetzner ssh_key lookup: {error}")))?;
        if !response.status().is_success() {
            return Err(AppError::Upstream(format!(
                "hetzner ssh_key lookup returned {}", response.status()
            )));
        }
        let parsed: HetznerSshKeyList = response.json().await
            .map_err(|error| AppError::Upstream(format!("hetzner ssh_key lookup parse: {error}")))?;
        let matching: Vec<_> = parsed.ssh_keys.into_iter()
            .filter(|key| key.name.as_deref() == Some(label)).collect();
        if matching.len() > 1 {
            return Err(AppError::Upstream(format!(
                "multiple Hetzner SSH keys are named `{label}`; resolve the duplicate keys before provisioning"
            )));
        }
        if let Some(existing) = matching.into_iter().next() {
            let existing_public_key = existing.public_key.as_deref().map(normalize_public_key);
            let requested_public_key = normalize_public_key(public_key);
            if existing_public_key.as_deref() != Some(requested_public_key.as_str()) {
                return Err(AppError::validation(format!(
                    "Hetzner SSH key `{label}` exists with different public key material; refusing to reuse it"
                )));
            }
            return Ok(Some(existing.id.to_string()));
        }
        Ok(None)
    }
}

fn normalize_public_key(value: &str) -> String {
    value.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hetzner_shorthand() {
        let p = HetznerProvider::new();
        assert_eq!(p.shorthand(), "hetzner");
        assert_eq!(p.display_name(), "Hetzner Cloud");
    }

    #[tokio::test]
    async fn hetzner_no_token_fails() {
        let p = HetznerProvider::new();
        let r = p.list_vms(None).await;
        assert!(r.is_err());
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("token") || msg.contains("HCLOUD_TOKEN"));
    }

    #[tokio::test]
    async fn hetzner_pricing_known() {
        let p = HetznerProvider::new();
        let r = p.pricing("fsn1", "cx22").await.unwrap();
        assert!((r.usd_per_hour - 0.005).abs() < 0.0001);
    }

    #[tokio::test]
    async fn hetzner_pricing_unknown_errors() {
        let p = HetznerProvider::new();
        assert!(p.pricing("fsn1", "made-up").await.is_err());
    }
}
