// P5: Native runtime support — port allocator, systemd unit lifecycle,
// and binary extraction for `runtime: native` apps.
//
// App directory layout:
//   /opt/sovereign/apps/<name>/
//   ├── bin/           # current binary
//   ├── bin.prev/      # previous binary (for rollback)
//   ├── config/        # config overrides
//   └── data/          # persistent data

use std::path::{Path, PathBuf};

use sovereign_core::error::AppError;
use tracing::{debug, instrument};

/// Default base directory for native app installations.
/// Override at runtime with `SOVEREIGN_APP_BASE_DIR` for containerized
/// or air-gapped installs that cannot write to `/opt/sovereign`.
pub fn app_base_dir() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("SOVEREIGN_APP_BASE_DIR") {
        return std::path::PathBuf::from(p);
    }
    std::path::PathBuf::from("/opt/sovereign/apps")
}

/// The V0 hardcoded default for back-compat with code that referenced
/// the `const` directly. New code should call `app_base_dir()`.
pub const APP_BASE_DIR: &str = "/opt/sovereign/apps";

/// Ephemeral port range (IANA).
pub const PORT_RANGE_MIN: u16 = 49152;
pub const PORT_RANGE_MAX: u16 = 65535;

/// Path to the port allocation lock file.
/// Override at runtime with `SOVEREIGN_PORT_LOCK_FILE`.
pub fn port_lock_file() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("SOVEREIGN_PORT_LOCK_FILE") {
        return std::path::PathBuf::from(p);
    }
    std::path::PathBuf::from("/var/lib/sovereign/ports.lock")
}

/// The V0 hardcoded default for back-compat.
pub const PORT_LOCK_FILE: &str = "/var/lib/sovereign/ports.lock";

// ---------------------------------------------------------------------------
// Port allocator
// ---------------------------------------------------------------------------

/// Allocate an available port from the ephemeral range.
///
/// Reads `/var/lib/sovereign/ports.lock` (JSON array of allocated ports),
/// finds the first unused port, adds it, and writes the file back.
/// Returns the allocated port number.
///
/// V0 note: Uses simple read-modify-write without advisory file locking.
/// The daemon is single-process, so this is safe. V1+ can add `flock`
/// via the `fs2` crate if multi-process coordination is needed.
#[instrument]
pub async fn allocate_port() -> Result<u16, AppError> {
    let lock_path = port_lock_file();

    // Ensure parent directory exists
    if let Some(parent) = lock_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| AppError::upstream(format!("create port lock dir: {e}")))?;
    }

    // Read current allocations
    let contents = tokio::fs::read_to_string(&lock_path)
        .await
        .unwrap_or_default();
    let allocated: Vec<u16> = serde_json::from_str(&contents).unwrap_or_default();

    // Find first available port
    let port = (PORT_RANGE_MIN..=PORT_RANGE_MAX)
        .find(|p| !allocated.contains(p))
        .ok_or_else(|| AppError::upstream("no available ports in ephemeral range"))?;

    // Write back with new allocation
    let mut new_allocated = allocated;
    new_allocated.push(port);
    new_allocated.sort();
    let json = serde_json::to_string(&new_allocated)
        .map_err(|e| AppError::upstream(format!("serialize port list: {e}")))?;
    tokio::fs::write(&lock_path, format!("{json}\n"))
        .await
        .map_err(|e| AppError::upstream(format!("write port lock file: {e}")))?;

    debug!(port, "allocated ephemeral port");
    Ok(port)
}

/// Release a previously allocated port.
#[instrument]
pub async fn release_port(port: u16) -> Result<(), AppError> {
    let lock_path = port_lock_file();

    if !lock_path.exists() {
        return Ok(());
    }

    let contents = tokio::fs::read_to_string(&lock_path)
        .await
        .unwrap_or_default();
    let mut allocated: Vec<u16> = serde_json::from_str(&contents).unwrap_or_default();

    allocated.retain(|p| *p != port);
    let json = serde_json::to_string(&allocated)
        .map_err(|e| AppError::upstream(format!("serialize port list: {e}")))?;
    tokio::fs::write(&lock_path, format!("{json}\n"))
        .await
        .map_err(|e| AppError::upstream(format!("write port lock file: {e}")))?;

    debug!(port, "released ephemeral port");
    Ok(())
}

