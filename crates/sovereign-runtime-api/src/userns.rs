use serde::{Deserialize, Serialize};

/// One Linux UID/GID namespace mapping extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdMapping {
    /// First ID inside the new user namespace.
    pub inside_id: u32,
    /// First ID in the parent user namespace.
    pub outside_id: u32,
    /// Number of consecutive IDs mapped.
    pub length: u32,
}

impl IdMapping {
    /// Exclusive end of the inside range, checked in 64-bit arithmetic.
    pub fn inside_end(self) -> Option<u64> {
        (self.inside_id as u64).checked_add(self.length as u64)
    }

    /// Exclusive end of the outside range, checked in 64-bit arithmetic.
    pub fn outside_end(self) -> Option<u64> {
        (self.outside_id as u64).checked_add(self.length as u64)
    }
}

/// Policy for the `setgroups` file before writing `gid_map`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetgroupsPolicy {
    /// Deny setgroups inside the namespace; required for unprivileged GID maps.
    Deny,
}

/// Proposed UID/GID maps for a new user namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserNamespaceMapping {
    /// UID mapping extents.
    pub uid: Vec<IdMapping>,
    /// GID mapping extents.
    pub gid: Vec<IdMapping>,
    /// Required group-management policy.
    pub setgroups: SetgroupsPolicy,
}

impl UserNamespaceMapping {
    /// Validate map shape and tenant-safe root mapping invariants.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        validate_extents("uid", &self.uid, &mut errors);
        validate_extents("gid", &self.gid, &mut errors);
        if !self.uid.iter().any(|m| m.inside_id == 0 && m.length > 0) {
            errors.push("uid map must map namespace root (inside id 0)".into());
        }
        if !self.gid.iter().any(|m| m.inside_id == 0 && m.length > 0) {
            errors.push("gid map must map namespace root (inside id 0)".into());
        }
        // No ID in a tenant namespace may alias host root. Checking only the
        // namespace's inside ID 0 is insufficient: a secondary extent could
        // otherwise map inside UID/GID 1000 to host UID/GID 0.
        if self.uid.iter().any(|m| m.length > 0 && m.outside_id == 0) {
            errors.push("tenant-safe uid map must not map any namespace ID to host uid 0".into());
        }
        if self.gid.iter().any(|m| m.length > 0 && m.outside_id == 0) {
            errors.push("tenant-safe gid map must not map any namespace ID to host gid 0".into());
        }
        if self.setgroups != SetgroupsPolicy::Deny {
            errors.push("setgroups must be denied for tenant user namespaces".into());
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

fn validate_extents(kind: &str, mappings: &[IdMapping], errors: &mut Vec<String>) {
    const MAX_EXTENTS: usize = 5;
    if mappings.is_empty() {
        errors.push(format!("{kind} map must contain at least one extent"));
        return;
    }
    if mappings.len() > MAX_EXTENTS {
        errors.push(format!("{kind} map exceeds the supported {MAX_EXTENTS} extents"));
    }
    for pair in mappings.windows(2) {
        if pair[0].inside_id >= pair[1].inside_id {
            errors.push(format!("{kind} map extents must be strictly ordered by inside id"));
            break;
        }
    }
    for (index, mapping) in mappings.iter().enumerate() {
        if mapping.length == 0 {
            errors.push(format!("{kind} map extent {index} has zero length"));
            continue;
        }
        if mapping.inside_end().is_none_or(|end| end > (u32::MAX as u64) + 1) {
            errors.push(format!("{kind} map extent {index} overflows inside id space"));
        }
        if mapping.outside_end().is_none_or(|end| end > (u32::MAX as u64) + 1) {
            errors.push(format!("{kind} map extent {index} overflows outside id space"));
        }
    }
    for i in 0..mappings.len() {
        for j in (i + 1)..mappings.len() {
            let a = mappings[i];
            let b = mappings[j];
            if ranges_overlap(a.inside_id as u64, a.inside_end(), b.inside_id as u64, b.inside_end()) {
                errors.push(format!("{kind} map has overlapping inside ranges at extents {i} and {j}"));
            }
            if ranges_overlap(a.outside_id as u64, a.outside_end(), b.outside_id as u64, b.outside_end()) {
                errors.push(format!("{kind} map has overlapping outside ranges at extents {i} and {j}"));
            }
        }
    }
}

fn ranges_overlap(a_start: u64, a_end: Option<u64>, b_start: u64, b_end: Option<u64>) -> bool {
    match (a_end, b_end) {
        (Some(a_end), Some(b_end)) => a_start < b_end && b_start < a_end,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_map() -> UserNamespaceMapping {
        UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 100_000, length: 65_536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 200_000, length: 65_536 }],
            setgroups: SetgroupsPolicy::Deny,
        }
    }

    #[test]
    fn accepts_non_root_host_mapping() { assert!(valid_map().validate().is_ok()); }

    #[test]
    fn rejects_host_root_alias_and_overlapping_ranges() {
        let mut map = valid_map();
        map.uid[0].outside_id = 0;
        assert!(map.validate().unwrap_err().iter().any(|e| e.contains("host uid 0")));
        let mut map = valid_map();
        map.uid.push(IdMapping { inside_id: 32_768, outside_id: 300_000, length: 10 });
        assert!(map.validate().unwrap_err().iter().any(|e| e.contains("overlapping inside")));
    }

    #[test]
    fn rejects_host_root_alias_in_non_root_extent() {
        let mut map = valid_map();
        map.uid.push(IdMapping { inside_id: 65_536, outside_id: 0, length: 1 });
        assert!(map.validate().unwrap_err().iter().any(|e| e.contains("any namespace ID to host uid 0")));

        let mut map = valid_map();
        map.gid.push(IdMapping { inside_id: 65_536, outside_id: 0, length: 1 });
        assert!(map.validate().unwrap_err().iter().any(|e| e.contains("any namespace ID to host gid 0")));
    }

    #[test]
    fn rejects_zero_length_and_unsorted_extents() {
        let mut map = valid_map();
        map.uid[0].length = 0;
        assert!(map.validate().is_err());
        let mut map = valid_map();
        map.uid.push(IdMapping { inside_id: 65_536, outside_id: 300_000, length: 1 });
        map.uid.swap(0, 1);
        assert!(map.validate().unwrap_err().iter().any(|e| e.contains("ordered")));
    }
}
