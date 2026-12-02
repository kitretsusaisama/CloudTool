use sovereign_runtime_api::{
    CapabilityEvidence, CgroupCapabilities, HostCapabilities, HostIdentity, ProbeState,
    SecurityCapabilities,
};
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Read-only inventory of the Linux host features used by the Kiri-derived
/// runtime. A capability is marked `available` only when evidence supports it.
pub fn inspect_host_capabilities() -> Result<HostCapabilities, std::io::Error> {
    let host = host_identity()?;
    let mut probes = BTreeMap::new();
    inspect_namespaces(&mut probes);
    inspect_initial_user_namespace(&mut probes);
    inspect_syscalls(&mut probes);
    inspect_user_namespace_creation(&mut probes);
    inspect_filesystems(&mut probes);
    inspect_network(&mut probes);

    let cgroups = inspect_cgroups();
    let security = inspect_security(&mut probes);
    let mut warnings = Vec::new();

    if !host.running_as_root {
        warnings.push("broker is not running with effective uid 0; privileged runtime operations will be unavailable".into());
    }
    if !cgroups.v2_mounted {
        warnings.push("unified cgroup v2 hierarchy is not mounted".into());
    }
    if !cgroups.available_controllers.iter().any(|c| c == "cpu") {
        warnings.push("cpu controller is not available in the broker cgroup".into());
    }
    if !cgroups.available_controllers.iter().any(|c| c == "memory") {
        warnings.push("memory controller is not available in the broker cgroup".into());
    }
    if !cgroups.available_controllers.iter().any(|c| c == "pids") {
        warnings.push("pids controller is not available in the broker cgroup".into());
    }
    for controller in ["cpu", "memory", "pids"] {
        if cgroups.available_controllers.iter().any(|c| c == controller)
            && !cgroups.enabled_for_children.iter().any(|c| c == controller)
        {
            warnings.push(format!("{controller} controller is available but not enabled for child cgroups"));
        }
    }
    if !cgroups.current_cgroup_writable {
        warnings.push("broker cannot open cgroup.procs in its current cgroup for writing; delegated cgroup operations may be unavailable".into());
    }
    if !security.active_lsms.iter().any(|l| l == "apparmor" || l == "selinux") {
        warnings.push("neither AppArmor nor SELinux was detected; do not admit untrusted multi-tenant workloads".into());
    }
    if !matches!(probes.get("namespace.user_create").map(|p| p.state), Some(ProbeState::Available)) {
        warnings.push("creating a new user namespace was not confirmed; remapped tenant workloads must be rejected".into());
    }
    if !matches!(probes.get("namespace.user_initial").map(|p| p.state), Some(ProbeState::Available)) {
        warnings.push("broker is not confirmed to run in the initial user namespace; host-level runtime operations must be rejected".into());
    }

    let generated_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64;

    Ok(HostCapabilities {
        generated_at_unix_ms,
        host,
        probes,
        cgroups,
        security,
        warnings,
    })
}

