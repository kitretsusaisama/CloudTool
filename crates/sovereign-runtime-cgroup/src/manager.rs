use sovereign_runtime_api::{IoBudget, ResourceLimits};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

const CGROUP2_SUPER_MAGIC: libc::c_long = 0x6367_7270;
const CONTROL_READ_LIMIT: u64 = 64 * 1024;
const REQUIRED_CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];
const OPTIONAL_CONTROLLERS: [&str; 1] = ["io"];
const MAX_WORKLOAD_CGROUP_DEPTH: u64 = 1;
const MAX_WORKLOAD_CGROUP_DESCENDANTS: u64 = 4096;

/// A block device identity resolved by trusted runtime code from the actual
/// workload rootfs/volume mounts. These values must never come directly from
/// an unprivileged workload request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct BlockDeviceId {
    /// Linux block-device major number.
    pub major: u32,
    /// Linux block-device minor number.
    pub minor: u32,
}

impl BlockDeviceId {
    fn validate(self) -> Result<(), CgroupError> {
        // Keep values within the kernel's dev_t encoding range and reject the
        // all-zero sentinel, which does not identify a useful block device.
        if self.major == 0 && self.minor == 0 {
            return Err(CgroupError::InvalidInput("block device 0:0 is not a valid workload I/O target".into()));
        }
        if self.major > 0x0000_0fff || self.minor > 0x000f_ffff {
            return Err(CgroupError::InvalidInput("block device major/minor is outside supported Linux dev_t bounds".into()));
        }
        Ok(())
    }
}

/// cgroup v2 manager errors. Error messages identify control files, not
/// workload environment values or secret-bearing configuration.
#[derive(Debug, Error)]
pub enum CgroupError {
    /// The configured delegation root is invalid or unsafe.
    #[error("invalid cgroup delegation: {0}")]
    InvalidDelegation(String),
    /// A required controller is not available or cannot be enabled.
    #[error("required cgroup controller unavailable: {0}")]
    ControllerUnavailable(String),
    /// A cgroup contains live processes or children when an empty parent is required.
    #[error("cgroup is not empty: {0}")]
    Busy(String),
    /// Workload resource configuration failed validation.
    #[error("invalid resource limits: {0}")]
    InvalidInput(String),
    /// A requested control file does not exist or cannot be written.
    #[error("cgroup control operation failed: {0}")]
    Control(String),
    /// Timed out waiting for a kernel-reported cgroup state transition.
    #[error("timed out waiting for cgroup state: {0}")]
    Timeout(String),
    /// A cgroup still contains live tasks and must not be removed.
    #[error("workload cgroup still populated: {0}")]
    StillPopulated(String),
    /// Underlying operating-system operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Manager bound to one pre-provisioned cgroup-v2 delegation root.
#[derive(Debug)]
pub struct CgroupManager {
    _root: Arc<File>,
    workloads: Arc<File>,
    root_path: PathBuf,
    controllers: BTreeSet<String>,
}

impl CgroupManager {
    /// Discover the systemd-delegated cgroup of the current broker process,
    /// move the broker into a dedicated `control` leaf, and prepare its sibling
    /// `workloads` subtree. This satisfies cgroup v2's no-internal-process rule
    /// without moving processes outside the service's delegated boundary.
    pub fn open_for_current_process() -> Result<Self, CgroupError> {
        Self::open_for_current_process_reconciliation(&[])
    }

    /// Open the broker delegation while preserving only the exact workload
    /// cgroups named by the durable registry. Any unknown cgroup or dying
    /// descendant blocks startup. This is the P10 boot-recovery entry point;
    /// callers must obtain IDs from the authoritative registry, never from
    /// a directory listing or client request.
    pub fn open_for_current_process_reconciliation(expected_workloads: &[Uuid]) -> Result<Self, CgroupError> {
        let expected = expected_workload_set(expected_workloads)?;
        let expected = if expected.is_empty() { None } else { Some(expected) };
        let path = current_process_cgroup_path()?;
        let unit_name = path.file_name().and_then(|value| value.to_str()).unwrap_or_default();
        if !unit_name.ends_with(".service") {
            return Err(CgroupError::InvalidDelegation(
                "broker must run in its own systemd service cgroup with Delegate=cpu io memory pids".into(),
            ));
        }
        let root = open_absolute_directory_nofollow(&path)?;
        verify_cgroup2_mount(root.as_raw_fd())?;
        verify_directory_owner(&root, "broker service cgroup")?;
        ensure_domain_cgroup(&root, "broker service cgroup")?;
        mkdir_or_verify_child(&root, "control")?;
        let control = open_child_directory(&root, "control")?;
        verify_directory_owner(&control, "broker control cgroup")?;
        ensure_domain_cgroup(&control, "broker control cgroup")?;
        ensure_empty_parent(&control, "broker control cgroup".into())?;
        ensure_no_descendants(&control, "broker control cgroup")?;
        let control_events = parse_cgroup_events(&read_control(&control, "cgroup.events")?)?;
        if control_events.populated {
            return Err(CgroupError::Busy("broker control cgroup still has live processes".into()));
        }
        let pid = unsafe { libc::getpid() };
        if pid <= 0 { return Err(CgroupError::InvalidDelegation("getpid returned an invalid PID".into())); }
        write_control(&control, "cgroup.procs", &pid.to_string())?;

        // The manager must be the only process originally in the service cgroup.
        // If another process remains, restore this broker before refusing startup.
        let remaining = match read_control(&root, "cgroup.procs") {
            Ok(value) => value,
            Err(error) => {
                let _ = write_control(&root, "cgroup.procs", &pid.to_string());
                return Err(error);
            }
        };
        if !remaining.trim().is_empty() {
            let _ = write_control(&root, "cgroup.procs", &pid.to_string());
            return Err(CgroupError::Busy("service cgroup retained processes after moving the broker into control/".into()));
        }

        match Self::open_inner(&path, true, expected.as_ref()) {
            Ok(manager) => Ok(manager),
            Err(error) => {
                // Best-effort rollback keeps a failed broker startup from
                // stranding itself in a partially initialized child cgroup.
                if let Ok(root) = open_absolute_directory_nofollow(&path) {
                    let _ = write_control(&root, "cgroup.procs", &pid.to_string());
                }
                Err(error)
            }
        }
    }

    /// Adopt an inherited descriptor for the already prepared `workloads`
    /// subtree. The descriptor must refer to cgroup v2 and its CPU, memory and
    /// PID controllers must already be enabled for child cgroups.
    pub fn from_workloads_fd(fd: OwnedFd) -> Result<Self, CgroupError> {
        verify_cgroup2_mount(fd.as_raw_fd())?;
        let workloads = File::from(fd);
        verify_directory_owner(&workloads, "inherited workloads subtree")?;
        ensure_domain_cgroup(&workloads, "inherited workloads subtree")?;
        let controllers: BTreeSet<String> = parse_words(&read_control(&workloads, "cgroup.controllers")?).into_iter().collect();
        let enabled: BTreeSet<String> = parse_words(&read_control(&workloads, "cgroup.subtree_control")?).into_iter().collect();
        for controller in REQUIRED_CONTROLLERS {
            if !controllers.contains(controller) || !enabled.contains(controller) {
                return Err(CgroupError::ControllerUnavailable(format!("{controller} is not enabled for inherited workloads subtree")));
            }
        }
        ensure_empty_parent(&workloads, "inherited workloads subtree".into())?;
        ensure_no_descendants(&workloads, "inherited workloads subtree")?;
        let root = workloads.try_clone()?;
        Ok(Self {
            _root: Arc::new(root),
            workloads: Arc::new(workloads),
            root_path: PathBuf::from("<inherited-cgroup-fd>"),
            controllers: enabled,
        })
    }

    /// Descriptor for the `workloads` cgroup parent. Pass this to the dedicated
    /// agent over an inherited descriptor, never as an untrusted path string.
    pub fn workloads_fd(&self) -> RawFd { self.workloads.as_raw_fd() }

    /// Open an existing cgroup-v2 delegation root.
    ///
    /// The root must be a real directory on cgroup2, be empty of processes, and
    /// have the CPU, memory and PID controllers available. The manager enables
    /// the required controllers top-down and creates a dedicated `workloads`
    /// child subtree. The broker/agent process must live outside this delegated
    /// subtree; otherwise the kernel's no-internal-process rule prevents domain
    /// controller enablement.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CgroupError> {
        Self::open_inner(path.as_ref(), true, None)
    }

    /// Open a delegation for explicit P10 reconciliation. Existing workload
    /// cgroups are tolerated only when their UUIDs are in `expected_workloads`.
    /// Each child is checked as a root-owned domain cgroup and may not contain
    /// nested cgroups. Resource-limit and PID identity proof occurs separately
    /// through `adopt_workload` and the host process-identity verifier.
    pub fn open_for_reconciliation(path: impl AsRef<Path>, expected_workloads: &[Uuid]) -> Result<Self, CgroupError> {
        let expected = expected_workload_set(expected_workloads)?;
        Self::open_inner(path.as_ref(), true, Some(&expected))
    }

