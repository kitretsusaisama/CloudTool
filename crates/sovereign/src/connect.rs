// Shared connect helpers. Extracted from commands_deploy.rs and
// commands_rollback.rs so the daemon, deploy, rollback, and any
// future long-running process share the same wiring.

use std::sync::Arc;

use sovereign_backup::FileBackupSink;
use sovereign_core::domain::{ProxyEngine, Server, ServerRole};
use sovereign_core::ports::{BackupSink, ProxyPort, SecretsPort, StoragePort};
use sovereign_proxy_caddy::CaddyProxy;
use sovereign_proxy_nginx::NginxProxy;
use sovereign_secrets_age::AgeSecrets;
use sovereign_storage_sqlite::SqliteState;

use std::str::FromStr;

/// Default data-dir path. Linux: `~/.local/share/sovereign/`,
/// macOS: `~/Library/Application Support/sovereign/`,
/// Windows: `%APPDATA%\sovereign\`.
///
/// The `SOVEREIGN_DATA_DIR` env var overrides the platform default;
/// the hardcoded path is preserved for V0 back-compat. Operators on
/// read-only filesystems, air-gapped networks, or container installs
/// can point the binary at a writable mount without rebuilding.
pub fn default_data_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("SOVEREIGN_DATA_DIR") {
        return std::path::PathBuf::from(dir);
    }
    if let Some(dir) = dirs_data() {
        dir.join("sovereign")
    } else {
        std::path::PathBuf::from(".")
    }
}

/// Default SQLite database path (`<data_dir>/sovereign.db`).
pub fn default_db_path() -> std::path::PathBuf {
    default_data_dir().join("sovereign.db")
}

/// Default backup directory (next to the DB).
pub fn default_backup_dir() -> std::path::PathBuf {
    default_data_dir().join("backups")
}

/// Open or create the SQLite storage. Returns `None` on failure so
/// callers can surface a clean error.
#[allow(dead_code)]
pub async fn connect_storage() -> Option<Arc<dyn StoragePort>> {
    let db_path = default_db_path();
    match SqliteState::open(&db_path).await {
        Ok(s) => Some(Arc::new(s) as Arc<dyn StoragePort>),
        Err(e) => {
            tracing::error!(path = %db_path.display(), error = %e, "cannot open storage");
            None
        }
    }
}

/// Which engine this box's route mutations drive. A server runs
/// exactly ONE public ingress engine (V0.6 hosting blueprint §2), so
/// the chosen adapter is a per-server decision, never a per-command
/// accident. Returns `None` when the selected engine is not
/// reachable — callers already handle "no proxy" as the loopback
/// placeholder path.
pub async fn selected_proxy_engine(storage: &Arc<dyn StoragePort>) -> ProxyEngine {
    let configured = crate::config::DaemonConfig::load(None)
        .ok()
        .and_then(|c| c.proxy_engine);
    let servers = storage.list_servers().await.unwrap_or_default();
    choose_engine(configured.as_deref(), &servers)
}

pub async fn connect_proxy(storage: &Arc<dyn StoragePort>) -> Option<Arc<dyn ProxyPort>> {
    match selected_proxy_engine(storage).await {
        ProxyEngine::Caddy => match CaddyProxy::connect_from_env().await {
            Ok(p) => {
                tracing::info!("caddy admin API reachable; routes will be wired");
                Some(Arc::new(p) as Arc<dyn ProxyPort>)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "caddy admin API not reachable; deploy URL will be the loopback placeholder."
                );
                None
            }
        },
        ProxyEngine::Nginx => match NginxProxy::connect().await {
            Ok(p) => {
                tracing::info!("nginx adapter ready; routes will be wired");
                Some(Arc::new(p) as Arc<dyn ProxyPort>)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "nginx not usable on this server; routes will not be wired."
                );
                None
            }
        },
    }
}