// ---------------------------------------------------------------------------
// App directory management
// ---------------------------------------------------------------------------

/// Return the app base directory: `/opt/sovereign/apps/<name>`.
pub fn app_dir(name: &str) -> PathBuf {
    app_base_dir().join(name)
}

/// Return the bin directory: `/opt/sovereign/apps/<name>/bin`.
pub fn app_bin_dir(name: &str) -> PathBuf {
    app_dir(name).join("bin")
}

/// Return the previous bin directory: `/opt/sovereign/apps/<name>/bin.prev`.
pub fn app_bin_prev_dir(name: &str) -> PathBuf {
    app_dir(name).join("bin.prev")
}

/// Return the config directory: `/opt/sovereign/apps/<name>/config`.
pub fn app_config_dir(name: &str) -> PathBuf {
    app_dir(name).join("config")
}

/// Return the data directory: `/opt/sovereign/apps/<name>/data`.
pub fn app_data_dir(name: &str) -> PathBuf {
    app_dir(name).join("data")
}

/// Create the full app directory layout. Idempotent.
#[instrument(skip_all, fields(name))]
pub async fn ensure_app_dirs(name: &str) -> Result<PathBuf, AppError> {
    let base = app_dir(name);
    for subdir in ["bin", "bin.prev", "config", "data"] {
        let dir = base.join(subdir);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| AppError::upstream(format!("create dir {}: {e}", dir.display())))?;
    }
    debug!(base = %base.display(), "app directories created");
    Ok(base)
}

// ---------------------------------------------------------------------------
// Credential delivery
// ---------------------------------------------------------------------------

/// Directory holding per-unit `EnvironmentFile`s.
///
/// Override at runtime with `SOVEREIGN_CREDS_DIR` (tests, containers,
/// air-gapped installs). Values must never be rendered into the unit
/// itself: unit files are world-readable and land in journald/backups.
pub fn creds_dir() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("SOVEREIGN_CREDS_DIR") {
        return std::path::PathBuf::from(p);
    }
    std::path::PathBuf::from("/var/lib/sovereign/creds")
}

/// Path of the `EnvironmentFile` belonging to a native app's unit.
pub fn env_file_path(app_name: &str) -> PathBuf {
    creds_dir().join(format!("{}.env", unit_name(app_name)))
}

fn validate_env_name(key: &str) -> Result<(), AppError> {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => {
            return Err(AppError::validation(format!(
                "invalid environment variable name `{key}`"
            )));
        }
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(AppError::validation(format!(
            "invalid environment variable name `{key}`"
        )));
    }
    Ok(())
}

/// Render a systemd `EnvironmentFile` body.
///
/// systemd parses these files as `KEY=VALUE` with double-quote support,
/// so values are quoted and `\`/`"` escaped. Newlines and NUL cannot be
/// represented and are rejected rather than silently truncated.
pub fn render_env_file(env: &[(String, String)]) -> Result<String, AppError> {
    let mut out = String::new();
    for (k, v) in env {
        validate_env_name(k)?;
        if v.contains('\n') || v.contains('\r') || v.contains('\0') {
            return Err(AppError::validation(format!(
                "environment variable `{k}` contains a character systemd cannot represent"
            )));
        }
        let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
        out.push_str(k);
        out.push_str("=\"");
        out.push_str(&escaped);
        out.push_str("\"\n");
    }
    Ok(out)
}

/// Write the `EnvironmentFile` for an app with mode 0600.
///
/// The buffer is zeroized after the write; the file is created via
/// `temp + rename` inside the credentials directory so a crash never
/// leaves a partially written credential file.
pub async fn write_env_file(app_name: &str, env: &[(String, String)]) -> Result<PathBuf, AppError> {
    use zeroize::Zeroize;

    let dir = creds_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::upstream(format!("create creds dir {}: {e}", dir.display())))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| AppError::upstream(format!("chmod creds dir: {e}")))?;
    }

    let path = env_file_path(app_name);
    let tmp = dir.join(format!(".{}.env.tmp", unit_name(app_name)));
    let mut content = render_env_file(env)?;

    let write_result = async {
        tokio::fs::write(&tmp, content.as_bytes())
            .await
            .map_err(|e| AppError::upstream(format!("write env file: {e}")))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .await
                .map_err(|e| AppError::upstream(format!("chmod env file: {e}")))?;
        }

        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(|e| AppError::upstream(format!("rename env file: {e}")))
    }
    .await;

    content.zeroize();

    if write_result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    write_result?;

    debug!(app = app_name, path = %path.display(), "credential file written");
    Ok(path)
}