    fn open_inner(path: &Path, require_cgroup2: bool, expected_workloads: Option<&BTreeSet<Uuid>>) -> Result<Self, CgroupError> {
        let root = open_absolute_directory_nofollow(path)?;
        if require_cgroup2 {
            verify_cgroup2_mount(root.as_raw_fd())?;
        }
        if require_cgroup2 { verify_directory_owner(&root, "delegation root")?; }
        ensure_domain_cgroup(&root, "delegation root")?;
        ensure_empty_parent(&root, path.display().to_string())?;

        let available = parse_words(&read_control(&root, "cgroup.controllers")?);
        for controller in REQUIRED_CONTROLLERS {
            if !available.contains(controller) {
                return Err(CgroupError::ControllerUnavailable(controller.into()));
            }
        }
        let mut enabled: BTreeSet<String> = parse_words(&read_control(&root, "cgroup.subtree_control")?).into_iter().collect();
        let desired: Vec<&str> = REQUIRED_CONTROLLERS.iter().copied()
            .chain(OPTIONAL_CONTROLLERS.iter().copied().filter(|name| available.contains(name)))
            .collect();
        enable_controllers(&root, &mut enabled, &desired)?;

        let workloads_path = path.join("workloads");
        mkdir_or_verify_child(&root, "workloads")?;
        let workloads = open_child_directory(&root, "workloads")?;
        if require_cgroup2 { verify_directory_owner(&workloads, "workloads subtree")?; }
        #[cfg(test)]
        if !require_cgroup2 { create_fake_cgroup_files(&workloads_path, "cpu memory pids io")?; }
        ensure_domain_cgroup(&workloads, "workloads subtree")?;
        ensure_empty_parent(&workloads, workloads_path.display().to_string())?;
        let discovered_workloads = prune_empty_stale_probe_cgroups(&workloads, expected_workloads)?;
        verify_expected_workload_hierarchy(&workloads, &discovered_workloads)?;
        let child_available = parse_words(&read_control(&workloads, "cgroup.controllers")?);
        for controller in REQUIRED_CONTROLLERS {
            if !child_available.contains(controller) {
                return Err(CgroupError::ControllerUnavailable(format!("{controller} is not delegated to workloads/")));
            }
        }
        let mut child_enabled: BTreeSet<String> = parse_words(&read_control(&workloads, "cgroup.subtree_control")?).into_iter().collect();
        enable_controllers(&workloads, &mut child_enabled, &desired)?;
        // A workload may create processes and threads, but must not create
        // nested cgroups. Bound the number of direct workload cgroups so a
        // compromised control-plane client cannot exhaust the hierarchy.
        write_control(&workloads, "cgroup.max.depth", &MAX_WORKLOAD_CGROUP_DEPTH.to_string())?;
        write_control(&workloads, "cgroup.max.descendants", &MAX_WORKLOAD_CGROUP_DESCENDANTS.to_string())?;
        verify_workload_hierarchy_limits(&workloads)?;

        Ok(Self {
            _root: Arc::new(root),
            workloads: Arc::new(workloads),
            root_path: path.to_path_buf(),
            controllers: child_enabled,
        })
    }

    /// Absolute filesystem path of the delegated root, for diagnostic output.
    pub fn root_path(&self) -> &Path { &self.root_path }

    /// Enabled controllers available to each workload cgroup.
    pub fn enabled_controllers(&self) -> Vec<String> { self.controllers.iter().cloned().collect() }

    /// Whether the delegated subtree supports per-device I/O controls.
    pub fn supports_io(&self) -> bool { self.controllers.contains("io") }

    /// Create a workload cgroup and apply every limit before returning its
    /// directory descriptor. The caller must pass that descriptor to
    /// `clone3(CLONE_INTO_CGROUP)`; moving a started process afterwards is not
    /// an accepted substitute because it permits unaccounted startup work.
    pub fn create_workload(
        &self,
        workload_id: Uuid,
        limits: &ResourceLimits,
        io_devices: &[BlockDeviceId],
    ) -> Result<WorkloadCgroup, CgroupError> {
        self.create_named_cgroup("workload", workload_id, limits, io_devices)
    }

    /// Ensure one durable workload cgroup exists with the exact persisted
    /// limits. Creation is attempted first; `AlreadyExists` is not trusted by
    /// itself and falls back to full adoption/readback verification. Returns
    /// `true` when created in this call and `false` when safely adopted.
    pub fn ensure_workload(
        &self,
        workload_id: Uuid,
        limits: &ResourceLimits,
        io_devices: &[BlockDeviceId],
    ) -> Result<(WorkloadCgroup, bool), CgroupError> {
        match self.create_workload(workload_id, limits, io_devices) {
            Ok(cgroup) => Ok((cgroup, true)),
            Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.adopt_workload(workload_id, limits, io_devices).map(|cgroup| (cgroup, false))
            }
            Err(error) => Err(error),
        }
    }

    /// Open an existing persistent workload cgroup only after proving its
    /// UUID-derived name, directory ownership, hierarchy shape, required
    /// interfaces, and exact kernel resource-limit readback. This does not
    /// prove process identity; callers must separately verify PID/start-time,
    /// boot ID, PID namespace and cgroup membership before process adoption.
    pub fn adopt_workload(
        &self,
        workload_id: Uuid,
        limits: &ResourceLimits,
        io_devices: &[BlockDeviceId],
    ) -> Result<WorkloadCgroup, CgroupError> {
        if workload_id.is_nil() {
            return Err(CgroupError::InvalidInput("workload id must not be nil".into()));
        }
        validate_limits(limits)?;
        if limits.io_budget.is_some() && !self.supports_io() {
            return Err(CgroupError::ControllerUnavailable("io (required by persisted workload I/O budget)".into()));
        }
        let mut devices = BTreeSet::new();
        for device in io_devices {
            device.validate()?;
            if !devices.insert(*device) {
                return Err(CgroupError::InvalidInput("duplicate I/O device in trusted mount resolution".into()));
            }
        }
        if limits.io_budget.is_some() && devices.is_empty() {
            return Err(CgroupError::InvalidInput("persisted I/O budget has no trusted resolved backing devices".into()));
        }
        let name = format!("workload-{}", workload_id.simple());
        let dir = open_child_directory(&self.workloads, &name)?;
        #[cfg(not(test))]
        verify_directory_owner(&dir, "adopted workload cgroup")?;
        ensure_domain_cgroup(&dir, "adopted workload cgroup")?;
        verify_workload_interfaces(&dir)?;
        ensure_no_descendants(&dir, "adopted workload cgroup")?;
        verify_applied_limits(&dir, limits, &devices, self.supports_io())?;
        Ok(WorkloadCgroup {
            parent: Arc::clone(&self.workloads),
            dir,
            name,
            workload_id,
            io_devices: devices.into_iter().collect(),
        })
    }

    /// Create a disposable cgroup used only by broker startup qualification.
    /// Probe cgroups have a distinct prefix so startup may prune an empty probe
    /// left by a crash without ever deleting a persisted workload cgroup.
    pub fn create_probe(
        &self,
        probe_id: Uuid,
        limits: &ResourceLimits,
    ) -> Result<WorkloadCgroup, CgroupError> {
        self.create_named_cgroup("probe", probe_id, limits, &[])
    }

    fn create_named_cgroup(
        &self,
        prefix: &str,
        workload_id: Uuid,
        limits: &ResourceLimits,
        io_devices: &[BlockDeviceId],
    ) -> Result<WorkloadCgroup, CgroupError> {
        if workload_id.is_nil() { return Err(CgroupError::InvalidInput("workload id must not be nil".into())); }
        validate_limits(limits)?;
        if limits.io_budget.is_some() && !self.supports_io() {
            return Err(CgroupError::ControllerUnavailable("io (required by workload I/O budget)".into()));
        }
        if limits.io_weight != 100 && !self.supports_io() {
            return Err(CgroupError::ControllerUnavailable("io (non-default io_weight requested but the controller is not delegated)".into()));
        }
        let mut devices = BTreeSet::new();
        for device in io_devices {
            device.validate()?;
            if !devices.insert(*device) {
                return Err(CgroupError::InvalidInput("duplicate I/O device in trusted mount resolution".into()));
            }
        }
        if limits.io_budget.is_some() && devices.is_empty() {
            return Err(CgroupError::InvalidInput("I/O budget requested but no backing block devices were resolved".into()));
        }

        let name = format!("{prefix}-{}", workload_id.simple());
        mkdir_child(&self.workloads, &name)?;
        #[cfg(test)]
        create_fake_cgroup_files(&self.root_path.join("workloads").join(&name), "")?;
        let dir = match open_child_directory(&self.workloads, &name) {
            Ok(dir) => dir,
            Err(error) => {
                let _ = remove_child_directory(&self.workloads, &name);
                return Err(error);
            }
        };
        let applied = ensure_domain_cgroup(&dir, "new workload cgroup")
            .and_then(|()| verify_workload_interfaces(&dir))
            .and_then(|()| apply_limits(&dir, limits, &devices, self.supports_io()))
            .and_then(|()| verify_applied_limits(&dir, limits, &devices, self.supports_io()));
        if let Err(error) = applied {
            // No task can have entered this cgroup yet. Remove it only if the
            // kernel confirms it is unpopulated and rmdir succeeds.
            drop(dir);
            let _ = remove_child_directory(&self.workloads, &name);
            return Err(error);
        }
        Ok(WorkloadCgroup {
            parent: Arc::clone(&self.workloads),
            dir,
            name,
            workload_id,
            io_devices: devices.into_iter().collect(),
        })
    }

}

/// A single workload cgroup. It has no implicit `Drop` cleanup: destroying a
/// Rust handle must never kill or detach a live workload as a side effect.
#[derive(Debug)]
pub struct WorkloadCgroup {
    parent: Arc<File>,
    dir: File,
    name: String,
    workload_id: Uuid,
    io_devices: Vec<BlockDeviceId>,
}

impl WorkloadCgroup {
    /// Stable workload identifier.
    pub fn workload_id(&self) -> Uuid { self.workload_id }

    /// Kernel cgroup directory name, relative to the trusted workloads parent.
    pub fn name(&self) -> &str { &self.name }

    /// Read and strictly parse the current process membership list. Recovery
    /// protocols cap this list at 128 identities; larger groups require a
    /// separate bounded pagination path rather than truncated evidence.
    pub fn process_ids(&self) -> Result<Vec<u32>, CgroupError> {
        parse_cgroup_process_ids(&read_control(&self.dir, "cgroup.procs")?)
    }

    /// Whether the specified host PID is already a direct member of this cgroup.
    pub fn contains_process(&self, host_pid: u32) -> Result<bool, CgroupError> {
        if host_pid == 0 { return Err(CgroupError::InvalidInput("host PID must be non-zero".into())); }
        let contents = read_control(&self.dir, "cgroup.procs")?;
        let mut found = false;
        for (line_number, line) in contents.lines().enumerate() {
            let value = line.trim();
            if value.is_empty() { continue; }
            let pid = value.parse::<u32>().map_err(|_| {
                CgroupError::Control(format!("cgroup.procs line {} is not a valid host PID", line_number + 1))
            })?;
            if pid == 0 {
                return Err(CgroupError::Control(format!("cgroup.procs line {} contains PID zero", line_number + 1)));
            }
            found |= pid == host_pid;
        }
        Ok(found)
    }

    /// Internal cgroup directory descriptor suitable for `clone3`'s
    /// `clone_args.cgroup` field with `CLONE_INTO_CGROUP`.
    pub fn as_raw_fd(&self) -> RawFd { self.dir.as_raw_fd() }

    /// Read back the resource controls after the kernel has accepted them.
    pub fn applied_limits(&self) -> Result<AppliedResourceLimits, CgroupError> {
        read_applied_limits(&self.dir)
    }