fn host_identity() -> Result<HostIdentity, std::io::Error> {
    // SAFETY: uname writes a fixed-size C structure supplied by the caller.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `uts` is valid writable memory.
    if unsafe { libc::uname(&mut uts) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: uname guarantees NUL-terminated fields.
    let release = unsafe { CStr::from_ptr(uts.release.as_ptr()) }.to_string_lossy().into_owned();
    // SAFETY: uname guarantees NUL-terminated fields.
    let machine = unsafe { CStr::from_ptr(uts.machine.as_ptr()) }.to_string_lossy().into_owned();
    // SAFETY: these calls have no pointer preconditions.
    let effective_uid = unsafe { libc::geteuid() };
    // SAFETY: these calls have no pointer preconditions.
    let effective_gid = unsafe { libc::getegid() };
    Ok(HostIdentity {
        os: "linux".into(),
        architecture: machine,
        kernel_release: release,
        effective_uid,
        effective_gid,
        running_as_root: effective_uid == 0,
    })
}

fn insert(probes: &mut BTreeMap<String, CapabilityEvidence>, key: &str, state: ProbeState, evidence: impl Into<String>) {
    probes.insert(key.into(), CapabilityEvidence { state, evidence: evidence.into() });
}

fn inspect_namespaces(probes: &mut BTreeMap<String, CapabilityEvidence>) {
    for name in ["user", "pid", "mnt", "net", "uts", "ipc", "cgroup"] {
        let path = PathBuf::from(format!("/proc/thread-self/ns/{name}"));
        match fs::read_link(&path) {
            Ok(target) => insert(probes, &format!("namespace.{}", namespace_label(name)), ProbeState::Available, target.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => insert(probes, &format!("namespace.{}", namespace_label(name)), ProbeState::Unavailable, "namespace handle absent"),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => insert(probes, &format!("namespace.{}", namespace_label(name)), ProbeState::Blocked, e.to_string()),
            Err(e) => insert(probes, &format!("namespace.{}", namespace_label(name)), ProbeState::Unknown, e.to_string()),
        }
    }
}

fn namespace_label(name: &str) -> &str {
    match name { "mnt" => "mount", other => other }
}

/// Distinguish the initial user namespace from a process that is UID 0 only
/// inside a subordinate namespace. `geteuid() == 0` alone is not sufficient
/// for a host runtime broker running under a container or rootless manager.
fn inspect_initial_user_namespace(probes: &mut BTreeMap<String, CapabilityEvidence>) {
    let uid_map = match fs::read_to_string("/proc/thread-self/uid_map") {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            insert(probes, "namespace.user_initial", ProbeState::Blocked, error.to_string());
            return;
        }
        Err(error) => {
            insert(probes, "namespace.user_initial", ProbeState::Unknown, error.to_string());
            return;
        }
    };
    let identity_map = is_initial_user_namespace_map(&uid_map);
    // A seccomp filter can synthesize EPERM for NS_GET_PARENT. In that case,
    // EPERM is not proof that this is the initial user namespace. Prefer an
    // inconclusive result over granting the broker a false host-root claim.
    let seccomp_mode = fs::read_to_string("/proc/thread-self/status").ok().and_then(|status| {
        status.lines().find_map(|line| line.strip_prefix("Seccomp:")?.trim().parse::<u32>().ok())
    });
    let namespace = match fs::File::open("/proc/thread-self/ns/user") {
        Ok(file) => file,
        Err(error) => {
            insert(probes, "namespace.user_initial", ProbeState::Unknown, format!("cannot open current user namespace: {error}"));
            return;
        }
    };

    // NS_GET_PARENT is _IO(NSIO, 0x2). A returned descriptor proves this is
    // a nested namespace. EPERM at the top of the hierarchy is meaningful
    // only when the caller has CAP_SYS_ADMIN in its current user namespace;
    // otherwise lack of permission and absence of a parent are ambiguous.
    const NS_GET_PARENT: libc::c_ulong = 0xb702;
    // SAFETY: ioctl receives a live nsfs descriptor and a no-argument NS_GET_PARENT request.
    let parent_fd = unsafe { libc::ioctl(namespace.as_raw_fd(), NS_GET_PARENT) };
    if parent_fd >= 0 {
        // SAFETY: NS_GET_PARENT returned a new owned file descriptor.
        unsafe { libc::close(parent_fd) };
        insert(probes, "namespace.user_initial", ProbeState::Unavailable, "NS_GET_PARENT returned a parent user namespace");
        return;
    }

    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EPERM) {
        if seccomp_mode != Some(0) {
            insert(probes, "namespace.user_initial", ProbeState::Unknown, format!("NS_GET_PARENT returned EPERM with seccomp mode {:?}; initial namespace cannot be proven", seccomp_mode));
        } else if identity_map == Some(true) && effective_capability(21) {
            insert(probes, "namespace.user_initial", ProbeState::Available, "NS_GET_PARENT found no parent; uid_map is identity, CAP_SYS_ADMIN is effective and seccomp is disabled");
        } else if !effective_capability(21) {
            insert(probes, "namespace.user_initial", ProbeState::Blocked, "cannot distinguish the initial namespace from a nested namespace without CAP_SYS_ADMIN");
        } else if identity_map == Some(false) {
            insert(probes, "namespace.user_initial", ProbeState::Unavailable, "uid_map is remapped; process is not in the initial user namespace");
        } else {
            insert(probes, "namespace.user_initial", ProbeState::Unknown, "initial user namespace could not be confirmed from uid_map");
        }
    } else if matches!(error.raw_os_error(), Some(libc::EACCES)) {
        insert(probes, "namespace.user_initial", ProbeState::Blocked, format!("NS_GET_PARENT blocked: {error}"));
    } else {
        insert(probes, "namespace.user_initial", ProbeState::Unknown, format!("NS_GET_PARENT probe inconclusive: {error}"));
    }
}