/// Remove an app's credential file. Missing files are not an error.
pub async fn remove_env_file(app_name: &str) -> Result<(), AppError> {
    let path = env_file_path(app_name);
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(AppError::upstream(format!(
            "remove env file {}: {e}",
            path.display()
        ))),
    }
}

// ---------------------------------------------------------------------------
// Systemd unit template
// ---------------------------------------------------------------------------

/// Render a systemd unit file for a native app.
///
/// Credentials are never embedded here; the unit only references the
/// 0600 `EnvironmentFile` handled by [`write_env_file`].
pub fn render_unit(
    app_name: &str,
    exec_start: &str,
    user: &str,
    env_file: Option<&Path>,
    isolation: Option<&sovereign_core::domain::AppRuntimeConfig>,
) -> String {
    let env_section = match env_file {
        Some(path) => format!("\nEnvironmentFile={}", path.display()),
        None => String::new(),
    };

    let mut limits = Vec::new();
    let mut rw_paths = vec![format!("/opt/sovereign/apps/{app_name}/data")];
    let mut private_network = false;

    if let Some(iso) = isolation {
        if let Some(ref mem) = iso.memory_max {
            limits.push(format!("MemoryMax={}", mem.as_bytes()));
            limits.push("MemorySwapMax=0".to_string());
        }
        if let Some(ref cpu) = iso.cpu_quota {
            limits.push(format!("CPUQuota={}%", cpu.as_percent()));
        }
        if let Some(pids) = iso.pids_max {
            limits.push(format!("TasksMax={pids}"));
        }
        if iso.network.is_isolated() {
            private_network = true;
        }
        for mount in &iso.mounts {
            if !mount.read_only && !rw_paths.contains(&mount.source) {
                rw_paths.push(mount.source.clone());
            }
        }
    }

    let limits_section = if limits.is_empty() {
        String::new()
    } else {
        format!("\n# Resource Limits\n{}", limits.join("\n"))
    };

    let net_section = if private_network {
        "\n# Network Isolation\nPrivateNetwork=yes"
    } else {
        ""
    };

    let rw_paths_str = rw_paths.join(" ");

    format!(
        r#"[Unit]
Description=Sovereign Native App: {app_name}
After=network.target
Wants=network.target

[Service]
Type=simple
User={user}
ExecStart={exec_start}
Restart=on-failure
RestartSec=5
TimeoutStopSec=30{env_section}

# Hardening
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths={rw_paths_str}
CapabilityBoundingSet=
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes{net_section}{limits_section}

[Install]
WantedBy=multi-user.target
"#,
        app_name = app_name,
        user = user,
        exec_start = exec_start,
    )
}

// ---------------------------------------------------------------------------
// Systemd unit lifecycle (via systemctl)
// ---------------------------------------------------------------------------

/// Unit name for a sovereign native app.
pub fn unit_name(app_name: &str) -> String {
    format!("sovereign-{app_name}")
}

/// Install (write + enable + start) a native app's systemd unit.
#[instrument(skip_all, fields(app_name))]
pub async fn install_native_unit(
    app_name: &str,
    exec_start: &str,
    port: u16,
    user: &str,
    env: &[(String, String)],
    isolation: Option<&sovereign_core::domain::AppRuntimeConfig>,
) -> Result<(), AppError> {
    let unit = unit_name(app_name);
    let unit_path = format!("/etc/systemd/system/{unit}.service");

    // Secrets go to a 0600 root-owned EnvironmentFile, never the unit.
    let env_file = if env.is_empty() {
        remove_env_file(app_name).await?;
        None
    } else {
        Some(write_env_file(app_name, env).await?)
    };
    let unit_content = render_unit(app_name, exec_start, user, env_file.as_deref(), isolation);

    // Write the unit file
    if let Err(e) = tokio::fs::write(&unit_path, &unit_content).await {
        let _ = remove_env_file(app_name).await;
        return Err(AppError::upstream(format!("write unit file: {e}")));
    }

    // systemctl daemon-reload
    let output = tokio::process::Command::new("systemctl")
        .args(["daemon-reload"])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl daemon-reload: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::upstream(format!(
            "systemctl daemon-reload failed: {stderr}"
        )));
    }

    // systemctl enable --now
    crate::systemd::enable_now(&unit).await?;

    debug!(unit = %unit, port, "native unit installed and started");
    Ok(())
}

