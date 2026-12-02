use crate::Digest;
use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

const DEFAULT_REGISTRY: &str = "docker.io";

/// A canonical OCI/Docker-compatible image reference.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageReference {
    /// Registry host, including an optional port.
    pub registry: String,
    /// Lowercase repository path.
    pub repository: String,
    /// Optional mutable tag. Digest references do not retain a tag.
    pub tag: Option<String>,
    /// Optional immutable content digest.
    pub digest: Option<Digest>,
}

/// Failure parsing an image reference.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("invalid image reference: {0}")]
pub struct ReferenceError(pub String);

impl ImageReference {
    /// Parse a human-entered reference and normalize Docker Hub aliases.
    pub fn parse(input: &str) -> Result<Self, ReferenceError> {
        let invalid = || ReferenceError(input.to_owned());
        if input.is_empty() || input.len() > 512 || input.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
            return Err(invalid());
        }
        let mut pieces = input.split('@');
        let name_and_tag = pieces.next().ok_or_else(invalid)?;
        let digest_part = pieces.next();
        if pieces.next().is_some() { return Err(invalid()); }
        let digest = match digest_part {
            Some(value) => Some(Digest::parse(value).map_err(|_| invalid())?),
            None => None,
        };

        let (name, tag) = if digest.is_some() {
            // A tag before @ is only a human label. The immutable digest is
            // authoritative, so we discard the tag after validating it.
            match split_tag(name_and_tag) {
                Some((name, tag)) => {
                    validate_tag(tag).map_err(|_| invalid())?;
                    (name, None)
                }
                None => (name_and_tag, None),
            }
        } else {
            match split_tag(name_and_tag) {
                Some((name, tag)) => {
                    validate_tag(tag).map_err(|_| invalid())?;
                    (name, Some(tag.to_owned()))
                }
                None => (name_and_tag, Some("latest".into())),
            }
        };
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(invalid());
        }
        if name.bytes().any(|b| b.is_ascii_uppercase()) { return Err(invalid()); }

        let (mut registry, mut repository) = match name.split_once('/') {
            Some((first, rest)) if looks_like_registry(first) => (first.to_owned(), rest.to_owned()),
            _ => (DEFAULT_REGISTRY.to_owned(), name.to_owned()),
        };
        if registry == "index.docker.io" { registry = DEFAULT_REGISTRY.into(); }
        validate_registry(&registry).map_err(|_| invalid())?;
        validate_repository(&repository).map_err(|_| invalid())?;
        if registry == DEFAULT_REGISTRY && !repository.contains('/') {
            repository = format!("library/{repository}");
        }
        Ok(Self { registry, repository, tag, digest })
    }

    /// Return the canonical tag or digest reference.
    pub fn canonical(&self) -> String {
        let base = format!("{}/{}", self.registry, self.repository);
        if let Some(digest) = &self.digest { format!("{base}@{digest}") }
        else { format!("{base}:{}", self.tag.as_deref().unwrap_or("latest")) }
    }

    /// Return the registry API host (`registry-1.docker.io` for Docker Hub).
    pub fn api_host(&self) -> &str {
        if self.registry == DEFAULT_REGISTRY { "registry-1.docker.io" } else { &self.registry }
    }

    /// Return `true` when this reference is content-addressed.
    pub fn is_pinned(&self) -> bool { self.digest.is_some() }
}

impl fmt::Display for ImageReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.canonical()) }
}

fn split_tag(value: &str) -> Option<(&str, &str)> {
    let slash = value.rfind('/').unwrap_or(0);
    let colon = value.rfind(':')?;
    if colon <= slash { return None; }
    Some((&value[..colon], &value[colon + 1..]))
}

fn looks_like_registry(component: &str) -> bool {
    component.contains('.') || component.contains(':') || component == "localhost" || component.starts_with('[')
}

fn validate_tag(tag: &str) -> Result<(), ()> {
    if tag.is_empty() || tag.len() > 128 { return Err(()); }
    let mut bytes = tag.bytes();
    let first = bytes.next().ok_or(())?;
    if !(first.is_ascii_alphanumeric() || first == b'_') { return Err(()); }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-') { return Err(()); }
    Ok(())
}

fn validate_registry(registry: &str) -> Result<(), ()> {
    if registry.is_empty() || registry.len() > 255 || registry.contains('/') || registry.contains('@') { return Err(()); }
    if registry.starts_with('[') {
        let end = registry.find(']').ok_or(())?;
        let address = &registry[1..end];
        address.parse::<std::net::Ipv6Addr>().map_err(|_| ())?;
        let rest = &registry[end + 1..];
        if rest.is_empty() { return Ok(()); }
        let port = rest.strip_prefix(':').ok_or(())?;
        return validate_port(port);
    }
    if let Some((host, port)) = registry.rsplit_once(':') {
        if host.contains(':') { return Err(()); }
        validate_port(port)?;
        validate_dns_or_ipv4(host)
    } else {
        validate_dns_or_ipv4(registry)
    }
}

fn validate_port(port: &str) -> Result<(), ()> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) { return Err(()); }
    let parsed = port.parse::<u32>().map_err(|_| ())?;
    if parsed == 0 || parsed > 65535 { return Err(()); }
    Ok(())
}

fn validate_dns_or_ipv4(host: &str) -> Result<(), ()> {
    if host.parse::<std::net::Ipv4Addr>().is_ok() { return Ok(()); }
    if host.is_empty() || host.len() > 253 { return Err(()); }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') { return Err(()); }
        if !label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') { return Err(()); }
    }
    Ok(())
}

fn validate_repository(repository: &str) -> Result<(), ()> {
    if repository.is_empty() || repository.len() > 255 { return Err(()); }
    for component in repository.split('/') {
        if component.is_empty() || component.len() > 255 { return Err(()); }
        let bytes = component.as_bytes();
        if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() { return Err(()); }
        if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() { return Err(()); }
        let mut previous_separator = false;
        for byte in bytes {
            let separator = *byte == b'.' || *byte == b'_' || *byte == b'-';
            if !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && !separator { return Err(()); }
            if separator && previous_separator && *byte != b'-' { return Err(()); }
            previous_separator = separator;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_common_references() {
        assert_eq!(ImageReference::parse("alpine").unwrap().canonical(), "docker.io/library/alpine:latest");
        assert_eq!(ImageReference::parse("nginx:1.27-alpine").unwrap().canonical(), "docker.io/library/nginx:1.27-alpine");
        assert_eq!(ImageReference::parse("ghcr.io/owner/app:v1").unwrap().canonical(), "ghcr.io/owner/app:v1");
        assert_eq!(ImageReference::parse("localhost:5000/app").unwrap().canonical(), "localhost:5000/app:latest");
        assert_eq!(ImageReference::parse("[::1]:5000/app:v1").unwrap().canonical(), "[::1]:5000/app:v1");
    }

    #[test]
    fn digest_is_authoritative_and_tag_is_discarded() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let parsed = ImageReference::parse(&format!("alpine:v1@{digest}")).unwrap();
        assert!(parsed.tag.is_none());
        assert_eq!(parsed.canonical(), format!("docker.io/library/alpine@{digest}"));
    }

    #[test]
    fn rejects_ambiguous_or_unsafe_references() {
        for value in ["", "Alpine", "foo//bar", "../secret", "registry:0/app", "repo:", "repo@sha256:short", "host:99999/app"] {
            assert!(ImageReference::parse(value).is_err(), "{value}");
        }
    }
}