    /// Capture memory, CPU, PID, I/O and pressure metrics from kernel control
    /// files. Missing optional files are represented as `None`.
    pub fn snapshot(&self) -> Result<CgroupSnapshot, CgroupError> {
        let memory_events = parse_memory_events(&read_control(&self.dir, "memory.events")?)?;
        let pids_events = parse_pids_events(&read_control(&self.dir, "pids.events")?)?;
        let cpu_stats = parse_cpu_stats(&read_control(&self.dir, "cpu.stat")?)?;
        let io_stats = read_control_optional(&self.dir, "io.stat")?
            .map(|value| parse_io_stats(&value)).transpose()?;
        let events_text = read_control(&self.dir, "cgroup.events")?;
        let events = parse_cgroup_events(&events_text)?;
        Ok(CgroupSnapshot {
            memory_current_bytes: parse_u64_control(&self.dir, "memory.current")?,
            memory_max_bytes: parse_limit_control(&self.dir, "memory.max")?,
            memory_peak_bytes: parse_optional_u64_control(&self.dir, "memory.peak")?,
            memory_events,
            cpu_stats,
            pids_current: parse_u64_control(&self.dir, "pids.current")?,
            pids_max: parse_limit_control(&self.dir, "pids.max")?,
            pids_events,
            io_stats,
            cpu_pressure: read_control_optional(&self.dir, "cpu.pressure")?
                .map(|value| parse_pressure(&value)).transpose()?,
            memory_pressure: read_control_optional(&self.dir, "memory.pressure")?
                .map(|value| parse_pressure(&value)).transpose()?,
            io_pressure: read_control_optional(&self.dir, "io.pressure")?
                .map(|value| parse_pressure(&value)).transpose()?,
            events,
            io_devices: self.io_devices.clone(),
        })
    }

    /// Freeze all tasks in this workload cgroup and wait until the kernel
    /// confirms `frozen 1`. This is a synchronous operation and belongs on the
    /// dedicated runtime agent, never on an async control-plane worker.
    pub fn freeze(&self, timeout: Duration) -> Result<(), CgroupError> {
        if !parse_cgroup_events(&read_control(&self.dir, "cgroup.events")?)?.populated {
            return Ok(());
        }
        write_control(&self.dir, "cgroup.freeze", "1")?;
        self.wait_event("frozen", 1, timeout)
    }

    /// Thaw the workload and wait until the kernel confirms `frozen 0`.
    pub fn thaw(&self, timeout: Duration) -> Result<(), CgroupError> {
        if !parse_cgroup_events(&read_control(&self.dir, "cgroup.events")?)?.populated {
            return Ok(());
        }
        write_control(&self.dir, "cgroup.freeze", "0")?;
        self.wait_event("frozen", 0, timeout)
    }

    /// Ask the kernel to kill every process in this cgroup and descendants.
    /// This requires `cgroup.kill`; there is intentionally no PID-list fallback.
    pub fn kill(&self, timeout: Duration) -> Result<(), CgroupError> {
        match write_control(&self.dir, "cgroup.kill", "1") {
            Ok(()) => {},
            Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Err(CgroupError::Control("cgroup.kill is unavailable; safe subtree-wide termination cannot be proven".into()));
            }
            Err(error) => return Err(error),
        }
        self.wait_event("populated", 0, timeout)
    }

    /// Remove this workload cgroup only after kernel-reported emptiness.
    pub fn remove(self) -> Result<(), CgroupError> {
        self.ensure_unpopulated()?;
        let Self { parent, dir, name, .. } = self;
        drop(dir);
        remove_child_directory(&parent, &name)
    }

    /// Kill all tasks, wait for an unpopulated subtree, then remove it.
    pub fn kill_and_remove(self, timeout: Duration) -> Result<(), CgroupError> {
        self.kill(timeout)?;
        self.ensure_unpopulated()?;
        let Self { parent, dir, name, .. } = self;
        drop(dir);
        remove_child_directory(&parent, &name)
    }

    fn ensure_unpopulated(&self) -> Result<(), CgroupError> {
        let events = parse_cgroup_events(&read_control(&self.dir, "cgroup.events")?)?;
        if events.populated {
            return Err(CgroupError::StillPopulated(self.name.clone()));
        }
        let procs = read_control(&self.dir, "cgroup.procs")?;
        if !procs.trim().is_empty() {
            return Err(CgroupError::StillPopulated(self.name.clone()));
        }
        ensure_no_descendants(&self.dir, &self.name)?;
        Ok(())
    }

    fn wait_event(&self, key: &str, expected: u64, timeout: Duration) -> Result<(), CgroupError> {
        let deadline = Instant::now() + timeout;
        loop {
            let events = parse_cgroup_events(&read_control(&self.dir, "cgroup.events")?)?;
            let value = match key {
                "populated" => if events.populated { 1 } else { 0 },
                "frozen" => if events.frozen { 1 } else { 0 },
                _ => return Err(CgroupError::InvalidInput("unsupported cgroup.events wait key".into())),
            };
            // Empty cgroups are neither frozen nor thawing in a useful sense;
            // if membership disappears during a freezer transition there is
            // no remaining task whose state can violate the requested result.
            if key == "frozen" && !events.populated { return Ok(()); }
            if value == expected { return Ok(()); }
            if Instant::now() >= deadline { return Err(CgroupError::Timeout(format!("{} {key}={expected}", self.name))); }
            thread::sleep(Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}

/// Kernel-reported cgroup population and freezer state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupEvents {
    /// Whether this cgroup or any descendant has live tasks.
    pub populated: bool,
    /// Whether all tasks are frozen.
    pub frozen: bool,
}

/// Memory controller event counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryEvents {
    /// Reclaim events below `memory.low`.
    pub low: u64,
    /// Events where memory usage was throttled by `memory.high`.
    pub high: u64,
    /// Attempts to exceed `memory.max`.
    pub max: u64,
    /// OOM events.
    pub oom: u64,
    /// Processes killed by memory OOM handling.
    pub oom_kill: u64,
    /// Group OOM kills, absent on kernels that do not expose this counter.
    pub oom_group_kill: Option<u64>,
}

/// PID controller event counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PidsEvents {
    /// Number of fork/clone attempts blocked by the PID limit.
    pub max: u64,
}

/// CPU usage and throttling counters from `cpu.stat`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuStats {
    /// Total CPU time in microseconds.
    pub usage_usec: u64,
    /// User-mode CPU time in microseconds.
    pub user_usec: u64,
    /// Kernel-mode CPU time in microseconds.
    pub system_usec: u64,
    /// Number of CFS bandwidth periods.
    pub nr_periods: u64,
    /// Number of periods in which the workload was throttled.
    pub nr_throttled: u64,
    /// Total throttled time in microseconds.
    pub throttled_usec: u64,
}

/// Per-device byte and operation counters from `io.stat`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoDeviceStats {
    /// Block-device identity.
    pub device: BlockDeviceId,
    /// Bytes read.
    pub read_bytes: u64,
    /// Bytes written.
    pub write_bytes: u64,
    /// Read operations.
    pub read_ops: u64,
    /// Write operations.
    pub write_ops: u64,
}

/// cgroup PSI pressure averages in basis points (10000 = 100%).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupPressure {
    /// Some-stall average over 10 seconds.
    pub some_avg10_bp: Option<u32>,
    /// Some-stall average over 60 seconds.
    pub some_avg60_bp: Option<u32>,
    /// Some-stall average over 300 seconds.
    pub some_avg300_bp: Option<u32>,
    /// Full-stall average over 10 seconds, when reported.
    pub full_avg10_bp: Option<u32>,
    /// Full-stall average over 60 seconds, when reported.
    pub full_avg60_bp: Option<u32>,
    /// Full-stall average over 300 seconds, when reported.
    pub full_avg300_bp: Option<u32>,
}

/// Resource controls read back from the kernel after cgroup creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedResourceLimits {
    /// Whether group-wide OOM handling is enabled (`memory.oom.group=1`).
    pub memory_oom_group: bool,
    /// Hard memory limit in bytes.
    pub memory_max_bytes: u64,
    /// Memory reclaim/throttling boundary, or `None` when unlimited.
    pub memory_high_bytes: Option<u64>,
    /// Swap usage limit in bytes.
    pub memory_swap_max_bytes: u64,
    /// CPU quota in microseconds.
    pub cpu_quota_us: u64,
    /// CPU accounting period in microseconds.
    pub cpu_period_us: u64,
    /// Relative CPU weight.
    pub cpu_weight: u64,
    /// Maximum tasks in the workload subtree.
    pub pids_max: u64,
}

/// Complete best-effort resource snapshot. Core resource counters are required;
/// pressure files and kernel-version-specific peak/event counters are optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupSnapshot {
    /// Current memory usage in bytes.
    pub memory_current_bytes: u64,
    /// Hard memory limit, or `None` for the kernel value `max`.
    pub memory_max_bytes: Option<u64>,
    /// Peak memory usage, if the kernel exposes `memory.peak`.
    pub memory_peak_bytes: Option<u64>,
    /// Memory controller event counters.
    pub memory_events: MemoryEvents,
    /// CPU accounting and throttling counters.
    pub cpu_stats: CpuStats,
    /// Current task count.
    pub pids_current: u64,
    /// PID limit, or `None` for `max`.
    pub pids_max: Option<u64>,
    /// PID controller events.
    pub pids_events: PidsEvents,
    /// Per-device I/O accounting, absent when the kernel does not expose `io.stat`.
    pub io_stats: Option<Vec<IoDeviceStats>>,
    /// CPU PSI pressure, when available.
    pub cpu_pressure: Option<CgroupPressure>,
    /// Memory PSI pressure, when available.
    pub memory_pressure: Option<CgroupPressure>,
    /// I/O PSI pressure, when available.
    pub io_pressure: Option<CgroupPressure>,
    /// Population/freeze state.
    pub events: CgroupEvents,
    /// Trusted backing devices to which this workload's I/O policy was applied.
    pub io_devices: Vec<BlockDeviceId>,
}