/// Stop and remove a native app's systemd unit.
#[instrument(skip_all, fields(app_name))]
pub async fn remove_native_unit(app_name: &str) -> Result<(), AppError> {
    let unit = unit_name(app_name);
    let unit_path = format!("/etc/systemd/system/{unit}.service");

    // Stop and disable
    let _ = crate::systemd::disable_stop(&unit).await;

    // Remove unit file
    let _ = tokio::fs::remove_file(&unit_path).await;

    // Credentials are not part of the unit file; delete them with it.
    let _ = remove_env_file(app_name).await;

    // daemon-reload
    let _ = tokio::process::Command::new("systemctl")
        .args(["daemon-reload"])
        .output()
        .await;

    debug!(unit = %unit, "native unit removed");
    Ok(())
}

/// Restart a native app's systemd unit.
#[instrument(skip_all, fields(app_name))]
pub async fn restart_native_unit(app_name: &str) -> Result<(), AppError> {
    let unit = unit_name(app_name);
    crate::systemd::restart(&unit).await
}

/// Check if a native app's systemd unit is active.
pub async fn is_native_active(app_name: &str) -> Result<bool, AppError> {
    let unit = unit_name(app_name);
    let state = crate::systemd::unit_state(&unit).await?;
    Ok(state == "active")
}
/// Describe what systemd observes about a native app's unit.
pub async fn describe_native_unit(app_name: &str) -> Result<sovereign_core::ports::ServiceState, AppError> {
    let unit = unit_name(app_name);
    let props = crate::systemd::show_properties(
        &unit,
        &["ActiveState", "ExecMainStartTimestamp", "NRestarts"],
    )
    .await?;

    let running = props.get("ActiveState").map(|s| s == "active").unwrap_or(false);
    let started_at = props
        .get("ExecMainStartTimestamp")
        .and_then(|ts| crate::systemd::parse_systemctl_timestamp(ts));
    let restart_count = props
        .get("NRestarts")
        .and_then(|r| r.parse::<u32>().ok())
        .unwrap_or(0);

    Ok(sovereign_core::ports::ServiceState {
        running,
        started_at,
        restart_count,
        health_path: None,
    })
}

// ---------------------------------------------------------------------------
// Binary extraction
// ---------------------------------------------------------------------------

/// Extract a binary from a .sov archive to the app's bin directory.
///
/// The archive is expected to have a `binary` entry at the path specified
/// by `binary_path` in the manifest. The binary is placed in the app's
/// `bin/` directory and made executable.
#[instrument(skip_all, fields(app_name, archive_path))]
pub async fn extract_binary(
    app_name: &str,
    archive_path: &Path,
    binary_path: &str,
) -> Result<PathBuf, AppError> {
    use sovereign_pack::extract;

    let bin_dir = app_bin_dir(app_name);
    let target = bin_dir.join(
        Path::new(binary_path)
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("app")),
    );

    // Read the archive into memory
    let archive_data = tokio::fs::read(archive_path)
        .await
        .map_err(|e| AppError::upstream(format!("read archive: {e}")))?;

    // Extract to a temp dir
    let tmp_dir = tempfile::tempdir().map_err(|e| AppError::upstream(format!("tempdir: {e}")))?;

    extract(&archive_data, tmp_dir.path())
        .map_err(|e| AppError::upstream(format!("extract archive: {e}")))?;

    // Find and copy the binary
    let src_binary = tmp_dir.path().join(binary_path);
    if !src_binary.exists() {
        return Err(AppError::validation(format!(
            "binary `{binary_path}` not found in archive"
        )));
    }

    tokio::fs::copy(&src_binary, &target)
        .await
        .map_err(|e| AppError::upstream(format!("copy binary: {e}")))?;

    // Make executable (Unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        tokio::fs::set_permissions(&target, perms)
            .await
            .map_err(|e| AppError::upstream(format!("chmod: {e}")))?;
    }

    debug!(app = app_name, target = %target.display(), "binary extracted");
    Ok(target)
}

