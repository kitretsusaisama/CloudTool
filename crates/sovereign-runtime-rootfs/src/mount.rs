//! Namespace-local mount preparation for one OCI workload root.
//!
//! The broker prepares and opens every trusted host path before `clone3`.
//! The single-threaded agent then inherits those descriptors and performs the
//! mount operations only after entering the workload's user/mount/PID
//! namespaces. No arbitrary filesystem type or mount option is accepted.

use crate::{escape_overlay_mount_path, OverlayLayout};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

const MAX_VOLUME_MOUNTS: usize = 64;
const MAX_DESTINATION_BYTES: usize = 4096;
const TMPFS_DEV_BYTES: u64 = 16 * 1024 * 1024;
const TMPFS_SHM_BYTES: u64 = 64 * 1024 * 1024;
const TMPFS_RUN_BYTES: u64 = 16 * 1024 * 1024;
const TMPFS_TMP_BYTES: u64 = 64 * 1024 * 1024;
const TMPFS_SYS_BYTES: u64 = 4 * 1024 * 1024;
const TMPFS_DEV_INODES: u64 = 128;
const TMPFS_SHM_INODES: u64 = 4096;
const TMPFS_RUN_INODES: u64 = 4096;
const TMPFS_TMP_INODES: u64 = 16_384;
const TMPFS_SYS_INODES: u64 = 256;

// Linux statvfs mount flags. These values are part of the Linux UAPI and are
// kept local rather than depending on libc exposing optional ST_* constants.
const ST_RDONLY: u64 = 1;
const ST_NOSUID: u64 = 2;
const ST_NODEV: u64 = 4;
const ST_NOEXEC: u64 = 8;

// Linux filesystem magic values from <linux/magic.h>.
const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;
const PROC_SUPER_MAGIC: i64 = 0x9fa0;
const TMPFS_SUPER_MAGIC: i64 = 0x0102_1994;
const DEVPTS_SUPER_MAGIC: i64 = 0x1cd1;

/// A broker-approved data-volume bind mount.
///
/// Version 1 permits directory sources beneath `MountNamespacePlan::volume_root`
/// only. Mounts are non-recursive and are always `nosuid,nodev,noexec`; callers
/// may additionally request read-only access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeMountSpec {
    /// Source directory beneath the configured Sovereign volume root.
    pub source: PathBuf,
    /// Absolute destination directory inside the container rootfs.
    pub destination: PathBuf,
    /// Whether the mounted volume must be read-only.
    pub read_only: bool,
}

/// Complete, constrained mount plan for the P08 namespace lifecycle probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountNamespacePlan {
    /// Verified OCI-composed rootfs and per-workload OverlayFS directories.
    pub layout: OverlayLayout,
    /// Root directory containing only Sovereign-managed named volumes.
    pub volume_root: PathBuf,
    /// Data volumes to bind into the rootfs.
    pub volumes: Vec<VolumeMountSpec>,
    /// Mount the composed rootfs read-only (runtime-managed mounts remain separate).
    pub read_only_root: bool,
}

impl MountNamespacePlan {
    /// Validate structure, destination policy and bounded mount count.
    pub fn validate(&self) -> Result<(), MountNamespaceError> {
        self.layout.validate().map_err(MountNamespaceError::InvalidPlan)?;
        if !self.volume_root.is_absolute() {
            return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "volume root must be absolute")));
        }
        if self.volumes.len() > MAX_VOLUME_MOUNTS {
            return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, format!("volume mount count exceeds {MAX_VOLUME_MOUNTS}"))));
        }
        let mut destinations: Vec<&Path> = Vec::with_capacity(self.volumes.len());
        for volume in &self.volumes {
            if !volume.source.is_absolute() {
                return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "volume source must be absolute")));
            }
            validate_container_destination(&volume.destination)?;
            if volume.destination.as_os_str().as_bytes().len() > MAX_DESTINATION_BYTES {
                return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "volume destination exceeds path limit")));
            }
            if destinations.iter().any(|existing| volume.destination.starts_with(existing) || existing.starts_with(&volume.destination)) {
                return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "nested or duplicate volume destinations are not supported")));
            }
            destinations.push(&volume.destination);
        }
        Ok(())
    }
}

/// Result of preparing and cleanly tearing down a namespace-local mount tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountNamespaceProbeReport {
    /// Mount-namespace identity observed from the host PID namespace.
    pub mount_namespace: String,
    /// Filesystem types mounted during the probe.
    pub mounted_filesystems: Vec<String>,
    /// Number of approved volume bind mounts.
    pub volume_mounts: usize,
    /// Whether the main OverlayFS root was mounted read-only.
    pub read_only_root: bool,
    /// True only after every mount was explicitly unmounted in reverse order.
    pub cleanup_completed: bool,
}

