use serde::Serialize;
use sha2::{Digest as ShaDigest, Sha256};
use sovereign_runtime_api::{IdMapping, UserNamespaceMapping};
use thiserror::Error;

/// Validated container-to-host ownership translation for one runtime UID/GID map.
///
/// The fingerprint is part of the extracted-layer store identity. Layers extracted
/// for one mapping are never accidentally reused for another mapping with different
/// host ownership semantics.
#[derive(Debug, Clone)]
pub struct OwnershipMap {
    mapping: UserNamespaceMapping,
    fingerprint: String,
}

/// Failure constructing or applying an ownership map to an image layer.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OwnershipMapError {
    /// The Linux user namespace map failed its tenant-safe invariants.
    #[error("invalid user namespace ownership map: {0}")]
    InvalidMapping(String),
    /// The image requests a UID/GID that is not represented by the map.
    #[error("image {kind} {id} is not covered by the configured user namespace map")]
    UnmappedId { kind: &'static str, id: u64 },
    /// The mapping fingerprint could not be encoded deterministically.
    #[error("could not encode user namespace mapping: {0}")]
    Encoding(String),
}

impl OwnershipMap {
    /// Validate and bind an ownership map to a stable SHA-256 fingerprint.
    pub fn new(mapping: UserNamespaceMapping) -> Result<Self, OwnershipMapError> {
        mapping.validate().map_err(|errors| OwnershipMapError::InvalidMapping(errors.join("; ")))?;
        let encoded = serde_json::to_vec(&CanonicalMapping::from(&mapping))
            .map_err(|error| OwnershipMapError::Encoding(error.to_string()))?;
        let fingerprint = hex::encode(Sha256::digest(encoded));
        Ok(Self { mapping, fingerprint })
    }

    /// Stable fingerprint used to scope extracted layers to this exact map.
    pub fn fingerprint(&self) -> &str { &self.fingerprint }

    /// Translate an image UID from the container namespace into its host ID.
    pub fn host_uid(&self, inside_id: u64) -> Result<u32, OwnershipMapError> {
        translate("uid", inside_id, &self.mapping.uid)
    }

    /// Translate an image GID from the container namespace into its host ID.
    pub fn host_gid(&self, inside_id: u64) -> Result<u32, OwnershipMapError> {
        translate("gid", inside_id, &self.mapping.gid)
    }
}

#[derive(Serialize)]
struct CanonicalMapping<'a> {
    uid: &'a [IdMapping],
    gid: &'a [IdMapping],
    setgroups: sovereign_runtime_api::SetgroupsPolicy,
}

impl<'a> From<&'a UserNamespaceMapping> for CanonicalMapping<'a> {
    fn from(value: &'a UserNamespaceMapping) -> Self {
        Self { uid: &value.uid, gid: &value.gid, setgroups: value.setgroups }
    }
}

fn translate(kind: &'static str, inside_id: u64, mappings: &[IdMapping]) -> Result<u32, OwnershipMapError> {
    for mapping in mappings {
        let start = mapping.inside_id as u64;
        let end = start + mapping.length as u64;
        if inside_id >= start && inside_id < end {
            let outside = mapping.outside_id as u64 + (inside_id - start);
            return u32::try_from(outside).map_err(|_| OwnershipMapError::UnmappedId { kind, id: inside_id });
        }
    }
    Err(OwnershipMapError::UnmappedId { kind, id: inside_id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_runtime_api::{IdMapping, SetgroupsPolicy};

    fn mapping() -> UserNamespaceMapping {
        UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 100_000, length: 65_536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 200_000, length: 65_536 }],
            setgroups: SetgroupsPolicy::Deny,
        }
    }

    #[test]
    fn translates_container_ids_to_host_ids() {
        let map = OwnershipMap::new(mapping()).unwrap();
        assert_eq!(map.host_uid(0).unwrap(), 100_000);
        assert_eq!(map.host_uid(1000).unwrap(), 101_000);
        assert_eq!(map.host_gid(0).unwrap(), 200_000);
        assert_eq!(map.host_gid(65535).unwrap(), 265_535);
    }

    #[test]
    fn rejects_unmapped_ids_and_host_root_aliases() {
        let map = OwnershipMap::new(mapping()).unwrap();
        assert!(matches!(map.host_uid(65536), Err(OwnershipMapError::UnmappedId { .. })));
        let mut invalid = mapping();
        invalid.uid[0].outside_id = 0;
        assert!(OwnershipMap::new(invalid).is_err());
    }

    #[test]
    fn fingerprint_is_stable_for_the_same_validated_map() {
        let first = OwnershipMap::new(mapping()).unwrap();
        let second = OwnershipMap::new(mapping()).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());
    }
}