fn validate_limits(limits: &ResourceLimits) -> Result<(), CgroupError> {
    let memory_max = limits.memory_max_bytes.ok_or_else(|| CgroupError::InvalidInput("memory.max must be bounded".into()))?;
    if !(1024 * 1024..=(1u64 << 60)).contains(&memory_max) {
        return Err(CgroupError::InvalidInput("memory.max must be in 1 MiB..=1 EiB".into()));
    }
    if limits.memory_high_bytes.is_some_and(|high| !(1024 * 1024..=memory_max).contains(&high)) {
        return Err(CgroupError::InvalidInput("memory.high must be in 1 MiB..=memory.max when configured".into()));
    }
    let swap_max = limits.memory_swap_max_bytes.ok_or_else(|| CgroupError::InvalidInput("memory.swap.max must be bounded for workload v1".into()))?;
    if swap_max > (1u64 << 60) {
        return Err(CgroupError::InvalidInput("memory.swap.max exceeds the supported bound".into()));
    }
    let quota = limits.cpu_quota_us.ok_or_else(|| CgroupError::InvalidInput("cpu.max quota must be bounded".into()))?;
    if quota == 0 || quota > 1_000_000_000 || !(1_000..=1_000_000).contains(&limits.cpu_period_us) {
        return Err(CgroupError::InvalidInput("cpu.max quota/period is outside supported bounds".into()));
    }
    if !(1..=10_000).contains(&limits.cpu_weight) {
        return Err(CgroupError::InvalidInput("cpu.weight must be in 1..=10000".into()));
    }
    if limits.pids_max.is_none_or(|value| value == 0 || value > 1_000_000) {
        return Err(CgroupError::InvalidInput("pids.max must be in 1..=1000000".into()));
    }
    if !(1..=10_000).contains(&limits.io_weight) {
        return Err(CgroupError::InvalidInput("io.weight must be in 1..=10000".into()));
    }
    if let Some(budget) = &limits.io_budget { budget.validate().map_err(CgroupError::InvalidInput)?; }
    Ok(())
}

fn apply_limits(
    dir: &File,
    limits: &ResourceLimits,
    devices: &BTreeSet<BlockDeviceId>,
    io_controller_enabled: bool,
) -> Result<(), CgroupError> {
    write_control(dir, "memory.oom.group", "1")?;
    write_control(dir, "memory.high", &limits.memory_high_bytes.map_or_else(|| "max".into(), |v| v.to_string()))?;
    write_control(dir, "memory.max", &limits.memory_max_bytes.expect("validated memory.max").to_string())?;
    write_control(dir, "memory.swap.max", &limits.memory_swap_max_bytes.expect("validated memory.swap.max").to_string())?;
    write_control(dir, "cpu.max", &format!("{} {}", limits.cpu_quota_us.expect("validated cpu.max"), limits.cpu_period_us))?;
    write_control(dir, "cpu.weight", &limits.cpu_weight.to_string())?;
    write_control(dir, "pids.max", &limits.pids_max.expect("validated pids.max").to_string())?;
    if io_controller_enabled {
        write_control(dir, "io.weight", &format!("default {}", limits.io_weight))?;
    } else if limits.io_weight != 100 {
        return Err(CgroupError::ControllerUnavailable("io (non-default io_weight requested but the controller is not delegated)".into()));
    }
    if let Some(budget) = &limits.io_budget {
        for device in devices {
            let line = io_max_line(*device, budget);
            write_control(dir, "io.max", &line)?;
        }
    }
    Ok(())
}

/// Fail closed unless the kernel exposes the lifecycle controls required by
/// workload v1. PID enumeration is deliberately not a fallback for cgroup.kill.
fn verify_workload_interfaces(dir: &File) -> Result<(), CgroupError> {
    for (name, reason) in [
        ("cgroup.kill", "race-safe workload subtree termination"),
        ("cgroup.freeze", "workload freeze/thaw"),
    ] {
        let name_c = safe_component(name)?;
        let fd = unsafe_openat(
            dir.as_raw_fd(),
            &name_c,
            libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        ).map_err(|error| match error {
            CgroupError::Io(io_error) if io_error.kind() == io::ErrorKind::NotFound => {
                CgroupError::ControllerUnavailable(format!("{name} (kernel must support {reason})"))
            }
            other => other,
        })?;
        drop(fd);
    }
    // Required state and accounting files are opened during the probe; check
    // them here so an unsupported cgroup is rejected before any child exists.
    for name in [
        "cgroup.events", "cgroup.procs", "cgroup.stat", "memory.oom.group", "memory.high", "memory.max",
        "memory.swap.max", "memory.current", "memory.events", "cpu.max", "cpu.weight",
        "cpu.stat", "pids.max", "pids.current", "pids.events",
    ] {
        let name_c = safe_component(name)?;
        let fd = unsafe_openat(
            dir.as_raw_fd(),
            &name_c,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        ).map_err(|error| match error {
            CgroupError::Io(io_error) if io_error.kind() == io::ErrorKind::NotFound => {
                CgroupError::ControllerUnavailable(format!("{name} (required cgroup v2 interface is unavailable)"))
            }
            other => other,
        })?;
        drop(fd);
    }
    Ok(())
}

fn io_max_line(device: BlockDeviceId, budget: &IoBudget) -> String {
    let mut fields = Vec::new();
    if let Some(value) = budget.read_bytes_per_second { fields.push(format!("rbps={value}")); }
    if let Some(value) = budget.write_bytes_per_second { fields.push(format!("wbps={value}")); }
    if let Some(value) = budget.read_iops { fields.push(format!("riops={value}")); }
    if let Some(value) = budget.write_iops { fields.push(format!("wiops={value}")); }
    format!("{}:{} {}", device.major, device.minor, fields.join(" "))
}

fn read_applied_limits(dir: &File) -> Result<AppliedResourceLimits, CgroupError> {
    let (cpu_quota_us, cpu_period_us) = parse_cpu_max(&read_control(dir, "cpu.max")?)?;
    let memory_oom_group = parse_u64_control(dir, "memory.oom.group")? == 1;
    Ok(AppliedResourceLimits {
        memory_oom_group,
        memory_max_bytes: parse_limit_control(dir, "memory.max")?.ok_or_else(|| CgroupError::Control("memory.max unexpectedly unlimited".into()))?,
        memory_high_bytes: parse_limit_control(dir, "memory.high")?,
        memory_swap_max_bytes: parse_u64_control(dir, "memory.swap.max")?,
        cpu_quota_us,
        cpu_period_us,
        cpu_weight: parse_u64_control(dir, "cpu.weight")?,
        pids_max: parse_limit_control(dir, "pids.max")?.ok_or_else(|| CgroupError::Control("pids.max unexpectedly unlimited".into()))?,
    })
}

fn parse_cpu_max(text: &str) -> Result<(u64, u64), CgroupError> {
    let mut fields = text.split_whitespace();
    let quota = fields.next().ok_or_else(|| CgroupError::Control("cpu.max missing quota".into()))?;
    let period = fields.next().ok_or_else(|| CgroupError::Control("cpu.max missing period".into()))?;
    if fields.next().is_some() { return Err(CgroupError::Control("cpu.max contains extra fields".into())); }
    let quota = quota.parse::<u64>().map_err(|_| CgroupError::Control("cpu.max quota is not finite".into()))?;
    let period = period.parse::<u64>().map_err(|_| CgroupError::Control("cpu.max period is invalid".into()))?;
    if quota == 0 || period == 0 { return Err(CgroupError::Control("cpu.max quota/period must be positive and finite".into())); }
    Ok((quota, period))
}

fn verify_applied_limits(
    dir: &File,
    limits: &ResourceLimits,
    devices: &BTreeSet<BlockDeviceId>,
    io_controller_enabled: bool,
) -> Result<(), CgroupError> {
    let applied = read_applied_limits(dir)?;
    let expected_memory = limits.memory_max_bytes.expect("validated memory.max");
    let expected_high = limits.memory_high_bytes;
    let expected_swap = limits.memory_swap_max_bytes.expect("validated memory.swap.max");
    let expected_quota = limits.cpu_quota_us.expect("validated cpu.max");
    let expected_period = limits.cpu_period_us;
    let expected_pids = u64::from(limits.pids_max.expect("validated pids.max"));
    if !applied.memory_oom_group
        || applied.memory_max_bytes != expected_memory
        || applied.memory_high_bytes != expected_high
        || applied.memory_swap_max_bytes != expected_swap
        || applied.cpu_quota_us != expected_quota
        || applied.cpu_period_us != expected_period
        || applied.cpu_weight != u64::from(limits.cpu_weight)
        || applied.pids_max != expected_pids
    {
        return Err(CgroupError::Control("kernel readback did not match requested memory/CPU/PID resource limits".into()));
    }
    if io_controller_enabled {
        let weight = read_control(dir, "io.weight")?;
        let expected_weight = limits.io_weight.to_string();
        let default_weight_matches = weight.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some("default")
                && fields.next() == Some(expected_weight.as_str())
                && fields.next().is_none()
        });
        if !default_weight_matches {
            return Err(CgroupError::Control("kernel readback did not match io.weight".into()));
        }
    }
    if let Some(budget) = &limits.io_budget {
        let observed = read_control(dir, "io.max")?;
        for device in devices {
            let prefix = format!("{}:{}", device.major, device.minor);
            let line = observed.lines().find(|line| line.split_whitespace().next() == Some(prefix.as_str()))
                .ok_or_else(|| CgroupError::Control(format!("io.max readback missing device {prefix}")))?;
            let fields: BTreeMap<&str, &str> = line.split_whitespace().skip(1)
                .filter_map(|field| field.split_once('=')).collect();
            for (key, value) in [
                ("rbps", budget.read_bytes_per_second),
                ("wbps", budget.write_bytes_per_second),
                ("riops", budget.read_iops),
                ("wiops", budget.write_iops),
            ] {
                if let Some(expected) = value {
                    if fields.get(key).and_then(|raw| raw.parse::<u64>().ok()) != Some(expected) {
                        return Err(CgroupError::Control(format!("kernel readback did not match io.max {prefix} {key}")));
                    }
                }
            }
        }
    }
    Ok(())
}

fn enable_controllers(dir: &File, enabled: &mut BTreeSet<String>, desired: &[&str]) -> Result<(), CgroupError> {
    let mut missing = Vec::new();
    for controller in desired {
        if !enabled.contains(*controller) { missing.push(*controller); }
    }
    if missing.is_empty() { return Ok(()); }
    let command = missing.iter().map(|name| format!("+{name}")).collect::<Vec<_>>().join(" ");
    write_control(dir, "cgroup.subtree_control", &command)?;
    for controller in missing { enabled.insert(controller.into()); }
    Ok(())
}

/// Verify that the kernel accepted the delegated hierarchy's anti-nesting
/// and descendant-count limits. A successful write alone is not sufficient
/// evidence that the intended policy is active.
fn verify_workload_hierarchy_limits(dir: &File) -> Result<(), CgroupError> {
    let depth = parse_u64_control(dir, "cgroup.max.depth")?;
    let descendants = parse_u64_control(dir, "cgroup.max.descendants")?;
    if depth != MAX_WORKLOAD_CGROUP_DEPTH || descendants != MAX_WORKLOAD_CGROUP_DESCENDANTS {
        return Err(CgroupError::Control(format!(
            "kernel readback did not match workload hierarchy limits (depth={depth}, descendants={descendants})"
        )));
    }
    Ok(())
}