/// Failure preparing, mounting or tearing down a workload mount namespace.
#[derive(Debug, Error)]
pub enum MountNamespaceError {
    /// The requested mount plan violates the runtime's constrained policy.
    #[error("invalid mount namespace plan: {0}")]
    InvalidPlan(#[source] io::Error),
    /// A configured store path is missing, symlinked, or not a directory.
    #[error("unsafe mount source path: {0}")]
    UnsafePath(String),
    /// Filesystem or mount syscall failed.
    #[error("mount namespace operation failed: {0}")]
    Io(#[from] io::Error),
    /// At least one mount remained busy during explicit teardown.
    #[error("mount namespace teardown did not complete: {0}")]
    Cleanup(String),
}

/// Root-owned, descriptor-pinned inputs inherited by the namespace child.
///
/// This type is intentionally not serializable. The JSON plan is validated and
/// converted into open descriptors in the privileged agent before `clone3`.
#[derive(Debug)]
pub struct PreparedMountNamespacePlan {
    lower: OwnedFd,
    upper: OwnedFd,
    work: OwnedFd,
    merged: OwnedFd,
    devices: Vec<DeviceSource>,
    volumes: Vec<PreparedVolume>,
    read_only_root: bool,
}

#[derive(Debug)]
struct DeviceSource {
    name: &'static str,
    source: OwnedFd,
    major: u32,
    minor: u32,
}

#[derive(Debug)]
struct PreparedVolume {
    source: OwnedFd,
    destination: PathBuf,
    read_only: bool,
}

/// Validate paths, open all source directories and provision mountpoints.
///
/// This must run in the privileged broker/agent before entering the child
/// user namespace. FDs are opened with no-follow semantics and inherited by
/// the dedicated single-threaded executor.
pub fn prepare_mount_namespace(plan: &MountNamespacePlan) -> Result<PreparedMountNamespacePlan, MountNamespaceError> {
    plan.validate()?;

    let lower_path = plan.layout.lower_dirs.first().ok_or_else(|| MountNamespaceError::UnsafePath("overlay layout has no lower directory".into()))?;
    let lower = open_real_directory(lower_path)?;
    let upper = open_real_directory(&plan.layout.upper_dir)?;
    let work = open_real_directory(&plan.layout.work_dir)?;
    let merged = open_real_directory(&plan.layout.merged_dir)?;

    let volume_root = open_real_directory(&plan.volume_root)?;
    let volume_root_meta = fs::File::from(volume_root.try_clone_to_owned()?).metadata()?;
    if !volume_root_meta.is_dir()
        || volume_root_meta.uid() != 0
        || volume_root_meta.permissions().mode() & 0o022 != 0
    {
        return Err(MountNamespaceError::UnsafePath("volume root must be a real root-owned directory not writable by group/other".into()));
    }
    // A volume source must be on the same mount as the configured volume
    // root. This rejects a bind mount or submount inserted below the managed
    // root, even when it happens to use the same underlying st_dev.
    let volume_root_mount_id = fd_mount_id(volume_root.as_raw_fd())?;

    let mut volumes = Vec::with_capacity(plan.volumes.len());
    for volume in &plan.volumes {
        let relative = volume.source.strip_prefix(&plan.volume_root)
            .map_err(|_| MountNamespaceError::UnsafePath(format!("volume source {} is outside the configured volume root", volume.source.display())))?;
        let source = open_directory_beneath(volume_root.as_raw_fd(), relative)?;
        let source_mount_id = fd_mount_id(source.as_raw_fd())?;
        if source_mount_id != volume_root_mount_id {
            return Err(MountNamespaceError::UnsafePath(format!(
                "volume source {} crosses a mount boundary below the configured volume root",
                volume.source.display(),
            )));
        }
        let source_metadata = fs::File::from(source.try_clone_to_owned()?).metadata()?;
        if source_metadata.uid() != plan.layout.mapped_root_uid
            || source_metadata.gid() != plan.layout.mapped_root_gid
            || source_metadata.permissions().mode() & 0o022 != 0
        {
            return Err(MountNamespaceError::UnsafePath(format!(
                "volume source {} must be owned by mapped container root {}:{} and not writable by group/other",
                volume.source.display(), plan.layout.mapped_root_uid, plan.layout.mapped_root_gid,
            )));
        }
        volumes.push(PreparedVolume {
            source,
            destination: volume.destination.clone(),
            read_only: volume.read_only,
        });
    }

    let host_dev = open_real_directory(Path::new("/dev"))?;
    let devices = [
        ("null", 1u32, 3u32),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
    ].into_iter().map(|(name, major, minor)| open_device(&host_dev, name, major, minor)).collect::<Result<Vec<_>, _>>()?;

    // Mountpoint directories must exist in upperdir before a read-only overlay
    // is mounted. Creating them descriptor-relatively avoids following image
    // symlinks such as /proc -> /host/proc.
    for path in ["proc", "sys", "dev", "dev/pts", "dev/shm", "run", "tmp"] {
        ensure_upper_directory(&plan.layout.upper_dir, path, plan.layout.mapped_root_uid, plan.layout.mapped_root_gid, true)?;
    }
    for volume in &plan.volumes {
        let relative = volume.destination.strip_prefix("/").expect("validated absolute destination");
        ensure_upper_directory(&plan.layout.upper_dir, relative.to_str().ok_or_else(|| MountNamespaceError::UnsafePath("volume destination is not UTF-8".into()))?, plan.layout.mapped_root_uid, plan.layout.mapped_root_gid, false)?;
    }

    Ok(PreparedMountNamespacePlan { lower, upper, work, merged, devices, volumes, read_only_root: plan.read_only_root })
}

impl PreparedMountNamespacePlan {
    /// Execute the constrained mount sequence in the already-created mount and
    /// user namespaces. It explicitly unmounts all mounts before returning.
    pub fn execute_probe(&self) -> Result<Vec<String>, MountNamespaceError> {
        make_mounts_private()?;
        let mut stack = MountStack::default();
        let result = self.mount_all(&mut stack);
        match result {
            Ok(filesystems) => {
                stack.cleanup()?;
                Ok(filesystems)
            }
            Err(error) => {
                let cleanup = stack.cleanup();
                if let Err(cleanup_error) = cleanup {
                    return Err(MountNamespaceError::Cleanup(format!("original error: {error}; cleanup error: {cleanup_error}")));
                }
                Err(error)
            }
        }
    }

    fn mount_all(&self, stack: &mut MountStack) -> Result<Vec<String>, MountNamespaceError> {
        let lower = fd_path(self.lower.as_raw_fd())?;
        let upper = fd_path(self.upper.as_raw_fd())?;
        let work = fd_path(self.work.as_raw_fd())?;
        let options = CString::new(format!(
            "lowerdir={},upperdir={},workdir={},userxattr,redirect_dir=off,metacopy=off,index=off",
            escape_overlay_mount_path(Path::new(lower.to_str().unwrap_or_default()))?,
            escape_overlay_mount_path(Path::new(upper.to_str().unwrap_or_default()))?,
            escape_overlay_mount_path(Path::new(work.to_str().unwrap_or_default()))?,
        )).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "overlay options contain NUL"))?;
        let overlay_flags = libc::MS_NODEV | libc::MS_NOSUID | if self.read_only_root { libc::MS_RDONLY } else { 0 };
        let root = mount_and_track(
            stack,
            self.merged.as_raw_fd(),
            Some(c"overlay"),
            Some(c"overlay"),
            overlay_flags,
            Some(&options),
            "overlay",
        )?;

        // `self.merged` is the covered mountpoint directory, not the mounted
        // OverlayFS root. `mount_and_track` returns an open_tree() descriptor
        // for the mounted tree, which is the safe dirfd for every child path.
        let proc_dir = ensure_dir_at(root.as_raw_fd(), "proc", 0o755)?;
        let sys_dir = ensure_dir_at(root.as_raw_fd(), "sys", 0o755)?;
        let dev_dir = ensure_dir_at(root.as_raw_fd(), "dev", 0o755)?;
        let run_dir = ensure_dir_at(root.as_raw_fd(), "run", 0o755)?;
        let tmp_dir = ensure_dir_at(root.as_raw_fd(), "tmp", 0o1777)?;

        // Procfs is tied to the child's PID namespace, never inherited from the host.
        let proc_root = mount_and_track(
            stack, proc_dir.as_raw_fd(), Some(c"proc"), Some(c"proc"),
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            Some(c"hidepid=2"), "proc",
        )?;

        let sys_root = mount_tmpfs(stack, sys_dir, "sys", TMPFS_SYS_BYTES, TMPFS_SYS_INODES, 0o555, true, Some(libc::MS_RDONLY))?;
        let dev_root = mount_tmpfs(stack, dev_dir, "dev", TMPFS_DEV_BYTES, TMPFS_DEV_INODES, 0o755, false, None)?;
        let run_root = mount_tmpfs(stack, run_dir, "run", TMPFS_RUN_BYTES, TMPFS_RUN_INODES, 0o755, true, None)?;
        let tmp_root = mount_tmpfs(stack, tmp_dir, "tmp", TMPFS_TMP_BYTES, TMPFS_TMP_INODES, 0o1777, true, None)?;

        // /dev is a fresh tmpfs. Only an allowlisted set of conventional
        // character devices is exposed; no host /dev tree or device directory
        // is bind-mounted into the workload.
        for device in &self.devices {
            let target = create_file_at(dev_root.as_raw_fd(), device.name, 0o666)?;
            let device_mount = bind_mount(stack, device.source.as_raw_fd(), target, false, false)?;
            verify_device_mount(&device_mount, device.major, device.minor, device.name)?;
            verify_mount_flags(&device_mount, ST_NOSUID, ST_RDONLY | ST_NODEV, "device bind mount")?;
        }

        let pts_dir = ensure_dir_at(dev_root.as_raw_fd(), "pts", 0o755)?;
        let devpts_root = mount_and_track(
            stack, pts_dir.as_raw_fd(), Some(c"devpts"), Some(c"devpts"),
            libc::MS_NOSUID | libc::MS_NOEXEC,
            Some(c"newinstance,ptmxmode=0666,mode=0620,gid=0,max=1024"), "devpts",
        )?;
        // /dev is a fresh tmpfs, so a collision indicates an invalid sequence.
        if unsafe { libc::symlinkat(c"pts/ptmx".as_ptr(), dev_root.as_raw_fd(), c"ptmx".as_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let shm_dir = ensure_dir_at(dev_root.as_raw_fd(), "shm", 0o1777)?;
        let shm_root = mount_tmpfs(stack, shm_dir, "dev-shm", TMPFS_SHM_BYTES, TMPFS_SHM_INODES, 0o1777, true, None)?;

        for volume in &self.volumes {
            let relative = volume.destination.strip_prefix("/")
                .map_err(|_| MountNamespaceError::UnsafePath("volume destination is not absolute".into()))?;
            let relative = relative.to_str().ok_or_else(|| MountNamespaceError::UnsafePath("volume destination is not UTF-8".into()))?;
            let target = open_directory_beneath(root.as_raw_fd(), Path::new(relative))?;
            let mounted = bind_mount(stack, volume.source.as_raw_fd(), target, volume.read_only, true)?;
            verify_filesystem(&mounted, None, "volume bind mount")?;
            verify_mount_flags(
                &mounted,
                ST_NOSUID | ST_NODEV | ST_NOEXEC | if volume.read_only { ST_RDONLY } else { 0 },
                if volume.read_only { 0 } else { ST_RDONLY },
                "volume bind mount",
            )?;
        }

        // Do not report a successful probe just because mount(2) returned 0.
        // Verify the effective per-mount flags and filesystem types from the
        // mounted objects themselves before returning success to the broker.
        verify_filesystem(&root, Some(OVERLAYFS_SUPER_MAGIC), "root OverlayFS")?;
        verify_mount_flags(
            &root,
            ST_NOSUID | ST_NODEV | if self.read_only_root { ST_RDONLY } else { 0 },
            if self.read_only_root { 0 } else { ST_RDONLY },
            "root OverlayFS",
        )?;
        verify_filesystem(&proc_root, Some(PROC_SUPER_MAGIC), "procfs")?;
        verify_mount_flags(&proc_root, ST_RDONLY | ST_NOSUID | ST_NODEV | ST_NOEXEC, 0, "procfs")?;
        verify_filesystem(&sys_root, Some(TMPFS_SUPER_MAGIC), "sys tmpfs")?;
        verify_mount_flags(&sys_root, ST_RDONLY | ST_NOSUID | ST_NODEV | ST_NOEXEC, 0, "sys tmpfs")?;
        verify_filesystem(&dev_root, Some(TMPFS_SUPER_MAGIC), "dev tmpfs")?;
        verify_mount_flags(&dev_root, ST_NOSUID | ST_NOEXEC, ST_RDONLY | ST_NODEV, "dev tmpfs")?;
        verify_filesystem(&run_root, Some(TMPFS_SUPER_MAGIC), "run tmpfs")?;
        verify_mount_flags(&run_root, ST_NOSUID | ST_NODEV | ST_NOEXEC, ST_RDONLY, "run tmpfs")?;
        verify_filesystem(&tmp_root, Some(TMPFS_SUPER_MAGIC), "tmp tmpfs")?;
        verify_mount_flags(&tmp_root, ST_NOSUID | ST_NODEV | ST_NOEXEC, ST_RDONLY, "tmp tmpfs")?;
        verify_filesystem(&devpts_root, Some(DEVPTS_SUPER_MAGIC), "devpts")?;
        verify_mount_flags(&devpts_root, ST_NOSUID | ST_NOEXEC, ST_RDONLY, "devpts")?;
        verify_filesystem(&shm_root, Some(TMPFS_SUPER_MAGIC), "dev-shm tmpfs")?;
        verify_mount_flags(&shm_root, ST_NOSUID | ST_NODEV | ST_NOEXEC, ST_RDONLY, "dev-shm tmpfs")?;

        let mut filesystems = vec![
            "overlay".into(), "proc".into(), "tmpfs:sys".into(), "tmpfs:dev".into(),
            "tmpfs:run".into(), "tmpfs:tmp".into(), "devpts".into(), "tmpfs:dev-shm".into(),
            "bind:devices".into(),
        ];
        if !self.volumes.is_empty() {
            filesystems.push("bind:volumes".into());
        }
        Ok(filesystems)
    }

}

fn validate_container_destination(path: &Path) -> Result<(), MountNamespaceError> {
    if !path.is_absolute() || path.as_os_str().as_bytes().len() > MAX_DESTINATION_BYTES {
        return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "volume destination must be an absolute path within the configured path limit")));
    }
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "volume destination must start at root")));
    }
    for component in components {
        if !matches!(component, Component::Normal(_)) {
            return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::InvalidInput, "volume destination cannot contain dot, parent or prefix components")));
        }
    }
    let first = path.components().nth(1).and_then(|c| match c { Component::Normal(value) => value.to_str(), _ => None });
    if matches!(first, Some("proc" | "sys" | "dev" | "run" | "tmp")) {
        return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::PermissionDenied, "data volumes cannot replace runtime-managed /proc, /sys, /dev, /run or /tmp mounts")));
    }
    if path == Path::new("/") {
        return Err(MountNamespaceError::InvalidPlan(io::Error::new(io::ErrorKind::PermissionDenied, "a data volume cannot replace the container root")));
    }
    Ok(())
}