/// Swap current and previous binaries for rollback.
#[instrument(skip_all, fields(app_name))]
pub async fn swap_binaries(app_name: &str) -> Result<(), AppError> {
    let bin = app_bin_dir(app_name);
    let bin_prev = app_bin_prev_dir(app_name);

    if !bin.exists() {
        return Err(AppError::validation("no current binary to rollback"));
    }

    // Move current to prev
    if bin_prev.exists() {
        tokio::fs::remove_dir_all(&bin_prev)
            .await
            .map_err(|e| AppError::upstream(format!("remove bin.prev: {e}")))?;
    }
    tokio::fs::rename(&bin, &bin_prev)
        .await
        .map_err(|e| AppError::upstream(format!("rename bin -> bin.prev: {e}")))?;

    // Move prev's content back to bin (for the "swap" semantics)
    // Actually: we want the OLD binary in bin.prev and the NEW in bin.
    // For rollback: we swap so bin.prev becomes bin.
    // The caller should have placed the new binary in bin.prev before calling.
    // For simplicity in V0: just rename bin.prev -> bin if bin.prev exists.

    // Actually, the rollback flow is:
    // 1. New deploy: extract to bin/, old bin is in bin.prev/
    // 2. Rollback: move bin.prev/ back to bin/
    // So swap_binaries just moves bin.prev -> bin
    if bin_prev.exists() {
        tokio::fs::rename(&bin_prev, &bin)
            .await
            .map_err(|e| AppError::upstream(format!("rename bin.prev -> bin: {e}")))?;
    }

    debug!(app = app_name, "binaries swapped for rollback");
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_unit_has_key_fields() {
        let env_file = Path::new("/var/lib/sovereign/creds/sovereign-myapp.env");
        let unit = render_unit(
            "myapp",
            "/opt/sovereign/apps/myapp/bin/myapp --port {port}",
            "sovereign-myapp",
            Some(env_file),
            None,
        );
        assert!(unit.contains("Description=Sovereign Native App: myapp"));
        assert!(unit.contains("User=sovereign-myapp"));
        assert!(unit.contains("ExecStart=/opt/sovereign/apps/myapp/bin/myapp --port {port}"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("ProtectSystem=strict"));
        assert!(unit.contains("EnvironmentFile=/var/lib/sovereign/creds/sovereign-myapp.env"));
        assert!(unit.contains("WantedBy=multi-user.target"));
    }

    #[test]
    fn render_unit_no_env() {
        let unit = render_unit("app", "/usr/bin/app", "app", None, None);
        assert!(!unit.contains("Environment="));
        assert!(!unit.contains("EnvironmentFile="));
    }

    #[test]
    fn render_unit_renders_isolation_directives() {
        let cfg = sovereign_core::domain::AppRuntimeConfig {
            memory_max: Some(sovereign_core::domain::ByteSize::from_bytes(67108864).unwrap()),
            cpu_quota: Some(sovereign_core::domain::CpuQuota::from_cores(1.5).unwrap()),
            pids_max: Some(200),
            network: sovereign_core::domain::NetworkPolicy::Isolated,
            mounts: vec![sovereign_core::domain::MountSpec::new("data/uploads", "/data/uploads", false)],
            ..Default::default()
        };

        let unit = render_unit("myapp", "/usr/bin/myapp", "myapp", None, Some(&cfg));
        assert!(unit.contains("MemoryMax=67108864"));
        assert!(unit.contains("MemorySwapMax=0"));
        assert!(unit.contains("CPUQuota=150%"));
        assert!(unit.contains("TasksMax=200"));
        assert!(unit.contains("PrivateNetwork=yes"));
        assert!(unit.contains("ReadWritePaths=/opt/sovereign/apps/myapp/data data/uploads"));
    }

    #[test]
    fn render_env_file_quotes_and_escapes() {
        let body = render_env_file(&[
            ("RUST_LOG".to_string(), "info".to_string()),
            ("GREETING".to_string(), "say \"hi\" \\o/".to_string()),
        ])
        .expect("valid env");
        assert_eq!(
            body,
            "RUST_LOG=\"info\"\nGREETING=\"say \\\"hi\\\" \\\\o/\"\n"
        );
    }

    #[test]
    fn render_env_file_rejects_bad_names_and_newlines() {
        assert!(render_env_file(&[("1BAD".to_string(), "x".to_string())]).is_err());
        assert!(render_env_file(&[("OK".to_string(), "a\nb".to_string())]).is_err());
    }

    #[test]
    fn unit_name_format() {
        assert_eq!(unit_name("myapp"), "sovereign-myapp");
        assert_eq!(unit_name("api-v2"), "sovereign-api-v2");
    }

    #[test]
    fn app_dir_paths() {
        // Hold the shared env lock: this test asserts the DEFAULT
        // base dir, so it must not race a sibling test that sets
        // SOVEREIGN_APP_BASE_DIR.
        let _guard = crate::test_support::env_lock();
        assert_eq!(app_dir("myapp"), PathBuf::from("/opt/sovereign/apps/myapp"));
        assert_eq!(
            app_bin_dir("myapp"),
            PathBuf::from("/opt/sovereign/apps/myapp/bin")
        );
        assert_eq!(
            app_bin_prev_dir("myapp"),
            PathBuf::from("/opt/sovereign/apps/myapp/bin.prev")
        );
        assert_eq!(
            app_config_dir("myapp"),
            PathBuf::from("/opt/sovereign/apps/myapp/config")
        );
        assert_eq!(
            app_data_dir("myapp"),
            PathBuf::from("/opt/sovereign/apps/myapp/data")
        );
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn port_range_constants() {
        assert!(PORT_RANGE_MIN < PORT_RANGE_MAX);
        assert_eq!(PORT_RANGE_MIN, 49152);
        assert_eq!(PORT_RANGE_MAX, 65535);
    }

    // Regression for audit item 1.8: the env-override-aware
    // helpers port_lock_file() and app_base_dir() must actually
    // consult the env var. Before the fix, the deploy/rollback
    // paths used PathBuf::from(PORT_LOCK_FILE) directly, which
    // ignored SOVEREIGN_PORT_LOCK_FILE / SOVEREIGN_APP_BASE_DIR.
    #[test]
    fn port_lock_file_respects_env_override() {
        // Hold the shared env lock for the whole save/set/assert/
        // restore cycle so sibling tests cannot observe the
        // override (or lose their own value) mid-test.
        let _guard = crate::test_support::env_lock();
        // Save the prior value so we can restore at the end and
        // not pollute the env for sibling tests.
        let saved = std::env::var_os("SOVEREIGN_PORT_LOCK_FILE");
        unsafe {
            std::env::set_var("SOVEREIGN_PORT_LOCK_FILE", "/tmp/custom-ports.lock");
        }
        assert_eq!(
            port_lock_file(),
            std::path::PathBuf::from("/tmp/custom-ports.lock")
        );
        unsafe {
            match saved {
                Some(v) => std::env::set_var("SOVEREIGN_PORT_LOCK_FILE", v),
                None => std::env::remove_var("SOVEREIGN_PORT_LOCK_FILE"),
            }
        }
    }

    #[test]
    fn app_base_dir_respects_env_override() {
        // Hold the shared env lock for the whole save/set/assert/
        // restore cycle so sibling tests cannot observe the
        // override (or lose their own value) mid-test.
        let _guard = crate::test_support::env_lock();
        let saved = std::env::var_os("SOVEREIGN_APP_BASE_DIR");
        unsafe {
            std::env::set_var("SOVEREIGN_APP_BASE_DIR", "/srv/custom/apps");
        }
        assert_eq!(app_base_dir(), std::path::PathBuf::from("/srv/custom/apps"));
        // app_dir / app_bin_dir / etc. all derive from
        // app_base_dir(), so they should pick up the override too.
        assert_eq!(
            app_dir("myapp"),
            std::path::PathBuf::from("/srv/custom/apps/myapp")
        );
        assert_eq!(
            app_bin_dir("myapp"),
            std::path::PathBuf::from("/srv/custom/apps/myapp/bin")
        );
        unsafe {
            match saved {
                Some(v) => std::env::set_var("SOVEREIGN_APP_BASE_DIR", v),
                None => std::env::remove_var("SOVEREIGN_APP_BASE_DIR"),
            }
        }
    }
}