/// Engine selection precedence:
///   1. operator's explicit `proxy_engine` config / `SOVEREIGN_PROXY_ENGINE`
///   2. the audited hosting mode on the single control-plane row
///   3. Caddy — the status quo for every install that has not migrated
///
/// An unparseable explicit value warns and falls through: a typo'd
/// env var must not take routing down, and must not silently switch
/// engines either.
fn choose_engine(configured: Option<&str>, servers: &[Server]) -> ProxyEngine {
    if let Some(raw) = configured {
        match ProxyEngine::from_str(raw) {
            Ok(engine) => return engine,
            Err(e) => tracing::warn!(
                value = raw,
                error = %e,
                "ignoring invalid proxy_engine selection; falling back to the server hosting mode"
            ),
        }
    }
    let mut control_planes = servers.iter().filter(|s| s.role == ServerRole::ControlPlane);
    match (control_planes.next(), control_planes.next()) {
        (Some(server), None) => server.proxy_engine,
        // Zero or several control-plane rows: the V0 single-box
        // assumption does not hold, so no row may implicitly pick the
        // engine for this command.
        _ => ProxyEngine::Caddy,
    }
}

/// Where the master key lives: `SOVEREIGN_MASTER_KEY_PATH` when set,
/// else the platform default shared with `sovereign login`.
///
/// This used to call `AgeSecrets::with_default_path`, whose fallback
/// is the hardcoded Linux path `/var/lib/sovereign/master.key`. On
/// Windows/macOS `login` writes the key to the per-user data dir, so
/// every consumer probed a path where no key could ever exist —
/// secrets were silently unusable off Linux.
pub(crate) fn master_key_path() -> std::path::PathBuf {
    std::env::var_os("SOVEREIGN_MASTER_KEY_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(crate::commands_login::default_master_key_path)
}

/// Open the age master key for secret decryption/encryption.
/// Returns `None` if the passphrase is missing or the key is not
/// provisioned — the caller opts out of env injection silently.
pub async fn connect_secrets() -> Option<Arc<dyn SecretsPort>> {
    let passphrase = match crate::commands_login::read_passphrase_or_prompt() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "no passphrase available; secrets will NOT be injected. Set SOVEREIGN_PASSPHRASE or run `sovereign login` first."
            );
            return None;
        }
    };
    let secrets = AgeSecrets::new(master_key_path(), passphrase);
    // Use try_load_existing (not encrypt(b"")) so this is a
    // non-side-effecting probe. The old `encrypt(b"")` path would
    // auto-generate a master key on first call, silently creating
    // a master.key file in the data dir even when the operator
    // never ran `sovereign login`. (See audit item 1.5.)
    match secrets.try_load_existing().await {
        Ok(Some(_)) => Some(Arc::new(secrets) as Arc<dyn SecretsPort>),
        Ok(None) => {
            tracing::warn!(
                "master key not provisioned; secrets will NOT be injected into the container. Run `sovereign login` first."
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "master key not available; secrets will NOT be injected into the container."
            );
            None
        }
    }
}

/// Connect to the Sovereign-native runtime broker without falling back to Docker.
///
/// This is an explicit health/metadata connection for P02–P05. It does not
/// expose workload execution yet; the broker intentionally has no launch RPC
/// until P06 implements the process lifecycle and its recovery journal.
pub async fn connect_native_runtime_broker() -> Result<sovereign_runtime_client::RuntimeBrokerClient, sovereign_core::error::AppError> {
    use sovereign_runtime_api::{RequestBody, ResponseOutcome};
    let client = sovereign_runtime_client::RuntimeBrokerClient::new();
    let response = client
        .request(RequestBody::GetBrokerInfo)
        .await
        .map_err(|e| sovereign_core::error::AppError::upstream(format!("Sovereign runtime broker unavailable: {e}")))?;
    match response.outcome {
        ResponseOutcome::Success { body: sovereign_runtime_api::ResponseBody::BrokerInfo(info) } => {
            tracing::info!(version = %info.version, protocol_major = info.protocol.major, protocol_minor = info.protocol.minor, "Sovereign native runtime broker connected");
            Ok(client)
        }
        _ => Err(sovereign_core::error::AppError::upstream("Sovereign runtime broker returned an unexpected handshake response")),
    }
}