fn open_real_directory(path: &Path) -> Result<OwnedFd, MountNamespaceError> {
    crate::path::open_root(path).map_err(|error| MountNamespaceError::UnsafePath(format!("{}: {error}", path.display())))
}

fn fd_mount_id(fd: i32) -> Result<u64, MountNamespaceError> {
    let info_path = format!("/proc/self/fdinfo/{fd}");
    let contents = fs::read_to_string(&info_path)
        .map_err(|error| MountNamespaceError::UnsafePath(format!("cannot inspect mount identity for descriptor {fd}: {error}")))?;
    let mount_id = contents.lines().find_map(|line| {
        line.strip_prefix("mnt_id:")?.trim().parse::<u64>().ok()
    });
    mount_id.ok_or_else(|| MountNamespaceError::UnsafePath(format!("descriptor {fd} has no kernel mount identity")))
}

fn open_directory_beneath(root_fd: i32, relative: &Path) -> Result<OwnedFd, MountNamespaceError> {
    if relative.as_os_str().is_empty() || relative.components().any(|component| !matches!(component, Component::Normal(_))) {
        return Err(MountNamespaceError::UnsafePath("directory path must contain only normal relative components".into()));
    }
    // SAFETY: the root descriptor is an open directory and is duplicated for
    // this traversal. Every component is opened with O_NOFOLLOW.
    let duplicated = unsafe { libc::fcntl(root_fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicated < 0 { return Err(io::Error::last_os_error().into()); }
    let mut current = unsafe { OwnedFd::from_raw_fd(duplicated) };
    for component in relative.components() {
        let Component::Normal(name) = component else { unreachable!() };
        let name = CString::new(name.as_bytes()).map_err(|_| MountNamespaceError::UnsafePath("path component contains NUL".into()))?;
        // SAFETY: current is a live directory descriptor and name is NUL-terminated.
        let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 { return Err(io::Error::last_os_error().into()); }
        // SAFETY: openat returned a new descriptor.
        current = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(current)
}

fn open_device(dev_root: &OwnedFd, name: &'static str, expected_major: u32, expected_minor: u32) -> Result<DeviceSource, MountNamespaceError> {
    let c_name = CString::new(name).expect("static device name");
    // Resolve beneath the already-open, symlink-free /dev directory. The
    // descriptor pins the device inode rather than relying on a later path
    // lookup through a potentially replaced /dev entry.
    let fd = unsafe { libc::openat(dev_root.as_raw_fd(), c_name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 { return Err(MountNamespaceError::UnsafePath(format!("required safe device /dev/{name} is unavailable: {}", io::Error::last_os_error()))); }
    // SAFETY: fd is newly opened and owned here.
    let source = unsafe { OwnedFd::from_raw_fd(fd) };
    let metadata = fs::File::from(source.try_clone_to_owned()?).metadata()?;
    if !metadata.file_type().is_char_device() || metadata.uid() != 0 || metadata.rdev() != linux_makedev(expected_major, expected_minor) {
        return Err(MountNamespaceError::UnsafePath(format!("/dev/{name} is not the expected root-owned character device")));
    }
    Ok(DeviceSource { name, source, major: expected_major, minor: expected_minor })
}

fn linux_makedev(major: u32, minor: u32) -> u64 {
    ((major as u64 & 0x0fff) << 8)
        | (minor as u64 & 0x00ff)
        | ((minor as u64 & 0xffff_ff00) << 12)
        | ((major as u64 & 0xffff_f000) << 32)
}

fn ensure_upper_directory(upper_path: &Path, relative: &str, uid: u32, gid: u32, normalize_runtime_mountpoint: bool) -> Result<(), MountNamespaceError> {
    let root = open_real_directory(upper_path)?;
    let mut current = root;
    for component in Path::new(relative).components() {
        let Component::Normal(name) = component else {
            return Err(MountNamespaceError::UnsafePath("upper mountpoint path must be relative and normalized".into()));
        };
        let name_c = CString::new(name.as_bytes()).map_err(|_| MountNamespaceError::UnsafePath("mountpoint component contains NUL".into()))?;
        // SAFETY: current refers to an open directory and name is NUL-terminated.
        let created = if unsafe { libc::mkdirat(current.as_raw_fd(), name_c.as_ptr(), 0o755) } == 0 {
            true
        } else {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists { return Err(error.into()); }
            false
        };
        // SAFETY: openat returns a descriptor for the named component; symlinks
        // and non-directory objects are rejected.
        let raw = unsafe { libc::openat(current.as_raw_fd(), name_c.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if raw < 0 { return Err(io::Error::last_os_error().into()); }
        // SAFETY: raw is a newly owned descriptor.
        let next = unsafe { OwnedFd::from_raw_fd(raw) };
        // Runtime-managed mountpoints are normalized on every start. A prior
        // container may have chmod/chowned /proc, /dev or /tmp in its writable
        // layer; accepting that stale metadata can make mounts inaccessible or
        // let an untrusted owner race later mountpoint creation. Volume targets
        // are only checked for a real directory and retain application metadata.
        if created || normalize_runtime_mountpoint {
            // Open a normal directory FD for fchown/fchmod; O_PATH descriptors
            // do not support those operations on all libc/kernel combinations.
            let writable = unsafe { libc::openat(current.as_raw_fd(), name_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
            if writable < 0 { return Err(io::Error::last_os_error().into()); }
            let writable = unsafe { OwnedFd::from_raw_fd(writable) };
            if unsafe { libc::fchown(writable.as_raw_fd(), uid, gid) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            if normalize_runtime_mountpoint && unsafe { libc::fchmod(writable.as_raw_fd(), 0o755) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        current = next;
    }
    Ok(())
}

fn ensure_dir_at(root_fd: i32, relative: &str, mode: u32) -> Result<OwnedFd, MountNamespaceError> {
    open_or_create_path(root_fd, relative, mode, true)
}

fn create_file_at(root_fd: i32, name: &str, mode: u32) -> Result<OwnedFd, MountNamespaceError> {
    let name_c = CString::new(name).map_err(|_| MountNamespaceError::UnsafePath("device name contains NUL".into()))?;
    // Create the covered regular file first; O_PATH ignores O_CREAT on Linux.
    // SAFETY: root_fd is an open directory and name is a single component.
    let created = unsafe { libc::openat(root_fd, name_c.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode) };
    if created < 0 { return Err(io::Error::last_os_error().into()); }
    unsafe { libc::close(created) };
    // SAFETY: reopen the exact new regular file as an O_PATH mount target.
    let raw = unsafe { libc::openat(root_fd, name_c.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 { return Err(io::Error::last_os_error().into()); }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn open_or_create_path(root_fd: i32, relative: &str, mode: u32, final_directory: bool) -> Result<OwnedFd, MountNamespaceError> {
    let path = Path::new(relative);
    if path.is_absolute() || path.as_os_str().is_empty() || path.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(MountNamespaceError::UnsafePath("mountpoint path must be normalized and relative".into()));
    }
    let duplicated = unsafe { libc::fcntl(root_fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicated < 0 { return Err(io::Error::last_os_error().into()); }
    let mut current = unsafe { OwnedFd::from_raw_fd(duplicated) };
    let parts: Vec<_> = path.components().collect();
    for (index, component) in parts.iter().enumerate() {
        let Component::Normal(name) = component else { unreachable!() };
        let name_c = CString::new(name.as_bytes()).map_err(|_| MountNamespaceError::UnsafePath("mountpoint component contains NUL".into()))?;
        let last = index + 1 == parts.len();
        if !last || final_directory {
            // SAFETY: current is a directory descriptor; the component cannot be a symlink.
            if unsafe { libc::mkdirat(current.as_raw_fd(), name_c.as_ptr(), mode) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists { return Err(error.into()); }
            }
        }
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC | if !last || final_directory { libc::O_DIRECTORY } else { 0 };
        // SAFETY: openat returns a descriptor pinned to this component.
        let raw = unsafe { libc::openat(current.as_raw_fd(), name_c.as_ptr(), flags) };
        if raw < 0 { return Err(io::Error::last_os_error().into()); }
        current = unsafe { OwnedFd::from_raw_fd(raw) };
    }
    Ok(current)
}

fn fd_path(fd: i32) -> io::Result<CString> {
    CString::new(format!("/proc/self/fd/{fd}")).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid file descriptor path"))
}

fn make_mounts_private() -> io::Result<()> {
    // SAFETY: mount propagation change is confined to the child's new mount namespace.
    let result = unsafe { libc::mount(std::ptr::null(), c"/".as_ptr(), std::ptr::null(), libc::MS_REC | libc::MS_PRIVATE, std::ptr::null()) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn mount_raw(source: Option<&CStr>, target: &CStr, fs_type: Option<&CStr>, flags: libc::c_ulong, data: Option<&CStr>) -> io::Result<()> {
    // SAFETY: all C strings remain alive for the syscall and optional pointers
    // are null when the mount(2) field is omitted.
    let result = unsafe {
        libc::mount(
            source.map_or(std::ptr::null(), CStr::as_ptr),
            target.as_ptr(),
            fs_type.map_or(std::ptr::null(), CStr::as_ptr),
            flags,
            data.map_or(std::ptr::null(), |value| value.as_ptr().cast()),
        )
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn duplicate_fd(fd: i32) -> io::Result<OwnedFd> {
    // SAFETY: fd is a live descriptor supplied by the prepared mount plan.
    let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if raw < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: fcntl returned a new descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn unmount_fd(fd: i32) -> io::Result<()> {
    let path = fd_path(fd)?;
    // The descriptor points at the pre-mount target directory. The procfs
    // magic link resolves through the mountpoint to the currently attached
    // mount; unlike a retained open_tree FD, it does not pin that mount tree.
    if unsafe { libc::umount2(path.as_ptr(), 0) } == 0 { Ok(()) }
    else { Err(io::Error::last_os_error()) }
}

fn mount_and_track(
    stack: &mut MountStack,
    target_fd: i32,
    source: Option<&CStr>,
    fs_type: Option<&CStr>,
    flags: libc::c_ulong,
    data: Option<&CStr>,
    label: &'static str,
) -> Result<OwnedFd, MountNamespaceError> {
    // Duplicate the original mountpoint before the side effect. This is the
    // cleanup handle; the open_tree descriptor returned below is transient
    // and must be dropped before umount to avoid pinning the mounted tree.
    let cleanup_target = duplicate_fd(target_fd)?;
    let target_path = fd_path(target_fd)?;
    mount_raw(source, &target_path, fs_type, flags, data)?;
    let mounted_root = match open_mounted_tree(target_fd) {
        Ok(fd) => fd,
        Err(error) => {
            let rollback = unmount_fd(target_fd);
            return match rollback {
                Ok(()) => Err(error.into()),
                Err(cleanup) => Err(MountNamespaceError::Cleanup(format!(
                    "could not open {label} mount root ({error}); rollback failed ({cleanup})"
                ))),
            };
        }
    };
    stack.push(cleanup_target, label);
    Ok(mounted_root)
}

fn open_mounted_tree(target_fd: i32) -> io::Result<OwnedFd> {
    let path = fd_path(target_fd)?;
    // open_tree without OPEN_TREE_CLONE pins the mount at the target as an
    // O_PATH descriptor. Unlike the pre-mount mountpoint FD, it refers to the
    // mounted filesystem and is safe for subsequent openat operations.
    // SAFETY: path is a NUL-terminated procfs magic-link path to a pinned FD.
    let raw = unsafe { libc::syscall(libc::SYS_open_tree, libc::AT_FDCWD, path.as_ptr(), libc::O_CLOEXEC) } as i32;
    if raw < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: open_tree returned a new descriptor owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn mount_tmpfs(
    stack: &mut MountStack,
    target: OwnedFd,
    label: &'static str,
    size: u64,
    inodes: u64,
    mode: u32,
    nodev: bool,
    extra_flags: Option<libc::c_ulong>,
) -> Result<OwnedFd, MountNamespaceError> {
    let data = CString::new(format!("mode={mode:o},size={size},nr_inodes={inodes}")).expect("static tmpfs options");
    let mut flags = libc::MS_NOSUID | libc::MS_NOEXEC | extra_flags.unwrap_or(0);
    if nodev { flags |= libc::MS_NODEV; }
    mount_and_track(stack, target.as_raw_fd(), Some(c"tmpfs"), Some(c"tmpfs"), flags, Some(&data), label)
}

fn bind_mount(
    stack: &mut MountStack,
    source_fd: i32,
    target: OwnedFd,
    read_only: bool,
    data_volume: bool,
) -> Result<OwnedFd, MountNamespaceError> {
    let source = fd_path(source_fd)?;
    let target_path = fd_path(target.as_raw_fd())?;
    // Duplicate the original target directory before mounting. The retained
    // descriptor refers to the covered parent-filesystem directory and is
    // used only to address the mountpoint during teardown.
    let cleanup_target = duplicate_fd(target.as_raw_fd())?;
    mount_raw(Some(&source), &target_path, None, libc::MS_BIND, None)?;
    let label = if data_volume { "volume-bind" } else { "device-bind" };
    stack.push(cleanup_target, label);

    let mut flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_NOSUID;
    if data_volume { flags |= libc::MS_NODEV | libc::MS_NOEXEC; }
    if read_only { flags |= libc::MS_RDONLY; }
    // A failed remount leaves the initial bind recorded in the stack, so the
    // caller's error path will attempt to remove it before namespace exit.
    mount_raw(None, &target_path, None, flags, None)?;
    let mounted = open_mounted_tree(target.as_raw_fd()).map_err(MountNamespaceError::Io)?;
    // A bind mount must expose the exact inode pinned by the source FD. This
    // guards against a future regression that accidentally resolves a path
    // string or opens a replacement after the mount side effect.
    verify_same_inode(source_fd, mounted.as_raw_fd(), if data_volume { "volume bind mount" } else { "device bind mount" })?;
    Ok(mounted)
}

fn verify_same_inode(source_fd: i32, mounted_fd: i32, label: &str) -> Result<(), MountNamespaceError> {
    // SAFETY: both descriptors are live; fstat initializes both output structs.
    let mut source = unsafe { std::mem::zeroed::<libc::stat>() };
    let mut mounted = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(source_fd, &mut source) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if unsafe { libc::fstat(mounted_fd, &mut mounted) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if source.st_dev != mounted.st_dev || source.st_ino != mounted.st_ino {
        return Err(MountNamespaceError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} does not resolve to the pinned source inode"),
        )));
    }
    Ok(())
}

fn verify_filesystem(fd: &OwnedFd, expected_magic: Option<i64>, label: &str) -> Result<(), MountNamespaceError> {
    // SAFETY: fstatfs initializes the supplied statfs structure for this live FD.
    let mut status: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut status) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if let Some(expected) = expected_magic {
        if status.f_type as i64 != expected {
            return Err(MountNamespaceError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} has unexpected filesystem magic {:#x}", status.f_type as i64),
            )));
        }
    }
    Ok(())
}

fn verify_device_mount(fd: &OwnedFd, expected_major: u32, expected_minor: u32, name: &str) -> Result<(), MountNamespaceError> {
    // SAFETY: fstat initializes the supplied stat structure for this live FD.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut status) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if status.st_mode & libc::S_IFMT != libc::S_IFCHR || status.st_rdev as u64 != linux_makedev(expected_major, expected_minor) {
        return Err(MountNamespaceError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("/dev/{name} bind mount no longer refers to the expected character device"),
        )));
    }
    Ok(())
}

fn verify_mount_flags(
    fd: &OwnedFd,
    required: u64,
    forbidden: u64,
    label: &str,
) -> Result<(), MountNamespaceError> {
    // SAFETY: fstatvfs initializes the supplied statvfs structure for this live FD.
    let mut status: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(fd.as_raw_fd(), &mut status) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let flags = status.f_flag as u64;
    if flags & required != required || flags & forbidden != 0 {
        return Err(MountNamespaceError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{label} mount flags {flags:#x} do not satisfy required {required:#x} / forbidden {forbidden:#x}"),
        )));
    }
    Ok(())
}

#[derive(Default)]
struct MountStack {
    // These are duplicated descriptors for the original target directories.
    // They address each mountpoint but do not hold an open reference to the
    // mounted tree itself, so normal umount2 is not made busy by our ledger.
    mounts: Vec<(OwnedFd, &'static str)>,
}

impl MountStack {
    fn push(&mut self, mount: OwnedFd, label: &'static str) { self.mounts.push((mount, label)); }

    fn cleanup(&mut self) -> Result<(), MountNamespaceError> {
        let mut failures = Vec::new();
        let mut remaining = Vec::new();
        for (mount, label) in self.mounts.drain(..).rev() {
            let path = fd_path(mount.as_raw_fd())?;
            // Never use MNT_DETACH: a busy mount must remain visible to recovery.
            // The target FD was opened before the mount and does not pin the
            // over-mounted tree. Successful unmounts are removed from the
            // ledger; only failed mounts remain eligible for a later retry.
            if unsafe { libc::umount2(path.as_ptr(), 0) } == 0 {
                drop(mount);
            } else {
                let error = io::Error::last_os_error();
                failures.push(format!("{label}: {error}"));
                remaining.push((mount, label));
            }
        }
        remaining.reverse();
        self.mounts = remaining;
        if failures.is_empty() { Ok(()) }
        else { Err(MountNamespaceError::Cleanup(failures.join("; "))) }
    }
}

impl Drop for MountStack {
    fn drop(&mut self) { let _ = self.cleanup(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_overlay_layout, LayerStore, RootfsLimits, RootfsStore};
    use sovereign_runtime_api::{IdMapping, SetgroupsPolicy, UserNamespaceMapping};
    use sovereign_runtime_image::Digest;
    use uuid::Uuid;

    fn mapping() -> UserNamespaceMapping {
        UserNamespaceMapping {
            uid: vec![IdMapping { inside_id: 0, outside_id: 100_000, length: 65_536 }],
            gid: vec![IdMapping { inside_id: 0, outside_id: 200_000, length: 65_536 }],
            setgroups: SetgroupsPolicy::Deny,
        }
    }

    fn layout(temp: &tempfile::TempDir) -> OverlayLayout {
        let layers = LayerStore::open(temp.path().join("layers"), mapping()).unwrap();
        let rootfs = RootfsStore::open(temp.path().join("rootfs"), &layers).unwrap();
        let manifest = Digest::parse(&format!("sha256:{}", "b".repeat(64))).unwrap();
        let marker = rootfs.install(&layers, &manifest, &[], &[], &RootfsLimits::default()).unwrap();
        let digest = Digest::parse(&marker.rootfs_digest).unwrap();
        build_overlay_layout(&layers, &rootfs, &digest, Uuid::new_v4()).unwrap()
    }

    #[test]
    fn rejects_runtime_managed_volume_destinations() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(&temp);
        let plan = MountNamespacePlan {
            layout,
            volume_root: temp.path().join("volumes"),
            volumes: vec![VolumeMountSpec {
                source: temp.path().join("volumes/data"),
                destination: PathBuf::from("/proc/1/root"),
                read_only: true,
            }],
            read_only_root: false,
        };
        assert!(plan.validate().is_err());
    }

    #[test]
    fn rejects_parent_traversal_and_nested_volume_destinations() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(&temp);
        let plan = MountNamespacePlan {
            layout,
            volume_root: temp.path().join("volumes"),
            volumes: vec![
                VolumeMountSpec { source: temp.path().join("volumes/a"), destination: PathBuf::from("/var/data"), read_only: true },
                VolumeMountSpec { source: temp.path().join("volumes/b"), destination: PathBuf::from("/var/data/cache"), read_only: true },
            ],
            read_only_root: false,
        };
        assert!(plan.validate().is_err());

        let mut invalid = plan;
        invalid.volumes.truncate(1);
        invalid.volumes[0].destination = PathBuf::from("/var/../etc");
        assert!(invalid.validate().is_err());
    }


    #[test]
    fn rejects_volume_source_not_owned_by_mapped_container_root() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(&temp);
        let volume_root = temp.path().join("volumes");
        fs::create_dir(&volume_root).unwrap();
        let source = volume_root.join("data");
        fs::create_dir(&source).unwrap();
        let plan = MountNamespacePlan {
            layout,
            volume_root,
            volumes: vec![VolumeMountSpec { source, destination: PathBuf::from("/var/data"), read_only: true }],
            read_only_root: false,
        };
        assert!(matches!(prepare_mount_namespace(&plan), Err(MountNamespaceError::UnsafePath(_))));
    }

    #[test]
    fn rejects_volume_root_that_is_group_or_other_writable() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(&temp);
        let volume_root = temp.path().join("volumes");
        fs::create_dir(&volume_root).unwrap();
        fs::set_permissions(&volume_root, fs::Permissions::from_mode(0o777)).unwrap();
        let source = volume_root.join("data");
        fs::create_dir(&source).unwrap();
        let plan = MountNamespacePlan {
            layout,
            volume_root,
            volumes: vec![VolumeMountSpec { source, destination: PathBuf::from("/var/data"), read_only: true }],
            read_only_root: false,
        };
        assert!(matches!(prepare_mount_namespace(&plan), Err(MountNamespaceError::UnsafePath(_))));
    }

    #[test]
    fn rejects_source_outside_volume_root_before_mount_side_effects() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(&temp);
        let volume_root = temp.path().join("volumes");
        fs::create_dir(&volume_root).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let plan = MountNamespacePlan {
            layout,
            volume_root,
            volumes: vec![VolumeMountSpec { source: outside, destination: PathBuf::from("/var/data"), read_only: true }],
            read_only_root: false,
        };
        assert!(prepare_mount_namespace(&plan).is_err());
    }

    #[test]
    fn rejects_symlinked_volume_source_components() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(&temp);
        let volume_root = temp.path().join("volumes");
        fs::create_dir(&volume_root).unwrap();
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        symlink(&actual, volume_root.join("linked")).unwrap();
        let plan = MountNamespacePlan {
            layout,
            volume_root: volume_root.clone(),
            volumes: vec![VolumeMountSpec { source: volume_root.join("linked"), destination: PathBuf::from("/var/data"), read_only: true }],
            read_only_root: false,
        };
        assert!(prepare_mount_namespace(&plan).is_err());
    }

    #[test]
    fn descendant_volume_directory_has_same_mount_identity_as_managed_root() {
        let temp = tempfile::tempdir().unwrap();
        let volume_root_path = temp.path().join("volumes");
        let source_path = volume_root_path.join("tenant-a").join("data");
        fs::create_dir_all(&source_path).unwrap();
        let volume_root = open_real_directory(&volume_root_path).unwrap();
        let source = open_directory_beneath(
            volume_root.as_raw_fd(),
            Path::new("tenant-a/data"),
        )
        .unwrap();
        assert_eq!(
            fd_mount_id(volume_root.as_raw_fd()).unwrap(),
            fd_mount_id(source.as_raw_fd()).unwrap(),
        );
    }

    #[test]
    fn mount_flag_verifier_accepts_empty_policy_and_rejects_impossible_required_flags() {
        let temp = tempfile::tempdir().unwrap();
        let directory = open_real_directory(temp.path()).unwrap();
        verify_mount_flags(&directory, 0, 0, "test mount").unwrap();
        assert!(verify_mount_flags(&directory, 1u64 << 63, 0, "test mount").is_err());
    }

    #[test]
    fn bind_mount_identity_verifier_accepts_only_the_same_inode() {
        let temp = tempfile::tempdir().unwrap();
        let first_path = temp.path().join("first");
        let second_path = temp.path().join("second");
        fs::create_dir(&first_path).unwrap();
        fs::create_dir(&second_path).unwrap();
        let first = open_real_directory(&first_path).unwrap();
        let duplicate = duplicate_fd(first.as_raw_fd()).unwrap();
        let second = open_real_directory(&second_path).unwrap();
        verify_same_inode(first.as_raw_fd(), duplicate.as_raw_fd(), "test bind").unwrap();
        assert!(verify_same_inode(first.as_raw_fd(), second.as_raw_fd(), "test bind").is_err());
    }
}
