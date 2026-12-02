use sovereign_runtime_api::{IdMapping, SetgroupsPolicy, UserNamespaceMapping};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

/// One subordinate ID range assigned to a service account in `/etc/subuid`
/// or `/etc/subgid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubIdRange {
    /// Account name or numeric owner from the source file.
    pub owner: String,
    /// First host ID in the subordinate range.
    pub start: u32,
    /// Number of IDs in the subordinate range.
    pub count: u32,
}

impl SubIdRange {
    /// Whether the requested contiguous extent is wholly contained in this range.
    pub fn contains(&self, start: u32, count: u32) -> bool {
        if count == 0 { return false; }
        let range_end = self.start as u64 + self.count as u64;
        let requested_end = start as u64 + count as u64;
        start >= self.start && requested_end <= range_end && requested_end <= (u32::MAX as u64) + 1
    }
}

/// Failure while parsing or applying namespace ID mappings.
#[derive(Debug, thiserror::Error)]
pub enum UserNamespaceMappingError {
    /// Matching subordinate-ID entry is malformed or overlapping.
    #[error("invalid subordinate ID database: {0}")]
    InvalidSubIdDatabase(String),
    /// No range owned by the requested service account can satisfy the request.
    #[error("no subordinate ID range of {required} IDs is available for {owner}")]
    InsufficientRange {
        /// Account name whose subordinate range was requested.
        owner: String,
        /// Number of contiguous IDs required.
        required: u32,
    },
    /// A requested mapping extent falls outside its reserved subordinate range.
    #[error("requested {kind} mapping is outside its reserved subordinate ID range")]
    OutsideReservedRange { kind: &'static str },
    /// UID and GID ranges were reserved for different service identities.
    #[error("UID and GID subordinate ranges must belong to the same service account")]
    OwnerMismatch,
    /// The mapping violates Linux namespace and tenant safety invariants.
    #[error("invalid namespace mapping: {0}")]
    InvalidMapping(String),
    /// Procfs write failed.
    #[error("failed to apply namespace mapping: {0}")]
    Io(#[from] std::io::Error),
}

/// Parse the lines belonging to `owner` from `/etc/subuid` or `/etc/subgid`.
///
/// Lines for other owners are ignored. Malformed lines for the selected owner,
/// zero-length extents, overflows and overlap are rejected. The function does
/// not allocate or reserve ranges; the caller must supply a durable unique
/// reservation from the Sovereign control plane before calling the planner.
pub fn parse_subid_ranges(contents: &str, owner: &str) -> Result<Vec<SubIdRange>, UserNamespaceMappingError> {
    let mut ranges = Vec::new();
    for (line_number, raw) in contents.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let mut fields = line.split(':');
        let line_owner = fields.next().unwrap_or_default();
        if line_owner != owner { continue; }
        let start = fields.next().and_then(|v| v.parse::<u32>().ok());
        let count = fields.next().and_then(|v| v.parse::<u32>().ok());
        if fields.next().is_some() || start.is_none() || count.is_none() {
            return Err(UserNamespaceMappingError::InvalidSubIdDatabase(format!("line {} for owner '{owner}' must be owner:start:count", line_number + 1)));
        }
        let start = start.unwrap_or_default();
        let count = count.unwrap_or_default();
        if count == 0 || (start as u64 + count as u64) > (u32::MAX as u64) + 1 {
            return Err(UserNamespaceMappingError::InvalidSubIdDatabase(format!("line {} for owner '{owner}' has zero length or overflows the ID space", line_number + 1)));
        }
        ranges.push(SubIdRange { owner: owner.into(), start, count });
    }
    ranges.sort_by_key(|r| r.start);
    for pair in ranges.windows(2) {
        let previous_end = pair[0].start as u64 + pair[0].count as u64;
        if previous_end > pair[1].start as u64 {
            return Err(UserNamespaceMappingError::InvalidSubIdDatabase(format!("overlapping subordinate ranges for owner '{owner}'")));
        }
    }
    Ok(ranges)
}

/// Build a root-remapped namespace map from durable reserved UID/GID extents.
///
/// `uid_start` and `gid_start` must already be reserved in persistent state;
/// this helper deliberately does not pick the first free range because an
/// in-memory allocator would collide after concurrent requests or restart.
pub fn plan_user_namespace_mapping(
    uid_ranges: &[SubIdRange],
    gid_ranges: &[SubIdRange],
    uid_start: u32,
    gid_start: u32,
    count: u32,
) -> Result<UserNamespaceMapping, UserNamespaceMappingError> {
    let uid_range = uid_ranges.iter().find(|r| r.contains(uid_start, count))
        .ok_or(UserNamespaceMappingError::OutsideReservedRange { kind: "uid" })?;
    let gid_range = gid_ranges.iter().find(|r| r.contains(gid_start, count))
        .ok_or(UserNamespaceMappingError::OutsideReservedRange { kind: "gid" })?;
    if uid_range.owner != gid_range.owner {
        return Err(UserNamespaceMappingError::OwnerMismatch);
    }
    let mapping = UserNamespaceMapping {
        uid: vec![IdMapping { inside_id: 0, outside_id: uid_start, length: count }],
        gid: vec![IdMapping { inside_id: 0, outside_id: gid_start, length: count }],
        setgroups: SetgroupsPolicy::Deny,
    };
    mapping.validate().map_err(|errors| UserNamespaceMappingError::InvalidMapping(errors.join("; ")))?;
    Ok(mapping)
}

/// A live process reference backed by a Linux pidfd. Holding this handle
/// prevents a PID-reuse race between map validation and procfs writes.
#[derive(Debug)]
pub struct TargetProcess {
    pid: u32,
    pidfd: OwnedFd,
}

impl TargetProcess {
    /// Open a pidfd for an existing process and bind it to its kernel PID identity.
    pub fn open(pid: u32) -> Result<Self, UserNamespaceMappingError> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Err(UserNamespaceMappingError::InvalidMapping("pid must be within the positive Linux pid_t range".into()));
        }
        // SAFETY: pidfd_open takes scalar arguments and returns a new descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
        if fd < 0 { return Err(std::io::Error::last_os_error().into()); }
        // SAFETY: successful pidfd_open transfers ownership of this descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        Self::from_pidfd(pidfd)
    }

    /// Bind an existing pidfd (for example the pidfd returned by `clone3`) to its PID.
    pub fn from_pidfd(pidfd: OwnedFd) -> Result<Self, UserNamespaceMappingError> {
        let fd = pidfd.as_raw_fd();
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
        let pid = parse_pidfd_pid(&info).ok_or_else(|| UserNamespaceMappingError::InvalidMapping("descriptor is not a live pidfd".into()))?;
        if pid == 0 { return Err(UserNamespaceMappingError::InvalidMapping("pidfd refers to an exited process".into())); }
        Ok(Self { pid, pidfd })
    }

    /// PID associated with this pidfd when it was opened.
    pub fn pid(&self) -> u32 { self.pid }

    /// Borrow the pidfd for poll, pidfd_send_signal and supervision.
    pub fn as_raw_fd(&self) -> RawFd { self.pidfd.as_raw_fd() }

    fn verify_live_identity(&self) -> Result<(), UserNamespaceMappingError> {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", self.pidfd.as_raw_fd()))?;
        let current = parse_pidfd_pid(&info).ok_or_else(|| UserNamespaceMappingError::InvalidMapping("pidfd no longer refers to a live process".into()))?;
        if current != self.pid {
            return Err(UserNamespaceMappingError::InvalidMapping("pidfd identity changed unexpectedly".into()));
        }
        Ok(())
    }
}