fn is_initial_user_namespace_map(contents: &str) -> Option<bool> {
    let mut rows = Vec::new();
    for line in contents.lines() {
        let values: Option<Vec<u64>> = line.split_whitespace().map(|v| v.parse::<u64>().ok()).collect();
        let values = values?;
        if values.len() != 3 { return None; }
        rows.push(values);
    }
    Some(rows.len() == 1
        && rows[0].get(0) == Some(&0)
        && rows[0].get(1) == Some(&0)
        && rows[0].get(2) == Some(&(u32::MAX as u64)))
}

fn inspect_syscalls(probes: &mut BTreeMap<String, CapabilityEvidence>) {
    syscall_probe(probes, "syscall.clone3", || {
        // An invalid pointer is intentional: EFAULT means the syscall exists
        // without creating a child or changing host state.
        // SAFETY: syscall receives a null pointer solely for a feature probe.
        unsafe { libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 88usize) }
    });
    syscall_probe(probes, "syscall.pidfd_open", || {
        // Invalid pid must fail without opening a process descriptor.
        // SAFETY: syscall arguments are scalar and do not modify host state.
        unsafe { libc::syscall(libc::SYS_pidfd_open, -1i32, 0u32) }
    });
    syscall_probe(probes, "syscall.pidfd_send_signal", || {
        // Invalid descriptor proves syscall presence without signaling a task.
        // SAFETY: fd -1 guarantees no process receives a signal.
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, -1i32, 0i32, std::ptr::null::<libc::siginfo_t>(), 0u32) }
    });
    syscall_probe(probes, "syscall.openat2", || {
        // EFAULT from a null open_how pointer establishes syscall presence.
        // SAFETY: no file is opened because the required structure is null.
        unsafe { libc::syscall(libc::SYS_openat2, libc::AT_FDCWD, c"/".as_ptr(), std::ptr::null::<u8>(), 24usize) }
    });
    syscall_probe(probes, "syscall.mount_setattr", || {
        // EFAULT from null mount_attr is a non-mutating presence probe.
        // SAFETY: invalid pointers prevent an actual mount attribute change.
        unsafe { libc::syscall(libc::SYS_mount_setattr, -1i32, c"".as_ptr(), libc::AT_EMPTY_PATH, std::ptr::null::<u8>(), 32usize) }
    });
    syscall_probe(probes, "syscall.landlock_create_ruleset", || {
        // LANDLOCK_CREATE_RULESET_VERSION = 1. This query returns ABI version.
        // SAFETY: NULL ruleset with zero size and VERSION flag is the query form.
        unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) }
    });
}

fn syscall_probe<F>(probes: &mut BTreeMap<String, CapabilityEvidence>, key: &str, call: F)
where F: FnOnce() -> libc::c_long {
    // A successful return or an argument error proves the syscall exists.
    // ENOSYS means absent; EPERM/EACCES usually indicates seccomp or LSM block.
    // SAFETY is contained in each supplied syscall closure.
    let result = call();
    if result >= 0 {
        insert(probes, key, ProbeState::Available, format!("probe returned {result}"));
        return;
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOSYS) => insert(probes, key, ProbeState::Unavailable, "kernel returned ENOSYS"),
        Some(libc::EPERM) | Some(libc::EACCES) => insert(probes, key, ProbeState::Blocked, format!("probe blocked: {error}")),
        Some(libc::EFAULT) | Some(libc::EINVAL) | Some(libc::ESRCH) | Some(libc::EBADF) => insert(probes, key, ProbeState::Available, format!("syscall exists; invalid-argument probe: {error}")),
        _ => insert(probes, key, ProbeState::Unknown, format!("probe inconclusive: {error}")),
    }
}