/// Connect to the detected container runtime (Docker or Podman) using the probe hierarchy.
/// Returns Ok(Arc<dyn RuntimePort>) on success, or an AppError on failure.
pub async fn connect_runtime() -> Result<Arc<dyn sovereign_core::ports::RuntimePort>, sovereign_core::error::AppError> {
    let endpoint = sovereign_core::ports::RuntimeEndpoint::from_env();
    let is_podman = endpoint.is_podman();
    let engine_name = if is_podman { "podman" } else { "docker" };
    match sovereign_runtime_docker::DockerRuntime::connect(endpoint.clone()).await {
        Ok(rt) => {
            let ver = match rt.inner_handle().version().await {
                Ok(v) => v.version.unwrap_or_else(|| "unknown".to_string()),
                Err(_) => "unknown".to_string(),
            };
            tracing::info!(
                engine = engine_name,
                version = %ver,
                endpoint = ?endpoint,
                "container runtime connected"
            );
            Ok(Arc::new(rt))
        }
        Err(e) => {
            tracing::warn!(
                engine = engine_name,
                endpoint = ?endpoint,
                error = %e,
                "container engine is not reachable"
            );
            Err(e)
        }
    }
}

/// Create the filesystem backup sink. Always succeeds — a missing
/// directory becomes a runtime error on the first `backup create`.
pub fn connect_backup() -> Option<Arc<dyn BackupSink>> {
    let dir = default_backup_dir();
    Some(Arc::new(FileBackupSink::new(dir)))
}

// --- platform helpers -------------------------------------------------------

#[cfg(unix)]
fn dirs_data() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| {
                let mut p = std::path::PathBuf::from(h);
                p.push(".local/share");
                p
            })
        })
}

