//! Shared filesystem free-space measurement for readiness and work admission.

use std::path::Path;

/// Return available (unprivileged-user) megabytes on the filesystem holding
/// `path`. `None` means the path could not be inspected; callers must decide
/// whether uncertainty should fail closed.
#[cfg(unix)]
pub fn free_mb(path: &Path) -> Option<u64> {
    let stat = nix::sys::statvfs::statvfs(path).ok()?;
    let bytes = (stat.blocks_available() as u128) * (stat.block_size() as u128);
    Some((bytes / (1024 * 1024)).min(u64::MAX as u128) as u64)
}

#[cfg(not(unix))]
pub fn free_mb(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn reports_free_space_for_existing_directory() {
        let temp = tempfile::tempdir().unwrap();
        assert!(free_mb(temp.path()).is_some());
    }
}
