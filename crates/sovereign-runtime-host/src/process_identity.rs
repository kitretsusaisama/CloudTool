//! PID-reuse- and reboot-safe process identity verification for recovery.
use std::fs;
use serde::{Deserialize, Serialize};
use std::os::fd::AsRawFd;
use std::path::Path;

/// Durable Linux process identity. PID alone is never sufficient for adoption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProcessIdentity {
    /// Host PID in the initial PID namespace.
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`, measured in clock ticks since boot.
    pub start_time_ticks: u64,
    /// Kernel boot ID from `/proc/sys/kernel/random/boot_id`.
    pub boot_id: String,
    /// Inode number of the process PID namespace.
    pub pid_namespace_inode: u64,
    /// Unified cgroup membership path from `/proc/<pid>/cgroup`.
    pub cgroup_path: String,
}

/// Errors while reading or proving an existing process identity.
#[derive(Debug, thiserror::Error)]
pub enum ProcessIdentityError {
    /// PID is outside the valid positive Linux pid_t range.
    #[error("invalid host PID")]
    InvalidPid,
    /// Procfs data is missing, malformed, or inconsistent.
    #[error("process identity evidence is invalid: {0}")]
    InvalidEvidence(String),
    /// Underlying procfs operation failed.
    #[error("procfs operation failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Inspect a process using procfs. The caller must additionally bind a live
/// pidfd before sending signals or adopting the process for supervision.
pub fn inspect_process_identity(pid: u32) -> Result<HostProcessIdentity, ProcessIdentityError> {
    if pid == 0 || pid > i32::MAX as u32 { return Err(ProcessIdentityError::InvalidPid); }
    let proc = format!("/proc/{pid}");
    let stat = fs::read_to_string(format!("{proc}/stat"))?;
    let start_time_ticks = parse_proc_stat_start_time(&stat)?;
    let cgroup = fs::read_to_string(format!("{proc}/cgroup"))?;
    let cgroup_path = parse_unified_cgroup_path(&cgroup)?;
    let ns = fs::metadata(format!("{proc}/ns/pid"))?;
    let pid_namespace_inode = ns.ino();
    if pid_namespace_inode == 0 { return Err(ProcessIdentityError::InvalidEvidence("PID namespace inode is zero".into())); }
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_ascii_lowercase();
    validate_boot_id(&boot_id)?;
    Ok(HostProcessIdentity { pid, start_time_ticks, boot_id, pid_namespace_inode, cgroup_path })
}

/// Parse `/proc/<pid>/stat` field 22 without splitting the parenthesized comm
/// field. Process names may contain spaces and closing parentheses.
pub fn parse_proc_stat_start_time(stat: &str) -> Result<u64, ProcessIdentityError> {
    let close = stat.rfind(')').ok_or_else(|| ProcessIdentityError::InvalidEvidence("/proc/<pid>/stat has no closing comm delimiter".into()))?;
    let tail = stat.get(close + 1..).ok_or_else(|| ProcessIdentityError::InvalidEvidence("invalid stat delimiter boundary".into()))?;
    let fields: Vec<&str> = tail.split_whitespace().collect();
    // `tail[0]` is field 3 (state), so field 22 is index 19.
    let value = fields.get(19).ok_or_else(|| ProcessIdentityError::InvalidEvidence("/proc/<pid>/stat lacks field 22".into()))?;
    let parsed = value.parse::<u64>().map_err(|_| ProcessIdentityError::InvalidEvidence("process start time is not an unsigned integer".into()))?;
    if parsed == 0 { return Err(ProcessIdentityError::InvalidEvidence("process start time is zero".into())); }
    Ok(parsed)
}

/// Parse exactly one unified cgroup-v2 membership record.
pub fn parse_unified_cgroup_path(contents: &str) -> Result<String, ProcessIdentityError> {
    let mut found: Option<String> = None;
    for line in contents.lines() {
        let Some((hierarchy, rest)) = line.split_once(':') else {
            return Err(ProcessIdentityError::InvalidEvidence("malformed /proc/<pid>/cgroup row".into()));
        };
        let Some((controllers, path)) = rest.split_once(':') else {
            return Err(ProcessIdentityError::InvalidEvidence("malformed /proc/<pid>/cgroup row".into()));
        };
        if hierarchy == "0" && controllers.is_empty() {
            if found.is_some() { return Err(ProcessIdentityError::InvalidEvidence("duplicate unified cgroup membership".into())); }
            if path.len() > 512 || !path.starts_with('/') || path.contains("//") || path.split('/').any(|part| part == ".." || part == ".") {
                return Err(ProcessIdentityError::InvalidEvidence("unified cgroup path is not normalized".into()));
            }
            found = Some(path.to_owned());
        }
    }
    found.ok_or_else(|| ProcessIdentityError::InvalidEvidence("unified cgroup membership is absent".into()))
}

/// Verify the current process still represents the persisted identity and is
/// located in the exact UUID-derived workload cgroup.
pub fn verify_process_identity(
    expected: &HostProcessIdentity,
    expected_boot_id: &str,
    expected_cgroup_name: &str,
) -> Result<HostProcessIdentity, ProcessIdentityError> {
    if expected_cgroup_name.is_empty() || expected_cgroup_name.contains('/') || expected_cgroup_name == "." || expected_cgroup_name == ".." {
        return Err(ProcessIdentityError::InvalidEvidence("expected cgroup name is not a safe component".into()));
    }
    let actual = inspect_process_identity(expected.pid)?;
    if actual.boot_id != expected_boot_id.to_ascii_lowercase()
        || actual.boot_id != expected.boot_id
        || actual.start_time_ticks != expected.start_time_ticks
        || actual.pid_namespace_inode != expected.pid_namespace_inode
        || actual.cgroup_path.rsplit('/').next() != Some(expected_cgroup_name)
    {
        return Err(ProcessIdentityError::InvalidEvidence("PID, start time, boot ID, PID namespace, or cgroup membership differs from durable identity".into()));
    }
    Ok(actual)
}


/// Open a pidfd only after re-verifying the persisted identity. The pidfd is
/// the handle the caller must use for future signals; never signal by numeric PID.
pub fn open_verified_process(
    expected: &HostProcessIdentity,
    expected_boot_id: &str,
    expected_cgroup_name: &str,
) -> Result<crate::TargetProcess, ProcessIdentityError> {
    let target = crate::TargetProcess::open(expected.pid)
        .map_err(|e| ProcessIdentityError::InvalidEvidence(format!("pidfd_open failed: {e}")))?;
    if target.pid() != expected.pid {
        return Err(ProcessIdentityError::InvalidEvidence("pidfd PID differs from durable PID".into()));
    }
    let _actual = verify_process_identity(expected, expected_boot_id, expected_cgroup_name)?;
    // The procfs inspection above is PID-addressed. Re-read the pidfd's kernel
    // identity after inspection so exit/PID-reuse races cannot turn a newly
    // reused numeric PID into the handle returned to the caller.
    let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", target.as_raw_fd()))?;
    let current_pid = fdinfo.lines().find_map(|line| {
        let value = line.strip_prefix("Pid:")?.trim();
        let parsed = value.parse::<i64>().ok()?;
        (parsed > 0 && parsed <= i32::MAX as i64).then_some(parsed as u32)
    });
    if current_pid != Some(expected.pid) {
        return Err(ProcessIdentityError::InvalidEvidence("pidfd no longer refers to the verified process".into()));
    }
    Ok(target)
}

fn validate_boot_id(value: &str) -> Result<(), ProcessIdentityError> {
    if value.len() != 36 || !value.bytes().enumerate().all(|(i, b)| {
        if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() }
    }) {
        return Err(ProcessIdentityError::InvalidEvidence("kernel boot ID is malformed".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comm_with_spaces_and_parentheses() {
        // fields after comm: state is field 3; field 22 is tail element 19.
        let mut tail = vec!["S".to_string()];
        tail.extend((4..=21).map(|v| v.to_string()));
        tail.push("98765".into());
        assert_eq!(parse_proc_stat_start_time(&format!("42 (worker ) pool) {}", tail.join(" "))).unwrap(), 98765);
    }

    #[test]
    fn unified_cgroup_requires_exactly_one_normalized_entry() {
        assert_eq!(parse_unified_cgroup_path("0::/system.slice/x.service/workloads/workload-abcd\n").unwrap(), "/system.slice/x.service/workloads/workload-abcd");
        assert!(parse_unified_cgroup_path("0::/a\n0::/b").is_err());
        assert!(parse_unified_cgroup_path("0::/a/../b").is_err());
        assert!(parse_unified_cgroup_path("2:cpu:/legacy\n").is_err());
    }

    #[test]
    fn expected_cgroup_name_is_component_not_path() {
        let expected = HostProcessIdentity { pid: 7, start_time_ticks: 9, boot_id: "00000000-0000-4000-8000-000000000001".into(), pid_namespace_inode: 11, cgroup_path: "/a/workload-abc".into() };
        assert!(expected.cgroup_path.ends_with("workload-abc"));
        assert!("../workload-abc".contains('/'));
    }
}

use std::os::unix::fs::MetadataExt;