#[cfg(windows)]
fn dirs_data() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(std::path::PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: `connect_secrets()` must NOT create a master.key file
    /// in an empty data dir. (See audit item 1.5.)
    #[tokio::test]
    async fn connect_secrets_is_noop_on_empty_data_dir() {
        // Hold the shared env lock: this test mutates
        // SOVEREIGN_MASTER_KEY_PATH and SOVEREIGN_PASSPHRASE, and
        // other tests (e.g. the login-migrate smoke test) read the
        // passphrase env var. Without this lock the test races them
        // and produces flaky failures under `cargo test --workspace`.
        let _env = crate::test_support::env_lock().await;
        // Point the age secret adapter at a temp dir that has no key file.
        let dir = tempfile::tempdir().expect("tempdir");
        let prev = std::env::var_os("SOVEREIGN_MASTER_KEY_PATH");
        std::env::set_var("SOVEREIGN_MASTER_KEY_PATH", dir.path().join("master.key"));
        // Clear the passphrase env so the probe returns None without
        // auto-generating anything.
        let prev_pp = std::env::var_os("SOVEREIGN_PASSPHRASE");
        std::env::remove_var("SOVEREIGN_PASSPHRASE");
        let result = super::connect_secrets().await;
        // Restore the env *before* any assertion so a failure does
        // not leak state into other tests.
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_MASTER_KEY_PATH", v),
            None => std::env::remove_var("SOVEREIGN_MASTER_KEY_PATH"),
        }
        match prev_pp {
            Some(v) => std::env::set_var("SOVEREIGN_PASSPHRASE", v),
            None => std::env::remove_var("SOVEREIGN_PASSPHRASE"),
        }
        // Probe should be None and no key file should have been created.
        assert!(
            result.is_none(),
            "connect_secrets must return None when no key file exists"
        );
        let target = dir.path().join("master.key");
        assert!(
            !target.exists(),
            "connect_secrets must NOT auto-create a master key file in the data dir"
        );
    }

    /// Regression: without an override, the master key path used by
    /// every consumer must be the SAME platform-aware path
    /// `sovereign login` writes to. It previously fell back to the
    /// secrets crate's hardcoded Linux path, so on Windows/macOS
    /// `login` wrote a key no other command could find and secrets
    /// were silently unusable.
    #[test]
    fn master_key_path_matches_login_default() {
        let _env = crate::test_support::env_lock_sync();
        std::env::remove_var("SOVEREIGN_MASTER_KEY_PATH");
        assert_eq!(
            super::master_key_path(),
            crate::commands_login::default_master_key_path(),
            "consumers and login must agree on the default master key path"
        );
    }

    /// The documented env override must still win.
    #[test]
    fn master_key_path_env_override_wins() {
        let _env = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_MASTER_KEY_PATH");
        std::env::set_var("SOVEREIGN_MASTER_KEY_PATH", "/tmp/custom-master.key");
        let got = super::master_key_path();
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_MASTER_KEY_PATH", v),
            None => std::env::remove_var("SOVEREIGN_MASTER_KEY_PATH"),
        }
        assert_eq!(got, std::path::PathBuf::from("/tmp/custom-master.key"));
    }

    fn server(role: ServerRole, engine: ProxyEngine) -> sovereign_core::domain::Server {
        use sovereign_core::domain::{ServerId, Timestamp};
        sovereign_core::domain::Server {
            id: ServerId::generate(),
            hostname: "box-01".into(),
            role,
            api_url: "https://box-01:8443".into(),
            status: sovereign_core::domain::ServerStatus::Healthy,
            last_seen: Timestamp::now(),
            cpu_cores: None,
            mem_mb: None,
            disk_gb: None,
            joined_at: Timestamp::now(),
            cloud_provider: None,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
            last_heartbeat_at: None,
            agent_version: None,
            proxy_engine: engine,
            tls_mode: sovereign_core::domain::TlsMode::default_for(engine),
            protocol_version: 1,
        }
    }

    #[test]
    fn no_selection_and_no_rows_keeps_caddy() {
        assert_eq!(choose_engine(None, &[]), ProxyEngine::Caddy);
    }

    #[test]
    fn single_control_plane_row_drives_the_engine() {
        let rows = [server(ServerRole::ControlPlane, ProxyEngine::Nginx)];
        assert_eq!(choose_engine(None, &rows), ProxyEngine::Nginx);
    }

    #[test]
    fn explicit_config_beats_the_row() {
        let rows = [server(ServerRole::ControlPlane, ProxyEngine::Caddy)];
        assert_eq!(
            choose_engine(Some("nginx"), &rows),
            ProxyEngine::Nginx,
            "the operator's explicit selection must win"
        );
    }

    #[test]
    fn invalid_explicit_value_falls_through_to_the_row() {
        let rows = [server(ServerRole::ControlPlane, ProxyEngine::Nginx)];
        // A typo'd env must not silently flip a migrated box back to
        // Caddy either — the row's audited selection still applies.
        assert_eq!(choose_engine(Some("tanginx"), &rows), ProxyEngine::Nginx);
        assert_eq!(choose_engine(Some("traefik"), &[]), ProxyEngine::Caddy);
    }

    #[test]
    fn ambiguous_fleet_never_switches_engines_implicitly() {
        let two_cps = [
            server(ServerRole::ControlPlane, ProxyEngine::Nginx),
            server(ServerRole::ControlPlane, ProxyEngine::Caddy),
        ];
        assert_eq!(choose_engine(None, &two_cps), ProxyEngine::Caddy);
        // Agents are not ingress owners; only control-plane rows count.
        let agents = [server(ServerRole::Agent, ProxyEngine::Nginx)];
        assert_eq!(choose_engine(None, &agents), ProxyEngine::Caddy);
    }
}