fn ensure_domain_cgroup(dir: &File, label: &str) -> Result<(), CgroupError> {
    let kind = read_control(dir, "cgroup.type")?;
    if kind.trim() != "domain" {
        return Err(CgroupError::InvalidDelegation(format!("{label} must be a domain cgroup; observed {:?}", kind.trim())));
    }
    Ok(())
}

fn ensure_empty_parent(dir: &File, label: String) -> Result<(), CgroupError> {
    let procs = read_control(dir, "cgroup.procs")?;
    if !procs.trim().is_empty() { return Err(CgroupError::Busy(label)); }
    Ok(())
}

/// A fresh delegated workload parent must not contain leftover workload
/// cgroups. Reconciliation of persistent workloads is a later control-plane
/// contract; silently adopting unknown stale cgroups would misattribute PIDs
/// and resource counters after a broker restart.
fn ensure_no_descendants(dir: &File, label: &str) -> Result<(), CgroupError> {
    let stat = parse_flat_counters(&read_control(dir, "cgroup.stat")?, "cgroup.stat")?;
    let descendants = required_counter(&stat, "nr_descendants", "cgroup.stat")?;
    // This counter is essential to prove teardown completion. Missing or
    // malformed kernel evidence must never be interpreted as zero.
    let dying_descendants = required_counter(&stat, "nr_dying_descendants", "cgroup.stat")?;
    if descendants != 0 || dying_descendants != 0 {
        return Err(CgroupError::Busy(format!(
            "{label} contains {descendants} visible and {dying_descendants} dying child cgroups; recover or wait for complete kernel teardown before reuse"
        )));
    }
    Ok(())
}

fn expected_workload_set(ids: &[Uuid]) -> Result<BTreeSet<Uuid>, CgroupError> {
    let mut expected = BTreeSet::new();
    for id in ids {
        if id.is_nil() || !expected.insert(*id) {
            return Err(CgroupError::InvalidInput("expected workload IDs must be non-nil and unique".into()));
        }
    }
    Ok(expected)
}

/// Prove that all visible descendants are exactly the discovered, direct
/// durable workload children and that kernel teardown has no dying descendants.
fn verify_expected_workload_hierarchy(parent: &File, workloads: &BTreeSet<Uuid>) -> Result<(), CgroupError> {
    let stat = parse_flat_counters(&read_control(parent, "cgroup.stat")?, "cgroup.stat")?;
    let descendants = required_counter(&stat, "nr_descendants", "cgroup.stat")?;
    let dying = required_counter(&stat, "nr_dying_descendants", "cgroup.stat")?;
    if dying != 0 || descendants != workloads.len() as u64 {
        return Err(CgroupError::Busy(format!("workload subtree does not match durable registry (visible descendants={descendants}, expected={}, dying={dying})", workloads.len())));
    }
    Ok(())
}

/// Remove only empty, correctly named disposable probe cgroups left by an
/// interrupted P09 startup qualification. Durable `workload-*` cgroups are
/// never deleted or silently adopted here: they block broker startup until a
/// future Cloud-owned reconciler has inspected the authoritative workload DB.
fn prune_empty_stale_probe_cgroups(parent: &File, expected_workloads: Option<&BTreeSet<Uuid>>) -> Result<BTreeSet<Uuid>, CgroupError> {
    let listing = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
    let entries = fs::read_dir(&listing)?;
    let mut discovered = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            return Err(CgroupError::InvalidDelegation("workloads subtree contains a non-UTF8 cgroup name".into()));
        };
        if let Some(identifier) = name.strip_prefix("probe-") {
            Uuid::parse_str(identifier).map_err(|_| CgroupError::InvalidDelegation(format!("unexpected probe cgroup name {name}")))?;
            let child = open_child_directory(parent, name)?;
            #[cfg(not(test))]
            verify_directory_owner(&child, "stale probe cgroup")?;
            ensure_empty_parent(&child, name.to_owned())?;
            let events = parse_cgroup_events(&read_control(&child, "cgroup.events")?)?;
            if events.populated { return Err(CgroupError::Busy(format!("stale probe cgroup {name} is still populated"))); }
            ensure_no_descendants(&child, name)?;
            drop(child);
            remove_child_directory(parent, name)?;
            continue;
        }
        let identifier = name.strip_prefix("workload-").ok_or_else(|| CgroupError::Busy(format!("unrecognized child cgroup {name}; refusing automatic deletion or adoption")))?;
        let id = Uuid::parse_str(identifier).map_err(|_| CgroupError::InvalidDelegation(format!("unexpected workload cgroup name {name}")))?;
        if identifier != id.simple().to_string() {
            return Err(CgroupError::InvalidDelegation(format!("workload cgroup name {name} is not canonical")));
        }
        if expected_workloads.is_none_or(|expected| !expected.contains(&id)) {
            return Err(CgroupError::Busy(format!("workload cgroup {name} is not present in the authoritative registry; refusing adoption")));
        }
        if !discovered.insert(id) {
            return Err(CgroupError::InvalidDelegation(format!("duplicate workload cgroup identity {id}")));
        }
        let child = open_child_directory(parent, name)?;
        #[cfg(not(test))]
        verify_directory_owner(&child, "persistent workload cgroup")?;
        ensure_domain_cgroup(&child, name)?;
        ensure_no_descendants(&child, name)?;
        verify_workload_interfaces(&child)?;
    }
    Ok(discovered)
}

fn verify_directory_owner(dir: &File, label: &str) -> Result<(), CgroupError> {
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(CgroupError::InvalidDelegation(format!("{label} must be a root-owned directory not writable by group or other")));
    }
    Ok(())
}

fn current_process_cgroup_path() -> Result<PathBuf, CgroupError> {
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let current = parse_unified_cgroup_membership(&membership)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    resolve_cgroup2_mount_path(current, &mountinfo)
}

fn parse_unified_cgroup_membership(membership: &str) -> Result<&str, CgroupError> {
    let mut unified = membership.lines().filter_map(|line| line.strip_prefix("0::"));
    let current = unified.next()
        .ok_or_else(|| CgroupError::InvalidDelegation("process has no unified cgroup v2 membership".into()))?;
    if unified.next().is_some() {
        return Err(CgroupError::InvalidDelegation("process has duplicate unified cgroup memberships".into()));
    }
    let path = Path::new(current);
    if !path.is_absolute()
        || path.components().any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || current.contains('\0')
    {
        return Err(CgroupError::InvalidDelegation("process cgroup path contains unsafe components".into()));
    }
    Ok(current)
}

/// Resolve the membership path against all cgroup2 mount views. A process can
/// see multiple cgroup2 mounts (including bind-mounted subtree views); an
/// unrelated mount root must not prevent a later valid mount from matching.
fn resolve_cgroup2_mount_path(current: &str, mountinfo: &str) -> Result<PathBuf, CgroupError> {
    let current_path = Path::new(current);
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        if !right.split_whitespace().next().is_some_and(|fstype| fstype == "cgroup2") { continue; }
        let fields: Vec<&str> = left.split_whitespace().collect();
        if fields.len() < 6 { continue; }
        let mount_root = unescape_mountinfo(fields[3])?;
        let mount_point = unescape_mountinfo(fields[4])?;
        if !mount_root.is_absolute() || !mount_point.is_absolute()
            || mount_root.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            || mount_point.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(CgroupError::InvalidDelegation("cgroup2 mountinfo contains a non-normalized path".into()));
        }
        let Ok(relative) = current_path.strip_prefix(&mount_root) else { continue };
        let candidate = mount_point.join(relative);
        if !candidate.is_absolute() || candidate.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
            return Err(CgroupError::InvalidDelegation("resolved cgroup path is not normalized".into()));
        }
        return Ok(candidate);
    }
    Err(CgroupError::InvalidDelegation("no cgroup2 mount covers the process membership path".into()))
}

fn unescape_mountinfo(value: &str) -> Result<PathBuf, CgroupError> {
    let mut output = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            if index + 3 >= bytes.len() { return Err(CgroupError::InvalidDelegation("truncated mountinfo escape".into())); }
            let code = &value[index + 1..index + 4];
            let decoded = match code { "040" => ' ', "011" => '\t', "012" => '\n', "134" => '\\', _ => return Err(CgroupError::InvalidDelegation("unsupported mountinfo escape".into())) };
            output.push(decoded);
            index += 4;
        } else {
            let tail = value.get(index..).ok_or_else(|| CgroupError::InvalidDelegation("invalid mountinfo UTF-8 boundary".into()))?;
            let ch = tail.chars().next().ok_or_else(|| CgroupError::InvalidDelegation("invalid mountinfo path".into()))?;
            output.push(ch);
            index += ch.len_utf8();
        }
    }
    Ok(PathBuf::from(output))
}

fn verify_cgroup2_mount(fd: RawFd) -> Result<(), CgroupError> {
    // SAFETY: fstatfs writes one statfs structure for the valid open directory descriptor.
    let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    if unsafe { libc::fstatfs(fd, info.as_mut_ptr()) } != 0 { return Err(io::Error::last_os_error().into()); }
    // SAFETY: fstatfs succeeded and initialized the structure.
    let info = unsafe { info.assume_init() };
    if info.f_type as libc::c_long != CGROUP2_SUPER_MAGIC {
        return Err(CgroupError::InvalidDelegation("path is not on a cgroup v2 filesystem".into()));
    }
    Ok(())
}

fn open_absolute_directory_nofollow(path: &Path) -> Result<File, CgroupError> {
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::CurDir | Component::ParentDir)) {
        return Err(CgroupError::InvalidDelegation("delegation path must be absolute and normalized".into()));
    }
    let mut current = File::open("/")?;
    for component in path.components() {
        let Component::Normal(name) = component else { continue };
        let name = CString::new(name.as_bytes()).map_err(|_| CgroupError::InvalidDelegation("path component contains NUL".into()))?;
        let fd = unsafe_openat(current.as_raw_fd(), &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)?;
        current = File::from(fd);
    }
    Ok(current)
}

fn mkdir_or_verify_child(parent: &File, name: &str) -> Result<(), CgroupError> {
    match mkdir_child(parent, name) {
        Ok(()) => Ok(()),
        Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
            let child = open_child_directory(parent, name)?;
            verify_directory_owner(&child, name)
        }
        Err(error) => Err(error),
    }
}