fn parse_pidfd_pid(info: &str) -> Option<u32> {
    info.lines().find_map(|line| {
        let value = line.strip_prefix("Pid:")?.trim();
        let pid = value.parse::<i64>().ok()?;
        (pid > 0 && pid <= u32::MAX as i64).then_some(pid as u32)
    })
}

/// Apply a validated mapping to an already-created process blocked before
/// entering user code. The caller must create it with `CLONE_NEWUSER`, request
/// a pidfd from `clone3`, and hold it behind a synchronization pipe until these
/// writes complete. The pidfd is revalidated immediately before procfs access.
///
/// Write order is intentional: `setgroups=deny` must precede `gid_map` for
/// unprivileged GID mapping. No process is started or released by this helper.
pub fn apply_user_namespace_mapping(
    target: &TargetProcess,
    mapping: &UserNamespaceMapping,
) -> Result<(), UserNamespaceMappingError> {
    apply_user_namespace_mapping_at(Path::new("/proc"), target, mapping)
}

fn apply_user_namespace_mapping_at(
    proc_root: &Path,
    target: &TargetProcess,
    mapping: &UserNamespaceMapping,
) -> Result<(), UserNamespaceMappingError> {
    mapping.validate().map_err(|e| UserNamespaceMappingError::InvalidMapping(e.join("; ")))?;
    target.verify_live_identity()?;
    let process_dir = proc_root.join(target.pid.to_string());
    let setgroups = process_dir.join("setgroups");
    let uid_map = process_dir.join("uid_map");
    let gid_map = process_dir.join("gid_map");

    write_map_file(&setgroups, "deny\n")?;
    write_map_file(&uid_map, &format_map(&mapping.uid))?;
    write_map_file(&gid_map, &format_map(&mapping.gid))?;
    Ok(())
}