fn inspect_filesystems(probes: &mut BTreeMap<String, CapabilityEvidence>) {
    let filesystems = fs::read_to_string("/proc/filesystems").unwrap_or_default();
    for fs_name in ["overlay", "tmpfs", "ext4", "xfs", "btrfs"] {
        let present = filesystems.lines().any(|line| line.split_whitespace().last() == Some(fs_name));
        insert(probes, &format!("filesystem.{fs_name}"), if present { ProbeState::Available } else { ProbeState::Unavailable }, if present { "listed in /proc/filesystems" } else { "not listed in /proc/filesystems" });
    }
    insert(probes, "filesystem.procfs", if Path::new("/proc/thread-self/status").exists() { ProbeState::Available } else { ProbeState::Unavailable }, "/proc/self/status");
    insert(probes, "filesystem.sysfs", if Path::new("/sys/fs").exists() { ProbeState::Available } else { ProbeState::Unavailable }, "/sys/fs");
}

fn inspect_network(probes: &mut BTreeMap<String, CapabilityEvidence>) {
    let nft = ["/usr/sbin/nft", "/sbin/nft", "/usr/bin/nft", "/bin/nft"].iter().find(|p| Path::new(p).is_file());
    insert(probes, "network.nft_binary", if nft.is_some() { ProbeState::Available } else { ProbeState::Unavailable }, nft.map(|p| (*p).to_string()).unwrap_or_else(|| "nft binary not found".into()));
    let net_admin = effective_capability(12);
    insert(probes, "network.cap_net_admin", if net_admin { ProbeState::Available } else { ProbeState::Unavailable }, format!("CAP_NET_ADMIN effective={net_admin}"));
    let netns = Path::new("/proc/thread-self/ns/net").exists();
    insert(probes, "network.netns", if netns { ProbeState::Available } else { ProbeState::Unavailable }, "current network namespace handle");
}

fn inspect_cgroups() -> CgroupCapabilities {
    let root = Path::new("/sys/fs/cgroup");
    let controllers_file = root.join("cgroup.controllers");
    let current_path = current_cgroup_path().map(|p| root.join(p.trim_start_matches('/')));
    let current_controllers = current_path.as_ref().and_then(|p| fs::read_to_string(p.join("cgroup.controllers")).ok()).unwrap_or_default();
    let enabled = current_path.as_ref().and_then(|p| fs::read_to_string(p.join("cgroup.subtree_control")).ok()).unwrap_or_default();
    let available_controllers = parse_words(&current_controllers);
    let enabled_for_children = parse_words(&enabled);
    let current_cgroup_writable = current_path.as_ref().is_some_and(|p| fs::OpenOptions::new().write(true).open(p.join("cgroup.procs")).is_ok());
    CgroupCapabilities {
        v2_mounted: controllers_file.is_file(),
        available_controllers,
        enabled_for_children,
        current_cgroup_writable,
    }
}

fn current_cgroup_path() -> Option<String> {
    let content = fs::read_to_string("/proc/self/cgroup").ok()?;
    content.lines().find_map(|line| line.strip_prefix("0::").map(str::to_owned))
}

fn parse_words(value: &str) -> Vec<String> {
    let mut words: Vec<String> = value.split_whitespace().map(str::to_owned).collect();
    words.sort();
    words.dedup();
    words
}