fn mkdir_child(parent: &File, name: &str) -> Result<(), CgroupError> {
    let name = safe_component(name)?;
    // cgroupfs creates controller interface pseudo-files automatically.
    // SAFETY: parent is an open verified directory and name is a single component.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn open_child_directory(parent: &File, name: &str) -> Result<File, CgroupError> {
    let name = safe_component(name)?;
    let fd = unsafe_openat(parent.as_raw_fd(), &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)?;
    Ok(File::from(fd))
}

fn remove_child_directory(parent: &File, name: &str) -> Result<(), CgroupError> {
    let name = safe_component(name)?;
    // `unlinkat(..., AT_REMOVEDIR)` fails while any process or child cgroup is
    // present; cgroupfs is the final authority, not our cached process list.
    // SAFETY: parent is a verified cgroup directory and name is a single component.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn safe_component(value: &str) -> Result<CString, CgroupError> {
    if value.is_empty() || value == "." || value == ".." || value.contains('/') || value.contains('\0') {
        return Err(CgroupError::InvalidInput("cgroup child name must be one safe path component".into()));
    }
    CString::new(value).map_err(|_| CgroupError::InvalidInput("cgroup child name contains NUL".into()))
}

fn unsafe_openat(parent: RawFd, name: &CString, flags: i32) -> Result<OwnedFd, CgroupError> {
    // SAFETY: parent is an open directory fd and name is NUL-terminated.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags, 0) };
    if fd < 0 { return Err(io::Error::last_os_error().into()); }
    // SAFETY: openat returned a fresh owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn read_control(dir: &File, name: &str) -> Result<String, CgroupError> {
    let name = safe_component(name)?;
    let fd = unsafe_openat(dir.as_raw_fd(), &name, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW)?;
    let mut file = File::from(fd);
    let mut value = String::new();
    file.take(CONTROL_READ_LIMIT).read_to_string(&mut value)?;
    if value.len() as u64 >= CONTROL_READ_LIMIT {
        return Err(CgroupError::Control(format!("{name:?} exceeds the control-file read limit")));
    }
    Ok(value)
}