fn write_map_file(path: &PathBuf, contents: &str) -> Result<(), std::io::Error> {
    // /proc/<pid> mapping files are kernel pseudo-files. `write` opens the
    // existing procfs endpoint and cannot create a replacement file.
    fs::write(path, contents)
}

fn format_map(mappings: &[IdMapping]) -> String {
    let mut out = String::new();
    for mapping in mappings {
        out.push_str(&format!("{} {} {}\n", mapping.inside_id, mapping.outside_id, mapping.length));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_runtime_api::UserNamespaceMapping;

    #[test]
    fn parses_and_sorts_only_the_selected_owner() {
        let parsed = parse_subid_ranges("other:1:10\nsvc:200000:65536\nsvc:100000:65536\n", "svc").unwrap();
        assert_eq!(parsed[0].start, 100000);
        assert_eq!(parsed[1].start, 200000);
    }

    #[test]
    fn rejects_overflow_zero_and_overlapping_ranges() {
        assert!(parse_subid_ranges("svc:4294967290:20\n", "svc").is_err());
        assert!(parse_subid_ranges("svc:100000:0\n", "svc").is_err());
        assert!(parse_subid_ranges("svc:100000:65536\nsvc:120000:65536\n", "svc").is_err());
    }

    #[test]
    fn plans_only_within_reserved_uid_and_gid_ranges() {
        let uid = parse_subid_ranges("svc:100000:65536\n", "svc").unwrap();
        let gid = parse_subid_ranges("svc:200000:65536\n", "svc").unwrap();
        let map = plan_user_namespace_mapping(&uid, &gid, 100000, 200000, 65536).unwrap();
        assert_eq!(map.uid[0].inside_id, 0);
        assert_eq!(map.uid[0].outside_id, 100000);
        assert_eq!(map.setgroups, SetgroupsPolicy::Deny);
        assert!(plan_user_namespace_mapping(&uid, &gid, 100001, 200000, 65536).is_err());
    }

    #[test]
    fn rejects_uid_and_gid_ranges_reserved_for_different_owners() {
        let uid = vec![SubIdRange { owner: "sovereign".into(), start: 100_000, count: 65_536 }];
        let gid = vec![SubIdRange { owner: "other-service".into(), start: 200_000, count: 65_536 }];
        assert!(matches!(
            plan_user_namespace_mapping(&uid, &gid, 100_000, 200_000, 65_536),
            Err(UserNamespaceMappingError::OwnerMismatch)
        ));
    }

    #[test]
    fn applies_setgroups_before_uid_and_gid_maps() {
        let dir = tempfile::tempdir().unwrap();
        let map = UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 100000, length: 65536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 200000, length: 65536 }],
            setgroups: SetgroupsPolicy::Deny,
        };
        let target = TargetProcess::open(std::process::id()).unwrap();
        let process_dir = dir.path().join(target.pid().to_string());
        fs::create_dir_all(&process_dir).unwrap();
        for file in ["setgroups", "uid_map", "gid_map"] {
            fs::write(process_dir.join(file), "").unwrap();
        }
        apply_user_namespace_mapping_at(dir.path(), &target, &map).unwrap();
        assert_eq!(fs::read_to_string(process_dir.join("setgroups")).unwrap(), "deny\n");
        assert_eq!(fs::read_to_string(process_dir.join("uid_map")).unwrap(), "0 100000 65536\n");
        assert_eq!(fs::read_to_string(process_dir.join("gid_map")).unwrap(), "0 200000 65536\n");
    }

    #[test]
    fn pidfd_is_required_to_apply_a_namespace_map() {
        let map = UserNamespaceMapping { uid: vec![], gid: vec![], setgroups: SetgroupsPolicy::Deny };
        let target = TargetProcess::open(std::process::id()).unwrap();
        assert!(apply_user_namespace_mapping(&target, &map).is_err());
    }
}