fn inspect_security(probes: &mut BTreeMap<String, CapabilityEvidence>) -> SecurityCapabilities {
    let status = fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    let seccomp_mode = status.lines().find_map(|line| line.strip_prefix("Seccomp:")?.trim().parse().ok());
    let no_new_privileges = status.lines().find_map(|line| line.strip_prefix("NoNewPrivs:")?.trim().parse::<u32>().ok()).unwrap_or(0) == 1;
    let seccomp_state = match seccomp_mode {
        Some(mode) if mode > 0 => ProbeState::Available,
        Some(_) => ProbeState::Unavailable,
        None => ProbeState::Unknown,
    };
    insert(probes, "security.seccomp", seccomp_state, format!("Seccomp mode {:?}; this reports the broker's filter state, not container profile readiness", seccomp_mode));
    insert(probes, "security.no_new_privileges", if no_new_privileges { ProbeState::Available } else { ProbeState::Unavailable }, format!("NoNewPrivs={}", u8::from(no_new_privileges)));

    let cap_eff = status.lines().find_map(|line| line.strip_prefix("CapEff:")?.split_whitespace().next()).and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0);
    let mut effective_capabilities = BTreeMap::new();
    // Keep the report complete for the kernel's advertised capability range.
    // Unknown future bits are still emitted, so a newer kernel never makes
    // the inventory silently omit a newly introduced privilege.
    const CAPABILITY_NAMES: [&str; 41] = [
        "CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_DAC_READ_SEARCH", "CAP_FOWNER",
        "CAP_FSETID", "CAP_KILL", "CAP_SETGID", "CAP_SETUID", "CAP_SETPCAP",
        "CAP_LINUX_IMMUTABLE", "CAP_NET_BIND_SERVICE", "CAP_NET_BROADCAST",
        "CAP_NET_ADMIN", "CAP_NET_RAW", "CAP_IPC_LOCK", "CAP_IPC_OWNER",
        "CAP_SYS_MODULE", "CAP_SYS_RAWIO", "CAP_SYS_CHROOT", "CAP_SYS_PTRACE",
        "CAP_SYS_PACCT", "CAP_SYS_ADMIN", "CAP_SYS_BOOT", "CAP_SYS_NICE",
        "CAP_SYS_RESOURCE", "CAP_SYS_TIME", "CAP_SYS_TTY_CONFIG", "CAP_MKNOD",
        "CAP_LEASE", "CAP_AUDIT_WRITE", "CAP_AUDIT_CONTROL", "CAP_SETFCAP",
        "CAP_MAC_OVERRIDE", "CAP_MAC_ADMIN", "CAP_SYSLOG", "CAP_WAKE_ALARM",
        "CAP_BLOCK_SUSPEND", "CAP_AUDIT_READ", "CAP_PERFMON", "CAP_BPF",
        "CAP_CHECKPOINT_RESTORE",
    ];
    let last_cap = fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(40).min(63);
    for bit in 0..=last_cap {
        let name = CAPABILITY_NAMES.get(bit as usize)
            .map(|name| (*name).to_owned())
            .unwrap_or_else(|| format!("CAP_UNKNOWN_{bit}"));
        effective_capabilities.insert(name, (cap_eff & (1u64 << bit)) != 0);
    }

    let active_lsms = fs::read_to_string("/sys/kernel/security/lsm")
        .unwrap_or_default()
        .trim().split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    let max_user_namespaces = fs::read_to_string("/proc/sys/user/max_user_namespaces").ok().and_then(|s| s.trim().parse().ok());
    let unprivileged_userns_clone = fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone").ok().and_then(|s| match s.trim() { "0" => Some(false), "1" => Some(true), _ => None });

    match fs::read_to_string("/sys/module/apparmor/parameters/enabled") {
        Ok(value) => {
            let enabled = value.trim().eq_ignore_ascii_case("y");
            insert(probes, "security.apparmor", if enabled { ProbeState::Available } else { ProbeState::Unavailable }, format!("AppArmor enabled={enabled}"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => insert(probes, "security.apparmor", ProbeState::Unavailable, "AppArmor enablement parameter not present"),
        Err(error) => insert(probes, "security.apparmor", ProbeState::Unknown, error.to_string()),
    }
    match fs::read_to_string("/sys/fs/selinux/enforce") {
        Ok(value) => match value.trim() {
            "1" => insert(probes, "security.selinux", ProbeState::Available, "SELinux is enforcing"),
            "0" => insert(probes, "security.selinux", ProbeState::Blocked, "SELinux is permissive, not enforcing"),
            other => insert(probes, "security.selinux", ProbeState::Unknown, format!("unexpected SELinux enforce value: {other}")),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => insert(probes, "security.selinux", ProbeState::Unavailable, "SELinux enforce control not present"),
        Err(error) => insert(probes, "security.selinux", ProbeState::Unknown, error.to_string()),
    }
    let landlock = probes.get("syscall.landlock_create_ruleset").cloned().unwrap_or(CapabilityEvidence { state: ProbeState::Unknown, evidence: "not probed".into() });
    probes.insert("security.landlock".into(), landlock);

    SecurityCapabilities { effective_capabilities, seccomp_mode, no_new_privileges, active_lsms, max_user_namespaces, unprivileged_userns_clone }
}

/// Probe actual CLONE_NEWUSER creation by cloning a child that immediately exits.
/// The child performs only `_exit`, so it does not touch inherited Rust locks or
/// allocator state. The parent reaps it before returning to the Tokio worker.
fn inspect_user_namespace_creation(probes: &mut BTreeMap<String, CapabilityEvidence>) {
    #[repr(C)]
    struct CloneArgsProbe {
        flags: u64,
        pidfd: u64,
        child_tid: u64,
        parent_tid: u64,
        exit_signal: u64,
        stack: u64,
        stack_size: u64,
        tls: u64,
        set_tid: u64,
        set_tid_size: u64,
        cgroup: u64,
    }
    let args = CloneArgsProbe {
        flags: libc::CLONE_NEWUSER as u64,
        pidfd: 0,
        child_tid: 0,
        parent_tid: 0,
        exit_signal: libc::SIGCHLD as u64,
        stack: 0,
        stack_size: 0,
        tls: 0,
        set_tid: 0,
        set_tid_size: 0,
        cgroup: 0,
    };
    // SAFETY: clone3 creates a separate process (no CLONE_VM); the child branch
    // calls only _exit, and the parent waits for that exact child before return.
    let child = unsafe { libc::syscall(libc::SYS_clone3, &args as *const CloneArgsProbe, std::mem::size_of::<CloneArgsProbe>()) };
    if child == 0 {
        // SAFETY: async-signal-safe process termination; no destructors are run.
        unsafe { libc::_exit(0) };
    }
    if child < 0 {
        let error = std::io::Error::last_os_error();
        let state = match error.raw_os_error() {
            Some(libc::ENOSYS) => ProbeState::Unavailable,
            Some(libc::EPERM) | Some(libc::EACCES) => ProbeState::Blocked,
            Some(libc::EINVAL) => ProbeState::Unknown,
            _ => ProbeState::Unknown,
        };
        insert(probes, "namespace.user_create", state, format!("CLONE_NEWUSER probe failed: {error}"));
        return;
    }
    let child_pid = child as libc::pid_t;
    let mut status = 0;
    loop {
        // SAFETY: waitpid reaps only the pid returned by our clone3 call.
        let waited = unsafe { libc::waitpid(child_pid, &mut status, 0) };
        if waited == child_pid { break; }
        if waited < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted { continue; }
            insert(probes, "namespace.user_create", ProbeState::Unknown, format!("CLONE_NEWUSER child could not be reaped: {error}"));
            return;
        }
    }
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        insert(probes, "namespace.user_create", ProbeState::Available, "clone3(CLONE_NEWUSER) child created and reaped successfully");
    } else {
        insert(probes, "namespace.user_create", ProbeState::Unknown, format!("CLONE_NEWUSER child exited with wait status {status}"));
    }
}

fn effective_capability(bit: u32) -> bool {
    let status = fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    status.lines().find_map(|line| line.strip_prefix("CapEff:")?.split_whitespace().next()).and_then(|s| u64::from_str_radix(s, 16).ok()).is_some_and(|mask| (mask & (1u64 << bit)) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_words_sorts_and_deduplicates() {
        assert_eq!(parse_words("memory cpu memory pids\n"), vec!["cpu", "memory", "pids"]);
    }

    #[test]
    fn initial_user_namespace_map_parser_requires_full_identity_map() {
        assert_eq!(is_initial_user_namespace_map("0 0 4294967295\n"), Some(true));
        assert_eq!(is_initial_user_namespace_map("0 100000 65536\n"), Some(false));
        assert_eq!(is_initial_user_namespace_map("0 0 nope\n"), None);
        assert_eq!(is_initial_user_namespace_map("0 0 4294967295\n1 1 1\n"), Some(false));
    }

    #[test]
    fn capability_report_is_consistent_with_linux_host() {
        let report = inspect_host_capabilities().unwrap();
        assert_eq!(report.host.os, "linux");
        assert!(!report.host.architecture.is_empty());
        assert!(report.probes.contains_key("syscall.clone3"));
        assert!(report.probes.contains_key("namespace.user"));
        assert!(report.probes.contains_key("namespace.user_initial"));
    }
}