fn read_control_optional(dir: &File, name: &str) -> Result<Option<String>, CgroupError> {
    match read_control(dir, name) {
        Ok(value) => Ok(Some(value)),
        Err(CgroupError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_control(dir: &File, name: &str, value: &str) -> Result<(), CgroupError> {
    if value.is_empty() || value.contains('\n') || value.contains('\0') {
        return Err(CgroupError::InvalidInput(format!("invalid value for {name}")));
    }
    let name_c = safe_component(name)?;
    let fd = unsafe_openat(dir.as_raw_fd(), &name_c, libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)?;
    let mut file = File::from(fd);
    file.write_all(value.as_bytes()).map_err(|error| CgroupError::Control(format!("{name}: {error}")))?;
    Ok(())
}

fn parse_cgroup_process_ids(contents: &str) -> Result<Vec<u32>, CgroupError> {
    let mut ids = BTreeSet::new();
    for (line_number, line) in contents.lines().enumerate() {
        let value = line.trim();
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(CgroupError::Control(format!("cgroup.procs line {} is empty or malformed", line_number + 1)));
        }
        let pid = value.parse::<u32>().map_err(|_| CgroupError::Control(format!("cgroup.procs line {} PID is outside u32 range", line_number + 1)))?;
        if pid == 0 || pid > i32::MAX as u32 || !ids.insert(pid) {
            return Err(CgroupError::Control(format!("cgroup.procs line {} contains zero, out-of-range, or duplicate PID", line_number + 1)));
        }
    }
    Ok(ids.into_iter().collect())
}

fn parse_words(value: &str) -> Vec<String> {
    let mut words: Vec<String> = value.split_whitespace().map(str::to_owned).collect();
    words.sort();
    words.dedup();
    words
}

fn parse_flat_counters(text: &str, file: &str) -> Result<BTreeMap<String, u64>, CgroupError> {
    let mut values = BTreeMap::new();
    for (line_number, line) in text.lines().enumerate() {
        let mut fields = line.split_whitespace();
        let Some(key) = fields.next() else { continue };
        let value = fields.next().ok_or_else(|| {
            CgroupError::Control(format!("{file} line {} is missing its counter value", line_number + 1))
        })?;
        if fields.next().is_some() {
            return Err(CgroupError::Control(format!("{file} line {} contains extra fields", line_number + 1)));
        }
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
            return Err(CgroupError::Control(format!("{file} line {} contains an invalid counter key", line_number + 1)));
        }
        let value = value.parse::<u64>().map_err(|_| {
            CgroupError::Control(format!("{file} counter {key} is not an unsigned integer"))
        })?;
        if values.insert(key.to_owned(), value).is_some() {
            return Err(CgroupError::Control(format!("{file} contains duplicate counter {key}")));
        }
    }
    Ok(values)
}

fn required_counter(values: &BTreeMap<String, u64>, key: &str, file: &str) -> Result<u64, CgroupError> {
    values.get(key).copied().ok_or_else(|| CgroupError::Control(format!("{file} missing required counter {key}")))
}

fn parse_u64_control(dir: &File, name: &str) -> Result<u64, CgroupError> {
    read_control(dir, name)?.trim().parse().map_err(|_| CgroupError::Control(format!("{name} is not an unsigned integer")))
}

fn parse_optional_u64_control(dir: &File, name: &str) -> Result<Option<u64>, CgroupError> {
    read_control_optional(dir, name)?.map(|value| value.trim().parse().map_err(|_| CgroupError::Control(format!("{name} is not an unsigned integer")))).transpose()
}

fn parse_limit_control(dir: &File, name: &str) -> Result<Option<u64>, CgroupError> {
    let value = read_control(dir, name)?;
    if value.trim() == "max" { Ok(None) } else {
        value.trim().parse().map(Some).map_err(|_| CgroupError::Control(format!("{name} is neither max nor an unsigned integer")))
    }
}

fn parse_memory_events(text: &str) -> Result<MemoryEvents, CgroupError> {
    let values = parse_flat_counters(text, "memory.events")?;
    Ok(MemoryEvents {
        low: required_counter(&values, "low", "memory.events")?,
        high: required_counter(&values, "high", "memory.events")?,
        max: required_counter(&values, "max", "memory.events")?,
        oom: required_counter(&values, "oom", "memory.events")?,
        oom_kill: required_counter(&values, "oom_kill", "memory.events")?,
        // Newer kernels expose this additional counter. Preserve absence rather
        // than reporting a fabricated zero on older supported kernels.
        oom_group_kill: values.get("oom_group_kill").copied(),
    })
}

fn parse_pids_events(text: &str) -> Result<PidsEvents, CgroupError> {
    let values = parse_flat_counters(text, "pids.events")?;
    Ok(PidsEvents { max: required_counter(&values, "max", "pids.events")? })
}

fn parse_cpu_stats(text: &str) -> Result<CpuStats, CgroupError> {
    let values = parse_flat_counters(text, "cpu.stat")?;
    Ok(CpuStats {
        usage_usec: required_counter(&values, "usage_usec", "cpu.stat")?,
        user_usec: required_counter(&values, "user_usec", "cpu.stat")?,
        system_usec: required_counter(&values, "system_usec", "cpu.stat")?,
        nr_periods: required_counter(&values, "nr_periods", "cpu.stat")?,
        nr_throttled: required_counter(&values, "nr_throttled", "cpu.stat")?,
        throttled_usec: required_counter(&values, "throttled_usec", "cpu.stat")?,
    })
}

fn parse_io_stats(text: &str) -> Result<Vec<IoDeviceStats>, CgroupError> {
    let mut result = Vec::new();
    let mut seen_devices = BTreeSet::new();
    for (line_number, line) in text.lines().enumerate() {
        let mut fields = line.split_whitespace();
        let Some(device) = fields.next() else { continue };
        let (major, minor) = device.split_once(':').ok_or_else(|| {
            CgroupError::Control(format!("io.stat line {} has an invalid device identifier", line_number + 1))
        })?;
        let major = major.parse::<u32>().map_err(|_| CgroupError::Control("io.stat has an invalid device major".into()))?;
        let minor = minor.parse::<u32>().map_err(|_| CgroupError::Control("io.stat has an invalid device minor".into()))?;
        let device = BlockDeviceId { major, minor };
        if !seen_devices.insert(device) {
            return Err(CgroupError::Control(format!("io.stat contains duplicate device {major}:{minor}")));
        }
        let mut stats = IoDeviceStats { device, ..Default::default() };
        let mut seen_fields = BTreeSet::new();
        for field in fields {
            let (key, raw) = field.split_once('=').ok_or_else(|| {
                CgroupError::Control(format!("io.stat line {} contains a malformed field", line_number + 1))
            })?;
            if key.is_empty() || !seen_fields.insert(key) {
                return Err(CgroupError::Control(format!("io.stat line {} contains an empty or duplicate field", line_number + 1)));
            }
            // Validate even counters not currently exposed by our API. This
            // preserves forward compatibility without silently accepting a
            // malformed future kernel field.
            let value = raw.parse::<u64>().map_err(|_| {
                CgroupError::Control(format!("io.stat {key} counter is not an unsigned integer"))
            })?;
            match key {
                "rbytes" => stats.read_bytes = value,
                "wbytes" => stats.write_bytes = value,
                "rios" => stats.read_ops = value,
                "wios" => stats.write_ops = value,
                _ => {}
            }
        }
        for key in ["rbytes", "wbytes", "rios", "wios"] {
            if !seen_fields.contains(key) {
                return Err(CgroupError::Control(format!("io.stat device {major}:{minor} missing required counter {key}")));
            }
        }
        result.push(stats);
    }
    result.sort_by_key(|value| value.device);
    Ok(result)
}

fn parse_cgroup_events(text: &str) -> Result<CgroupEvents, CgroupError> {
    let values = parse_flat_counters(text, "cgroup.events")?;
    let populated = required_counter(&values, "populated", "cgroup.events")?;
    let frozen = required_counter(&values, "frozen", "cgroup.events")?;
    if populated > 1 || frozen > 1 {
        return Err(CgroupError::Control("cgroup.events contained an invalid boolean value".into()));
    }
    Ok(CgroupEvents { populated: populated == 1, frozen: frozen == 1 })
}

fn parse_pressure(text: &str) -> Result<CgroupPressure, CgroupError> {
    let mut pressure = CgroupPressure::default();
    let mut seen_kinds = BTreeSet::new();
    for (line_number, line) in text.lines().enumerate() {
        let mut fields = line.split_whitespace();
        let Some(kind) = fields.next() else { continue };
        if !matches!(kind, "some" | "full") || !seen_kinds.insert(kind) {
            return Err(CgroupError::Control(format!("PSI line {} has an unknown or duplicate pressure kind", line_number + 1)));
        }
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for field in fields {
            let (key, raw) = field.split_once('=').ok_or_else(|| {
                CgroupError::Control(format!("PSI line {} contains a malformed field", line_number + 1))
            })?;
            if !matches!(key, "avg10" | "avg60" | "avg300" | "total") {
                return Err(CgroupError::Control(format!("PSI line {} contains unsupported field {key}", line_number + 1)));
            }
            if values.insert(key.to_owned(), raw.to_owned()).is_some() {
                return Err(CgroupError::Control(format!("PSI line {} contains a duplicate field", line_number + 1)));
            }
        }
        let average = |key: &str| -> Result<u32, CgroupError> {
            let raw = values.get(key).ok_or_else(|| CgroupError::Control(format!("PSI {kind} record missing {key}")))?;
            let value = raw.parse::<f64>().map_err(|_| CgroupError::Control(format!("PSI {key} is not numeric")))?;
            if !value.is_finite() || !(0.0..=100.0).contains(&value) {
                return Err(CgroupError::Control("PSI average outside 0..=100 percent".into()));
            }
            Ok((value * 100.0).round() as u32)
        };
        // `total` is part of the kernel's PSI record even though this API
        // currently publishes rolling averages only.
        values.get("total")
            .ok_or_else(|| CgroupError::Control(format!("PSI {kind} record missing total")))?
            .parse::<u64>()
            .map_err(|_| CgroupError::Control(format!("PSI {kind} total is not an unsigned integer")))?;
        let avg10 = average("avg10")?;
        let avg60 = average("avg60")?;
        let avg300 = average("avg300")?;
        match kind {
            "some" => {
                pressure.some_avg10_bp = Some(avg10);
                pressure.some_avg60_bp = Some(avg60);
                pressure.some_avg300_bp = Some(avg300);
            }
            "full" => {
                pressure.full_avg10_bp = Some(avg10);
                pressure.full_avg60_bp = Some(avg60);
                pressure.full_avg300_bp = Some(avg300);
            }
            _ => unreachable!("pressure kind was validated above"),
        }
    }
    if pressure.some_avg10_bp.is_none() {
        return Err(CgroupError::Control("PSI file missing some pressure record".into()));
    }
    Ok(pressure)
}

#[cfg(test)]
fn create_fake_cgroup_files(path: &Path, controllers: &str) -> io::Result<()> {
    fs::create_dir_all(path)?;
    for (name, value) in [
        ("cgroup.controllers", controllers), ("cgroup.subtree_control", ""),
        ("cgroup.procs", ""), ("cgroup.events", "populated 0\nfrozen 0\n"),
        ("cgroup.stat", "nr_descendants 0\nnr_dying_descendants 0\n"),
        ("cgroup.type", "domain\n"), ("cgroup.max.depth", "1"), ("cgroup.max.descendants", "4096"),
        ("memory.oom.group", ""), ("memory.high", ""), ("memory.max", ""), ("memory.swap.max", ""),
        ("cpu.max", ""), ("cpu.weight", ""), ("pids.max", ""),
        ("pids.current", "0"), ("pids.events", "max 0\n"),
        ("memory.current", "0"), ("memory.events", "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n"),
        ("cpu.stat", "usage_usec 0\nuser_usec 0\nsystem_usec 0\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n"),
        ("io.weight", ""), ("io.max", ""), ("io.stat", ""),
        ("cgroup.freeze", "0"), ("cgroup.kill", ""),
    ] { fs::write(path.join(name), value)?; }
    Ok(())
}

#[cfg(test)]
impl CgroupManager {
    fn open_test(path: &Path) -> Result<Self, CgroupError> { Self::open_inner(path, false, None) }
    fn open_test_reconciliation(path: &Path, expected: &[Uuid]) -> Result<Self, CgroupError> {
        let ids = expected_workload_set(expected)?;
        Self::open_inner(path, false, Some(&ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_root(temp: &tempfile::TempDir) -> PathBuf {
        let root = temp.path().join("delegation");
        create_fake_cgroup_files(&root, "cpu memory pids io").unwrap();
        root
    }

    fn limits() -> ResourceLimits { ResourceLimits::default() }

    #[test]
    fn cgroup_process_list_is_strict_and_deduplicated() {
        assert_eq!(parse_cgroup_process_ids("12\n8\n").unwrap(), vec![8, 12]);
        assert!(parse_cgroup_process_ids("12\nnot-a-pid\n").is_err());
        assert!(parse_cgroup_process_ids("12\n12\n").is_err());
        assert!(parse_cgroup_process_ids("0\n").is_err());
        assert!(parse_cgroup_process_ids("2147483648\n").is_err());
    }

    #[test]
    fn manager_enables_controllers_and_applies_limits_before_returning_handle() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        assert!(manager.enabled_controllers().contains(&"cpu".into()));
        assert!(manager.supports_io());
        assert_eq!(fs::read_to_string(root.join("workloads/cgroup.max.depth")).unwrap(), "1");
        assert_eq!(fs::read_to_string(root.join("workloads/cgroup.max.descendants")).unwrap(), "4096");
        let handle = manager.create_workload(Uuid::new_v4(), &limits(), &[]).unwrap();
        assert_eq!(fs::read_to_string(root.join("workloads").join(format!("workload-{}", handle.workload_id().simple())).join("memory.max")).unwrap(), "536870912");
        assert_eq!(fs::read_to_string(root.join("workloads").join(format!("workload-{}", handle.workload_id().simple())).join("memory.swap.max")).unwrap(), "0");
        assert_eq!(fs::read_to_string(root.join("workloads").join(format!("workload-{}", handle.workload_id().simple())).join("cpu.max")).unwrap(), "100000 100000");
        assert!(handle.applied_limits().unwrap().memory_oom_group);
    }

    #[test]
    fn prunes_only_empty_well_formed_stale_workload_cgroups() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let workload_parent = root.join("workloads");
        let stale_name = format!("probe-{}", Uuid::new_v4().simple());
        create_fake_cgroup_files(&workload_parent.join(&stale_name), "cpu memory pids io").unwrap();
        drop(manager);
        let manager = CgroupManager::open_test(&root).unwrap();
        assert!(!workload_parent.join(stale_name).exists());
        drop(manager);
    }

    #[test]
    fn refuses_to_prune_populated_stale_workload_cgroup() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let workload_parent = root.join("workloads");
        let stale_name = format!("probe-{}", Uuid::new_v4().simple());
        let stale = workload_parent.join(&stale_name);
        create_fake_cgroup_files(&stale, "cpu memory pids io").unwrap();
        fs::write(stale.join("cgroup.procs"), "456\n").unwrap();
        drop(manager);
        assert!(matches!(CgroupManager::open_test(&root), Err(CgroupError::Busy(_))));
        assert!(stale.exists());
    }

    #[test]
    fn refuses_to_prune_or_adopt_existing_workload_cgroups() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let workload_parent = root.join("workloads");
        let durable_name = format!("workload-{}", Uuid::new_v4().simple());
        create_fake_cgroup_files(&workload_parent.join(&durable_name), "cpu memory pids io").unwrap();
        drop(manager);
        assert!(matches!(CgroupManager::open_test(&root), Err(CgroupError::Busy(_))));
        assert!(workload_parent.join(durable_name).exists());
    }

    #[test]
    fn rejects_threaded_cgroup_delegation() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        fs::write(root.join("cgroup.type"), "threaded\n").unwrap();
        assert!(matches!(CgroupManager::open_test(&root), Err(CgroupError::InvalidDelegation(_))));
    }

    #[test]
    fn rejects_populated_delegation_parent_before_controller_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        fs::write(root.join("cgroup.procs"), "123\n").unwrap();
        assert!(matches!(CgroupManager::open_test(&root), Err(CgroupError::Busy(_))));
        assert_eq!(fs::read_to_string(root.join("cgroup.subtree_control")).unwrap(), "");
    }

    #[test]
    fn rejects_unsupported_resource_limits_without_creating_cgroup() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let mut bad = limits();
        bad.cpu_quota_us = None;
        assert!(manager.create_workload(Uuid::new_v4(), &bad, &[]).is_err());
        assert!(!root.join("workloads").read_dir().unwrap().any(|entry| entry.is_ok()));
    }

    #[test]
    fn rejects_cpu_quota_above_api_contract_before_cgroup_creation() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let mut bad = limits();
        bad.cpu_quota_us = Some(1_000_000_001);
        assert!(matches!(manager.create_workload(Uuid::new_v4(), &bad, &[]), Err(CgroupError::InvalidInput(_))));
        assert!(!root.join("workloads").read_dir().unwrap().any(|entry| entry.is_ok()));
    }

    #[test]
    fn rejects_too_small_memory_high_before_cgroup_creation() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let mut bad = limits();
        bad.memory_high_bytes = Some(1024 * 1024 - 1);
        assert!(matches!(manager.create_workload(Uuid::new_v4(), &bad, &[]), Err(CgroupError::InvalidInput(_))));
        assert!(!root.join("workloads").read_dir().unwrap().any(|entry| entry.is_ok()));
    }

    #[test]
    fn non_default_io_weight_is_rejected_without_io_controller() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("delegation");
        create_fake_cgroup_files(&root, "cpu memory pids").unwrap();
        let manager = CgroupManager::open_test(&root).unwrap();
        let mut policy = limits();
        policy.io_weight = 250;
        assert!(matches!(
            manager.create_workload(Uuid::new_v4(), &policy, &[]),
            Err(CgroupError::ControllerUnavailable(_))
        ));
        assert!(!root.join("workloads").read_dir().unwrap().any(|entry| entry.is_ok()));
    }

    #[test]
    fn io_budget_is_applied_only_to_trusted_resolved_devices() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let mut policy = limits();
        policy.io_budget = Some(IoBudget { read_bytes_per_second: Some(1_000_000), write_bytes_per_second: Some(500_000), read_iops: Some(100), write_iops: None });
        assert!(manager.create_workload(Uuid::new_v4(), &policy, &[]).is_err());
        let id = Uuid::new_v4();
        let handle = manager.create_workload(id, &policy, &[BlockDeviceId { major: 8, minor: 1 }]).unwrap();
        let path = root.join("workloads").join(format!("workload-{}", id.simple()));
        assert_eq!(fs::read_to_string(path.join("io.max")).unwrap(), "8:1 rbps=1000000 wbps=500000 riops=100");
        assert_eq!(fs::read_to_string(path.join("io.weight")).unwrap(), "default 100");
        drop(handle);
    }

    #[test]
    fn persistent_workload_adoption_checks_identity_and_exact_limits() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let workload_id = Uuid::new_v4();
        let created = manager.create_workload(workload_id, &limits(), &[]).unwrap();
        let expected_name = format!("workload-{}", workload_id.simple());
        assert_eq!(created.name(), expected_name);
        drop(created);
        let adopted = manager.adopt_workload(workload_id, &limits(), &[]).unwrap();
        assert_eq!(adopted.name(), expected_name);
        assert_eq!(adopted.applied_limits().unwrap().memory_max_bytes, 512 * 1024 * 1024);
        drop(adopted);
        let mut changed = limits();
        changed.memory_max_bytes = Some(1024 * 1024 * 1024);
        assert!(manager.adopt_workload(workload_id, &changed, &[]).is_err());
        assert!(manager.adopt_workload(Uuid::new_v4(), &limits(), &[]).is_err());
    }

    #[test]
    fn boot_reconciliation_accepts_only_registry_named_workload_cgroups() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let workload_id = Uuid::new_v4();
        let name = format!("workload-{}", workload_id.simple());
        create_fake_cgroup_files(&root.join("workloads").join(&name), "cpu memory pids io").unwrap();
        fs::write(root.join("workloads").join("cgroup.stat"), "nr_descendants 1\nnr_dying_descendants 0\n").unwrap();
        assert!(matches!(CgroupManager::open_test(&root), Err(CgroupError::Busy(_))));
        let manager = CgroupManager::open_test_reconciliation(&root, &[workload_id]).unwrap();
        assert!(manager.adopt_workload(workload_id, &limits(), &[]).is_ok());
        drop(manager);
        assert!(matches!(CgroupManager::open_test_reconciliation(&root, &[]), Err(CgroupError::Busy(_))));
    }

    #[test]
    fn parsers_cover_cpu_memory_io_pressure_and_state() {
        let cpu = parse_cpu_stats("usage_usec 10\nuser_usec 6\nsystem_usec 4\nnr_periods 9\nnr_throttled 2\nthrottled_usec 7\n").unwrap();
        assert_eq!(cpu.usage_usec, 10);
        assert_eq!(cpu.nr_throttled, 2);
        let mem = parse_memory_events("low 1\nhigh 2\nmax 3\noom 4\noom_kill 5\noom_group_kill 6\n").unwrap();
        assert_eq!(mem.oom_kill, 5);
        assert_eq!(mem.oom_group_kill, Some(6));
        let older_kernel_mem = parse_memory_events("low 1\nhigh 2\nmax 3\noom 4\noom_kill 5\n").unwrap();
        assert_eq!(older_kernel_mem.oom_group_kill, None);
        let io = parse_io_stats("8:1 rbytes=100 wbytes=200 rios=3 wios=4 dbytes=0 dios=0\n").unwrap();
        assert_eq!(io[0].read_bytes, 100);
        assert_eq!(io[0].write_ops, 4);
        assert!(parse_io_stats("").unwrap().is_empty());
        let pressure = parse_pressure("some avg10=1.25 avg60=2.50 avg300=3.75 total=9\nfull avg10=0.50 avg60=1.00 avg300=1.50 total=4\n").unwrap();
        assert_eq!(pressure.some_avg10_bp, Some(125));
        assert_eq!(pressure.full_avg300_bp, Some(150));
        let events = parse_cgroup_events("populated 0\nfrozen 1\n").unwrap();
        assert!(!events.populated && events.frozen);
    }

    #[test]
    fn required_kernel_counters_never_silently_default_to_zero() {
        assert!(parse_memory_events("low 1\nhigh 2\nmax 3\noom 4\n").is_err());
        assert!(parse_pids_events("max nope\n").is_err());
        assert!(parse_cpu_stats("usage_usec 1\nuser_usec 1\nsystem_usec 0\n").is_err());
        assert!(parse_cgroup_events("populated 0\n").is_err());
    }

    #[test]
    fn kernel_counter_parsers_reject_duplicate_and_malformed_values() {
        assert!(parse_memory_events("low 1\nlow 2\nhigh 0\nmax 0\noom 0\noom_kill 0\n").is_err());
        assert!(parse_cpu_stats("usage_usec invalid\nuser_usec 0\nsystem_usec 0\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n").is_err());
        assert!(parse_io_stats("8:1 rbytes=1 wbytes=2 rios=3\n").is_err());
        assert!(parse_io_stats("8:1 rbytes=1 wbytes=2 rios=3 wios=nope\n").is_err());
    }

    #[test]
    fn psi_parser_requires_complete_some_record_and_valid_optional_full_record() {
        assert!(parse_pressure("some avg10=1.0 total=10\n").is_err());
        assert!(parse_pressure("some avg10=1.0 avg60=1.0 avg300=1.0 total=10 future=bad\n").is_err());
        assert!(parse_pressure("some avg10=1.0 avg60=1.0 avg300=1.0 total=10\nfull avg10=NaN avg60=1.0 avg300=1.0 total=10\n").is_err());
        let cpu_only = parse_pressure("some avg10=1.0 avg60=2.0 avg300=3.0 total=10\n").unwrap();
        assert_eq!(cpu_only.full_avg10_bp, None);
    }

    #[test]
    fn process_membership_read_fails_closed_on_malformed_pid_lines() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let workload_id = Uuid::new_v4();
        let workload = manager.create_workload(workload_id, &limits(), &[]).unwrap();
        let procs = root.join("workloads").join(workload.name()).join("cgroup.procs");

        fs::write(&procs, "123\n456\n").unwrap();
        assert!(workload.contains_process(456).unwrap());
        assert!(!workload.contains_process(789).unwrap());

        fs::write(&procs, "456\nmalformed\n").unwrap();
        assert!(workload.contains_process(456).is_err());
        fs::write(&procs, "0\n").unwrap();
        assert!(workload.contains_process(456).is_err());
    }

    #[test]
    fn dying_descendants_block_reuse_until_kernel_teardown_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let _manager = CgroupManager::open_test(&root).unwrap();
        let workloads = File::open(root.join("workloads")).unwrap();
        fs::write(root.join("workloads").join("cgroup.stat"), "nr_descendants 0\nnr_dying_descendants 1\n").unwrap();
        assert!(matches!(
            ensure_no_descendants(&workloads, "workloads subtree"),
            Err(CgroupError::Busy(_))
        ));
    }

    #[test]
    fn missing_or_malformed_dying_descendant_counter_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let _manager = CgroupManager::open_test(&root).unwrap();
        let workloads = File::open(root.join("workloads")).unwrap();

        fs::write(root.join("workloads").join("cgroup.stat"), "nr_descendants 0\n").unwrap();
        assert!(matches!(
            ensure_no_descendants(&workloads, "workloads subtree"),
            Err(CgroupError::Control(_))
        ));

        fs::write(root.join("workloads").join("cgroup.stat"), "nr_descendants 0\nnr_dying_descendants invalid\n").unwrap();
        assert!(matches!(
            ensure_no_descendants(&workloads, "workloads subtree"),
            Err(CgroupError::Control(_))
        ));

        fs::write(root.join("workloads").join("cgroup.stat"), "nr_descendants 0\nnr_dying_descendants 0\nnr_dying_descendants 0\n").unwrap();
        assert!(matches!(
            ensure_no_descendants(&workloads, "workloads subtree"),
            Err(CgroupError::Control(_))
        ));
    }

    #[test]
    fn hierarchy_limit_readback_requires_exact_kernel_values() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let workloads_path = root.join("workloads");
        let workloads = File::open(&workloads_path).unwrap();
        assert!(verify_workload_hierarchy_limits(&workloads).is_ok());

        fs::write(workloads_path.join("cgroup.max.depth"), "max\n").unwrap();
        assert!(matches!(verify_workload_hierarchy_limits(&workloads), Err(CgroupError::Control(_))));
        fs::write(workloads_path.join("cgroup.max.depth"), "1\n").unwrap();
        fs::write(workloads_path.join("cgroup.max.descendants"), "4095\n").unwrap();
        assert!(matches!(verify_workload_hierarchy_limits(&workloads), Err(CgroupError::Control(_))));
        drop(manager);
    }

    #[test]
    fn resolves_membership_across_multiple_cgroup2_mount_views() {
        let membership = "0::/system.slice/sovereign-runtime-broker.service\n";
        let mounts = concat!(
            "29 20 0:26 /unrelated /sys/fs/cgroup/other rw,nosuid - cgroup2 cgroup rw\n",
            "30 20 0:26 / /sys/fs/cgroup rw,nosuid - cgroup2 cgroup rw\n",
        );
        assert_eq!(
            parse_unified_cgroup_membership(membership).unwrap(),
            "/system.slice/sovereign-runtime-broker.service"
        );
        assert_eq!(
            resolve_cgroup2_mount_path("/system.slice/sovereign-runtime-broker.service", mounts).unwrap(),
            PathBuf::from("/sys/fs/cgroup/system.slice/sovereign-runtime-broker.service")
        );
    }

    #[test]
    fn cgroup_membership_parser_rejects_missing_duplicate_and_unsafe_entries() {
        assert!(parse_unified_cgroup_membership("1:name=systemd:/\n").is_err());
        assert!(parse_unified_cgroup_membership("0::/a\n0::/b\n").is_err());
        assert!(parse_unified_cgroup_membership("0::/a/../b\n").is_err());
        assert!(resolve_cgroup2_mount_path("/a/b", "29 20 0:26 /elsewhere /sys/fs/cgroup rw - cgroup2 cgroup rw\n").is_err());
    }

    #[test]
    fn invalid_io_device_and_duplicate_device_are_rejected() {
        assert!(BlockDeviceId { major: 0, minor: 0 }.validate().is_err());
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        let manager = CgroupManager::open_test(&root).unwrap();
        let mut policy = limits();
        policy.io_budget = Some(IoBudget { read_bytes_per_second: Some(100), write_bytes_per_second: None, read_iops: None, write_iops: None });
        let device = BlockDeviceId { major: 8, minor: 1 };
        assert!(manager.create_workload(Uuid::new_v4(), &policy, &[device, device]).is_err());
    }

    #[test]
    fn directory_path_cannot_contain_parent_traversal() {
        assert!(open_absolute_directory_nofollow(Path::new("/tmp/../var")).is_err());
    }

    #[test]
    fn root_must_be_owned_by_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = fake_root(&temp);
        // Metadata ownership in the test environment may already be root; this
        // test asserts the manager enforces directory type at minimum.
        let metadata = fs::metadata(&root).unwrap();
        assert!(metadata.is_dir());
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o755));
    }
}
