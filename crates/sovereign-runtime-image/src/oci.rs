use crate::Digest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// OCI descriptor identifying one immutable object in a content store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciDescriptor {
    /// MIME type of the referenced object.
    #[serde(rename = "mediaType")]
    pub media_type: String,
    /// Content digest.
    pub digest: Digest,
    /// Exact number of bytes in the referenced object.
    pub size: u64,
    /// Optional embedded platform for index descriptors.
    #[serde(default)]
    pub platform: Option<ImagePlatform>,
    /// Optional descriptor annotations.
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    /// Optional URLs for non-distributable content. Sovereign does not fetch
    /// these URLs implicitly; external content requires an explicit policy.
    #[serde(default)]
    pub urls: Vec<String>,
}

impl OciDescriptor {
    /// Validate fields that are security-relevant before using this descriptor.
    pub fn validate(&self) -> Result<(), String> {
        if self.media_type.is_empty() || self.media_type.len() > 256 {
            return Err("descriptor media type is empty or too long".into());
        }
        if self.size == 0 {
            return Err("zero-length image descriptors are not accepted".into());
        }
        if self.urls.len() > 8 || self.urls.iter().any(|url| url.len() > 2048) {
            return Err("descriptor external URL list exceeds policy bounds".into());
        }
        Ok(())
    }
}

/// OCI image manifest (schema version 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageManifest {
    /// OCI schema version; must be 2.
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    /// Manifest media type.
    #[serde(default, rename = "mediaType")]
    pub media_type: Option<String>,
    /// Image configuration descriptor.
    pub config: OciDescriptor,
    /// Ordered filesystem layer descriptors, base to top.
    pub layers: Vec<OciDescriptor>,
    /// Optional artifact type.
    #[serde(default, rename = "artifactType")]
    pub artifact_type: Option<String>,
    /// Optional subject descriptor.
    #[serde(default)]
    pub subject: Option<OciDescriptor>,
    /// Optional annotations.
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

impl ImageManifest {
    /// Validate the image-manifest structure and bound attacker-controlled arrays.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 2 { return Err("OCI image manifest schemaVersion must be 2".into()); }
        if self.layers.len() > 4096 { return Err("image manifest exceeds the 4096-layer limit".into()); }
        if self.config.validate().is_err() { return Err("image config descriptor is invalid".into()); }
        for (index, layer) in self.layers.iter().enumerate() {
            layer.validate().map_err(|e| format!("layer descriptor {index}: {e}"))?;
        }
        Ok(())
    }
}

/// OCI image index (multi-platform manifest list).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciIndex {
    /// OCI schema version; must be 2.
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    /// Optional index media type.
    #[serde(default, rename = "mediaType")]
    pub media_type: Option<String>,
    /// Platform-specific manifest descriptors.
    pub manifests: Vec<OciDescriptor>,
    /// Optional annotations.
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

impl OciIndex {
    /// Validate schema and descriptor count.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 2 { return Err("OCI image index schemaVersion must be 2".into()); }
        if self.manifests.is_empty() || self.manifests.len() > 1024 {
            return Err("OCI image index must contain between 1 and 1024 manifests".into());
        }
        for (index, descriptor) in self.manifests.iter().enumerate() {
            descriptor.validate().map_err(|e| format!("manifest descriptor {index}: {e}"))?;
        }
        Ok(())
    }
}

/// OS and CPU platform embedded in an OCI index or image config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePlatform {
    /// Operating system, normally `linux`.
    pub os: String,
    /// CPU architecture, normally `amd64` or `arm64`.
    pub architecture: String,
    /// Optional architecture variant.
    #[serde(default)]
    pub variant: Option<String>,
    /// Optional OS version.
    #[serde(default, rename = "os.version")]
    pub os_version: Option<String>,
    /// Optional OS feature list.
    #[serde(default, rename = "os.features")]
    pub os_features: Vec<String>,
}

impl ImagePlatform {
    /// True when this platform matches a requested OS/architecture/variant.
    pub fn matches(&self, requested: &ImagePlatform) -> bool {
        self.os == requested.os
            && self.architecture == requested.architecture
            && (requested.variant.is_none() || self.variant == requested.variant)
    }
}

/// OCI image configuration document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageConfig {
    /// CPU architecture.
    pub architecture: String,
    /// Operating system.
    pub os: String,
    /// Optional variant.
    #[serde(default)]
    pub variant: Option<String>,
    /// Runtime process configuration.
    #[serde(default)]
    pub config: ImageRuntimeConfig,
    /// Root filesystem metadata.
    pub rootfs: RootfsConfig,
    /// Optional image creation timestamp.
    #[serde(default)]
    pub created: Option<String>,
    /// Optional image author.
    #[serde(default)]
    pub author: Option<String>,
}

/// Container process defaults embedded in an OCI image config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRuntimeConfig {
    /// Default environment declarations.
    #[serde(default, rename = "Env")]
    pub env: Vec<String>,
    /// Entrypoint command.
    #[serde(default, rename = "Entrypoint")]
    pub entrypoint: Vec<String>,
    /// Default command arguments.
    #[serde(default, rename = "Cmd")]
    pub cmd: Vec<String>,
    /// Working directory inside the image.
    #[serde(default, rename = "WorkingDir")]
    pub working_dir: String,
    /// Default user in `uid[:gid]` or image-defined name form.
    #[serde(default, rename = "User")]
    pub user: String,
    /// Stop signal, if defined.
    #[serde(default, rename = "StopSignal")]
    pub stop_signal: Option<String>,
    /// Labels copied from the image.
    #[serde(default, rename = "Labels")]
    pub labels: BTreeMap<String, String>,
    /// Exposed ports declared by the image.
    #[serde(default, rename = "ExposedPorts")]
    pub exposed_ports: BTreeMap<String, serde_json::Value>,
    /// Declared volume mount points.
    #[serde(default, rename = "Volumes")]
    pub volumes: BTreeMap<String, serde_json::Value>,
}

/// OCI image rootfs configuration, including uncompressed layer DiffIDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootfsConfig {
    /// Rootfs type; normally `layers`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Uncompressed tar digests in base-to-top order.
    #[serde(rename = "diff_ids")]
    pub diff_ids: Vec<Digest>,
}
