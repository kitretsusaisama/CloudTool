//! Nginx reverse-proxy adapter (V0.6 hosting blueprint §3).
//!
//! Implements [`ProxyPort`](sovereign_core::ports::ProxyPort) by
//! rendering a deterministic, typed nginx config, validating it
//! (`nginx -t`), atomically publishing the candidate, and performing a
//! graceful reload. No tenant-supplied directives; the whole config
//! is a deterministic function of the typed route model.
//!
//! Safety guarantees:
//!   * **Never** interpolates arbitrary strings into config — hosts
//!     pass `normalize_host` (strict allowlist) or the route is
//!     rejected at the render boundary.
//!   * `nginx -t` runs against the candidate before *any* filesystem
//!     mutation. If the test fails, the live config is untouched.
//!   * Candidate is written to a temp file, then `rename`d over the
//!     live file (atomic on POSIX). No half-written configs.
//!   * Reload is `nginx -s reload` (start new workers with new config,
//!     old workers drain in-flight requests). If reload fails after the
//!     atomic publish, the exact previous file is restored and reloaded;
//!     a failed restore is surfaced as an ambiguous operational error.
//!   * All route mutations share a kernel `flock`, durable provenance
//!     digest and monotonic generation fence. Bootstrap `add_route` /
//!     `remove_route` stop once the reconciler owns the file.
//!   * All operations are idempotent at the route-set level: re-applying
//!     the same `DesiredRoute` set produces the same file, same hash,
//!     and a successful but no-op reload.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use async_trait::async_trait;
use metrics::{counter, histogram};
use tokio::process::Command;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{error, info};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

mod render;
pub use render::{normalize_host, render_conf, content_sha256};
use render::{
    render_active_generation_probe, render_conf_with_remote_routes, render_remote_route_conf,
    NginxRemoteRouteManifest, NginxRemoteRouteRecord, ACTIVE_GENERATION_PROBE_MARKER,
    ACTIVE_GENERATION_PROBE_PORT, MAX_NGINX_MANAGED_CONFIG_BYTES,
    MAX_REMOTE_MANIFEST_BASE64_BYTES, MAX_REMOTE_MANIFEST_BYTES, MAX_REMOTE_ROUTE_RECORDS,
    REMOTE_GENERATION_PROBE_PORT, REMOTE_MANIFEST_CONT_HEADER, REMOTE_MANIFEST_HEADER,
};
use crate::render::parse_routes;

use sovereign_core::{
    error::AppError,
    ports::{
        ensure_upstream_port_allowed, DesiredRoute, ProxyPort, RemoteRouteCandidate,
        RemoteProxyCandidatePreflight, RemoteProxyCandidatePreflightPort,
        RemoteProxyEngineObservation, RemoteProxyEnginePort, RemoteProxyEngineSnapshot,
        RemoteProxyPreflightMethod, RemoteProxyTransaction, RemoteRouteConfigFormat,
        RemoteRouteRequest, RemoteUpstream,
    },
};
use sovereign_core::domain::{ProxyEngine, ProxySnapshot, RouteObservation};

/// The filesystem layout. The live config lives at
/// `/etc/nginx/sovereign/vhosts.conf`; candidates are staged in the
/// same directory and atomically renamed over it.
const NGINX_CONF_DIR: &str = "/etc/nginx/sovereign";
const LIVE_VHOSTS: &str = "vhosts.conf";
const MUTATION_LOCK: &str = ".vhosts.lock";
/// Root directory for host-scoped mTLS material consumed by Nginx.
pub const DEFAULT_REMOTE_IDENTITY_ROOT: &str = "/etc/sovereign/proxy/identities";
#[allow(dead_code)]
const INCLUDE_LINE: &str = "include /etc/nginx/sovereign/vhosts.conf;";

/// How long to wait for a graceful reload (nginx default ~10s, we
/// tolerate a bit more).
#[allow(dead_code)]
const RELOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// The Nginx adapter. Cheap to clone; canonical instance lives in the
/// composition root.
#[derive(Debug, Clone)]
pub struct NginxProxy {
    /// The nginx config directory (test-overridable).
    pub conf_dir: PathBuf,
    /// The path to the nginx binary.
    pub nginx_binary: String,
    /// Production uses a loopback-only endpoint served by the loaded Nginx
    /// worker generation. Tests may omit it when using a fake executable.
    active_probe_addr: Option<SocketAddr>,
    /// Loopback-only endpoint served by loaded Nginx workers for per-host
    /// remote route generation/presence readback.
    remote_probe_addr: Option<SocketAddr>,
    /// Canonical, root-owned executable expected to own the active probe
    /// listener. Production resolves this once at connect time.
    expected_executable: Option<PathBuf>,
    /// Host-scoped mTLS material provisioned by the fleet identity workflow.
    identity_root: PathBuf,
}

/// Cross-process ownership lock for the complete Nginx candidate transaction.
/// The descriptor is deliberately retained for the entire critical section;
/// the kernel releases it automatically if the process exits or crashes.
struct ProxyMutationLock {
    #[cfg(unix)]
    _file: std::fs::File,
}

impl ProxyMutationLock {
    #[cfg(unix)]
    fn acquire(conf_dir: &Path) -> Result<Self, AppError> {
        Self::acquire_with(conf_dir, nix::fcntl::FlockArg::LockExclusiveNonblock)
    }

    #[cfg(unix)]
    fn acquire_shared(conf_dir: &Path) -> Result<Self, AppError> {
        Self::acquire_with(conf_dir, nix::fcntl::FlockArg::LockSharedNonblock)
    }

    #[cfg(unix)]
    fn acquire_with(conf_dir: &Path, lock_mode: nix::fcntl::FlockArg) -> Result<Self, AppError> {
        let directory = std::fs::symlink_metadata(conf_dir)
            .map_err(|error| AppError::upstream(format!("inspect Nginx config directory {conf_dir:?}: {error}")))?;
        if directory.file_type().is_symlink()
            || !directory.is_dir()
            || directory.mode() & 0o022 != 0
            || directory.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(AppError::unsupported(
                "Nginx config directory must be a non-symlink directory owned by the current service user and not group/world writable",
            ));
        }

        let path = conf_dir.join(MUTATION_LOCK);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|error| AppError::upstream(format!("open Nginx mutation lock {path:?}: {error}")))?;
        let metadata = file.metadata()
            .map_err(|error| AppError::upstream(format!("inspect Nginx mutation lock {path:?}: {error}")))?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.permissions().mode() & 0o7777 != 0o600
        {
            return Err(AppError::unsupported(
                "Nginx mutation lock must be an owner-owned private regular 0600 file with one link",
            ));
        }
        nix::fcntl::flock(file.as_raw_fd(), lock_mode)
            .map_err(|_| AppError::Conflict("Nginx proxy configuration lock", 0))?;
        Ok(Self { _file: file })
    }

    #[cfg(not(unix))]
    fn acquire(_conf_dir: &Path) -> Result<Self, AppError> {
        Err(AppError::unsupported(
            "Nginx route mutation requires a supported Unix flock implementation",
        ))
    }

    #[cfg(not(unix))]
    fn acquire_shared(_conf_dir: &Path) -> Result<Self, AppError> {
        Err(AppError::unsupported(
            "Nginx route inspection requires a supported Unix flock implementation",
        ))
    }
}

#[derive(Debug, Clone)]
struct LiveNginxConfig {
    body: String,
    generation: u64,
    content_sha256: String,
    routes: Vec<DesiredRoute>,
    remote_routes: Vec<NginxRemoteRouteRecord>,
    remote_manifest_supported: bool,
    active_probe_supported: bool,
}

impl NginxProxy {
    /// Build a new `NginxProxy` with the standard production paths and
    /// verify `nginx -t` works (so a broken install is caught early).
    pub async fn connect() -> Result<Self, AppError> {
        let conf_dir = PathBuf::from(NGINX_CONF_DIR);
        let expected_executable = resolve_protected_nginx_executable("nginx")?;
        let nginx_binary = expected_executable.to_string_lossy().into_owned();

        // Preflight: the exact root-owned executable that will later be
        // attested as the listener owner must exist and pass its syntax
        // test against the current live config (if any).
        let output = Command::new(&nginx_binary)
            .arg("-t")
            .output()
            .await
            .map_err(|e| AppError::upstream(format!("nginx -t exec failed: {e}")))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AppError::upstream(format!(
                "nginx configuration test failed (current live config): {stderr}"
            )));
        }

        // Ensure our conf dir exists.
        if !conf_dir.exists() {
            tokio::fs::create_dir_all(&conf_dir)
                .await
                .map_err(|e| AppError::upstream(format!("mkdir {conf_dir:?}: {e}")))?;
        }

        info!(conf_dir = %conf_dir.display(), "nginx adapter connected");
        Ok(Self {
            conf_dir,
            nginx_binary,
            active_probe_addr: Some(SocketAddr::from(([127, 0, 0, 1], ACTIVE_GENERATION_PROBE_PORT))),
            remote_probe_addr: Some(SocketAddr::from(([127, 0, 0, 1], REMOTE_GENERATION_PROBE_PORT))),
            expected_executable: Some(expected_executable),
            identity_root: PathBuf::from(DEFAULT_REMOTE_IDENTITY_ROOT),
        })
    }

    /// Same as `connect` but accepts a custom nginx binary and conf dir
    /// for tests.
    pub fn for_testing(nginx_binary: &str, conf_dir: &Path) -> Self {
        Self {
            conf_dir: conf_dir.to_path_buf(),
            nginx_binary: nginx_binary.to_string(),
            active_probe_addr: None,
            remote_probe_addr: None,
            expected_executable: None,
            identity_root: PathBuf::from(DEFAULT_REMOTE_IDENTITY_ROOT),
        }
    }

    #[cfg(test)]
    fn for_testing_with_identity_root(
        nginx_binary: &str,
        conf_dir: &Path,
        identity_root: &Path,
    ) -> Self {
        let mut proxy = Self::for_testing(nginx_binary, conf_dir);
        proxy.identity_root = identity_root.to_path_buf();
        proxy
    }

    fn live_path(&self) -> PathBuf {
        self.conf_dir.join(LIVE_VHOSTS)
    }

    fn acquire_mutation_lock(&self) -> Result<ProxyMutationLock, AppError> {
        ProxyMutationLock::acquire(&self.conf_dir)
    }

    fn acquire_inspection_lock(&self) -> Result<ProxyMutationLock, AppError> {
        ProxyMutationLock::acquire_shared(&self.conf_dir)
    }

    /// Read and authenticate the current generated file. An arbitrary or
    /// malformed file is not treated as an empty route table: that would let
    /// Sovereign overwrite an operator-owned Nginx configuration.
    async fn read_live_config(&self) -> Result<Option<LiveNginxConfig>, AppError> {
        let path = self.live_path();
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(AppError::upstream(format!("inspect Nginx live config {path:?}: {error}"))),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AppError::unsupported("Nginx live config must be a regular non-symlink file"));
        }
        #[cfg(unix)]
        if metadata.nlink() != 1
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.mode() & 0o022 != 0
        {
            return Err(AppError::unsupported(
                "Nginx live config must be owned by the service user, have one link, and not be group/world writable",
            ));
        }
        if metadata.len() == 0 || metadata.len() > MAX_NGINX_MANAGED_CONFIG_BYTES as u64 {
            return Err(AppError::unsupported("Nginx live config is empty or exceeds the 16 MiB safety bound"));
        }
        let body = tokio::fs::read_to_string(&path).await
            .map_err(|error| AppError::upstream(format!("read Nginx live config {path:?}: {error}")))?;
        if body.len() as u64 != metadata.len() {
            return Err(AppError::upstream("Nginx live config changed size while it was being read"));
        }
        let (generation, content_sha256, routes, remote_routes, remote_manifest_supported, active_probe_supported) = parse_live_provenance(&body)?;
        Ok(Some(LiveNginxConfig {
            body,
            generation,
            content_sha256,
            routes,
            remote_routes,
            remote_manifest_supported,
            active_probe_supported,
        }))
    }

    fn ensure_legacy_mutation_mode(live: Option<&LiveNginxConfig>) -> Result<(), AppError> {
        if let Some(live) = live {
            if live.generation > 0 {
                return Err(AppError::unsupported(
                    "legacy Nginx single-route mutation is disabled because the durable route reconciler owns this file; update persisted desired routes and use apply_candidate",
                ));
            }
        }
        Ok(())
    }

    /// Read the live config and produce a `ProxySnapshot` — the
    /// observation the reconciler compares against desired state.
    async fn inspect_internal(&self) -> Result<ProxySnapshot, AppError> {
        // The generated file's provenance, digest and route count are part
        // of the readback contract. Do not turn corrupt or operator-owned
        // text into a partial/empty route census.
        let routes = match self.read_live_config().await? {
            Some(config) => {
                self.verify_active_generation(&config).await?;
                // `config.routes` is the durable desired model. The
                // ProxySnapshot contract is an observation of what the
                // generated config actually serves, so parse the live file
                // rather than returning desired records as observations.
                parse_nginx_routes(&config.body)
            }
            None => Vec::new(),
        };
        Ok(ProxySnapshot {
            engine: ProxyEngine::Nginx,
            routes,
        })
    }

    async fn sync_conf_dir(&self) -> Result<(), AppError> {
        let directory = self.conf_dir.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::File::open(&directory)?.sync_all()
        })
        .await
        .map_err(|error| AppError::internal(format!("Nginx config directory sync task failed: {error}")))?
        .map_err(|error| AppError::upstream(format!("sync Nginx config directory: {error}")))
    }

    /// Create a private, exclusive, same-filesystem staging file and sync its
    /// contents before it can be passed to Nginx or atomically renamed live.
    async fn write_private_temp_file(
        &self,
        name_prefix: &str,
        contents: &str,
    ) -> Result<PathBuf, AppError> {
        for attempt in 0..8u8 {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = self.conf_dir.join(format!(
                ".{name_prefix}.{}.{}.{}.tmp",
                std::process::id(), nonce, attempt
            ));
            let mut options = tokio::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600).custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
            let mut file = match options.open(&path).await {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(AppError::upstream(format!("create private Nginx staging file {path:?}: {error}"))),
            };
            if let Err(error) = file.write_all(contents.as_bytes()).await {
                let _ = tokio::fs::remove_file(&path).await;
                return Err(AppError::upstream(format!("write private Nginx staging file: {error}")));
            }
            if let Err(error) = file.sync_all().await {
                let _ = tokio::fs::remove_file(&path).await;
                return Err(AppError::upstream(format!("sync private Nginx staging file: {error}")));
            }
            drop(file);
            return Ok(path);
        }
        Err(AppError::upstream("could not allocate a unique Nginx staging filename"))
    }

    /// Acquire the cross-process ownership lock and apply one candidate.
    async fn apply_candidate_internal(
        &self,
        generation: u64,
        routes: &[DesiredRoute],
    ) -> Result<(), AppError> {
        let _lock = self.acquire_mutation_lock()?;
        self.apply_candidate_locked(generation, routes).await
    }

    /// Caller must hold `.vhosts.lock`. This serializes current-generation
    /// read, candidate validation, publication, reload and readback across
    /// every Sovereign process using this Nginx config directory.
    async fn apply_candidate_locked(
        &self,
        generation: u64,
        routes: &[DesiredRoute],
    ) -> Result<(), AppError> {
        let previous = self.read_live_config().await?;
        let remote_routes = previous.as_ref().map(|live| live.remote_routes.as_slice()).unwrap_or(&[]);
        let conf = render_conf_with_remote_routes(routes, remote_routes, generation)?;
        self.apply_rendered_candidate_locked(generation, conf, previous).await
    }

    /// Caller holds the cross-process mutation lock. Applies one fully rendered
    /// combined local+remote config through nginx -t, atomic rename, reload and
    /// worker-generation readback.
    async fn apply_rendered_candidate_locked(
        &self,
        generation: u64,
        conf: String,
        previous: Option<LiveNginxConfig>,
    ) -> Result<(), AppError> {
        let path = self.live_path();
        if validate_candidate_generation(previous.as_ref(), generation, &conf)? {
            if let Some(current) = previous.as_ref() {
                if self.verify_active_generation(current).await.is_ok() {
                    return Ok(());
                }
                // The file is already at the requested generation, but the
                // loaded worker may still be on an older one after a lost or
                // rejected reload. Re-validate and reload instead of crediting
                // the on-disk file as active.
            }
        }

        // Validate the exact candidate in a standalone http{} context. The
        // former implementation set NGINX_SOVEREIGN_CANDIDATE, but the stock
        // Nginx config never consumed that variable; it therefore tested the
        // old include instead of the newly rendered candidate.
        let tmp = self.write_private_temp_file(
            &format!("vhosts-candidate-{generation}"),
            &conf,
        ).await?;
        let test_config = format!(
            "worker_processes 1;\nerror_log stderr;\nevents {{ worker_connections 128; }}\nhttp {{\n{conf}\n}}\n"
        );
        let test_path = match self.write_private_temp_file("nginx-test", &test_config).await {
            Ok(path) => path,
            Err(error) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(error);
            }
        };
        let prefix = format!("{}/", self.conf_dir.display());
        let test_output = match Command::new(&self.nginx_binary)
            .arg("-t")
            .arg("-c")
            .arg(&test_path)
            .arg("-p")
            .arg(prefix)
            .output()
            .await
        {
            Ok(output) => output,
            Err(error) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                let _ = tokio::fs::remove_file(&test_path).await;
                return Err(AppError::upstream(format!("nginx -t exec failed: {error}")));
            }
        };
        let _ = tokio::fs::remove_file(&test_path).await;

        if !test_output.status.success() {
            let stderr = String::from_utf8_lossy(&test_output.stderr);
            let _ = tokio::fs::remove_file(&tmp).await;
            error!(generation, %stderr, "nginx candidate validation failed");
            counter!("sovereign_proxy_reload_failures_total", "engine" => "nginx").increment(1);
            return Err(AppError::upstream(format!(
                "nginx -t failed for candidate generation {generation}: {stderr}"
            )));
        }

        // 2. Atomic publish: rename temp -> live. This is atomic on
        //    POSIX (the conf file is open-read-only by nginx workers;
        //    they keep the old inode until reload).
        if let Err(error) = tokio::fs::rename(&tmp, &path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(AppError::upstream(format!("atomic publish: {error}")));
        }
        if let Err(sync_error) = self.sync_conf_dir().await {
            let restore = self.restore_previous_config(previous.as_ref()).await;
            return Err(AppError::upstream(format!(
                "Nginx candidate was published but directory durability sync failed: {sync_error}; previous configuration restore: {}",
                restore.err().map(|error| error.to_string()).unwrap_or_else(|| "succeeded".to_string())
            )));
        }

        // 3. Graceful reload: start new workers with new config, drain
        //    old workers.
        let start = std::time::Instant::now();
        let reload_output = match Command::new(&self.nginx_binary)
            .arg("-s")
            .arg("reload")
            .output()
            .await
        {
            Ok(output) => output,
            Err(error) => {
                let restore = self.restore_previous_config(previous.as_ref()).await;
                return Err(AppError::upstream(format!(
                    "nginx -s reload execution failed for generation {generation}: {error}; previous configuration restore: {}",
                    restore.err().map(|restore_error| restore_error.to_string()).unwrap_or_else(|| "succeeded".to_string())
                )));
            }
        };

        let elapsed = start.elapsed();
        histogram!("sovereign_proxy_reload_duration_seconds", "engine" => "nginx")
            .record(elapsed.as_secs_f64());

        if !reload_output.status.success() {
            let stderr = String::from_utf8_lossy(&reload_output.stderr);
            error!(generation, %stderr, "nginx reload failed");
            counter!("sovereign_proxy_reload_failures_total", "engine" => "nginx").increment(1);
            let restore = self.restore_previous_config(previous.as_ref()).await;
            return Err(AppError::upstream(format!(
                "nginx -s reload failed for generation {generation}: {stderr}; previous configuration restore: {}",
                restore.err().map(|error| error.to_string()).unwrap_or_else(|| "succeeded".to_string())
            )));
        }

        let active = self.read_live_config().await?
            .ok_or_else(|| AppError::upstream("Nginx live config disappeared after successful reload"))?;
        if active.generation != generation || active.body != conf {
            let restore = self.restore_previous_config(previous.as_ref()).await;
            return Err(AppError::upstream(format!(
                "Nginx reload returned success but live file readback did not match generation {generation}; previous configuration restore: {}",
                restore.err().map(|error| error.to_string()).unwrap_or_else(|| "succeeded".to_string())
            )));
        }
        if let Err(probe_error) = self.verify_active_generation(&active).await {
            let restore = self.restore_previous_config(previous.as_ref()).await;
            return Err(AppError::upstream(format!(
                "Nginx reload command returned success but loaded worker generation could not be verified: {probe_error}; previous configuration restore: {}",
                restore.err().map(|error| error.to_string()).unwrap_or_else(|| "succeeded".to_string())
            )));
        }

        for remote_record in &active.remote_routes {
            if let Err(probe_error) = self.verify_remote_probe_record(
                remote_record.transaction.host(), Some(remote_record),
            ).await {
                let restore = self.restore_previous_config(previous.as_ref()).await;
                return Err(AppError::upstream(format!(
                    "Nginx reload changed or failed to expose remote route {} at generation {}: {probe_error}; previous configuration restore: {}",
                    remote_record.transaction.host(), remote_record.active_generation,
                    restore.err().map(|restore_error| restore_error.to_string()).unwrap_or_else(|| "succeeded".to_string())
                )));
            }
        }
        info!(generation, elapsed_ms = elapsed.as_millis(), "nginx reload succeeded and active generation was verified");
        Ok(())
    }

    /// Verify the generation returned by an endpoint that is served from the
    /// loaded Nginx configuration, not merely from the on-disk vhosts file.
    /// Production always has a loopback address; the optional value is only a
    /// test seam for fake Nginx executables.
    async fn verify_active_generation(&self, expected: &LiveNginxConfig) -> Result<(), AppError> {
        if !expected.active_probe_supported {
            return Err(AppError::unsupported(
                "this Nginx config predates the active-generation probe; apply a new desired generation before treating routes as active",
            ));
        }
        let Some(address) = self.active_probe_addr else {
            return Ok(());
        };
        if !address.ip().is_loopback() {
            return Err(AppError::unsupported("Nginx active-generation probe address must be loopback"));
        }
        let expected_executable = self.expected_executable.as_ref().ok_or_else(|| {
            AppError::unsupported("production Nginx probe verification requires an attested executable path")
        })?;
        let listener_before = active_probe_listener_inode(address, expected_executable)?;
        let response = read_active_generation_probe(address).await?;
        let listener_after = active_probe_listener_inode(address, expected_executable)?;
        if listener_before != listener_after {
            return Err(AppError::upstream("Nginx active-generation listener changed during readback"));
        }
        if response.generation != expected.generation
            || response.sha256 != expected.content_sha256
            || response.route_count != expected.routes.len()
        {
            return Err(AppError::upstream(format!(
                "Nginx active worker generation mismatch: expected generation {} digest {} routes {}, observed generation {} digest {} routes {}",
                expected.generation,
                expected.content_sha256,
                expected.routes.len(),
                response.generation,
                response.sha256,
                response.route_count,
            )));
        }
        Ok(())
    }

    fn remote_probe_path(host: &str) -> String {
        let token = hex::encode(Sha256::digest(host.as_bytes()));
        format!("/__sovereign_remote_generation/{token}")
    }

    /// Read per-host remote route state from the loopback listener served by
    /// loaded Nginx workers. A missing location is a proven never-seen host;
    /// tombstones return 200 with `route_present=false` and a monotonic gen.
    async fn read_remote_generation_probe(&self, host: &str) -> Result<Option<RemoteGenerationProbe>, AppError> {
        let address = self.remote_probe_addr.ok_or_else(|| AppError::unsupported(
            "Nginx remote route activation requires the production loopback worker probe",
        ))?;
        if !address.ip().is_loopback() {
            return Err(AppError::unsupported("Nginx remote-generation probe must be loopback"));
        }
        let executable = self.expected_executable.as_ref().ok_or_else(|| AppError::unsupported(
            "Nginx remote-generation readback requires an attested executable path",
        ))?;
        let listener_before = active_probe_listener_inode(address, executable)?;
        let timeout = Duration::from_secs(2);
        let mut stream = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(address))
            .await
            .map_err(|_| AppError::upstream("timed out connecting to Nginx remote-generation probe"))?
            .map_err(|error| AppError::upstream(format!("Nginx remote-generation probe connect failed: {error}")))?;
        let path = Self::remote_probe_path(host);
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        tokio::time::timeout(timeout, stream.write_all(request.as_bytes()))
            .await
            .map_err(|_| AppError::upstream("timed out writing Nginx remote-generation probe request"))?
            .map_err(|error| AppError::upstream(format!("write Nginx remote-generation probe: {error}")))?;
        let response = tokio::time::timeout(timeout, async {
            let mut bytes = Vec::with_capacity(512);
            let mut chunk = [0u8; 512];
            loop {
                let count = stream.read(&mut chunk).await?;
                if count == 0 { break; }
                if bytes.len().saturating_add(count) > 4096 {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "remote probe response exceeds 4096 bytes"));
                }
                bytes.extend_from_slice(&chunk[..count]);
            }
            Ok::<Vec<u8>, std::io::Error>(bytes)
        }).await
            .map_err(|_| AppError::upstream("timed out reading Nginx remote-generation probe"))?
            .map_err(|error| AppError::upstream(format!("read Nginx remote-generation probe: {error}")))?;
        let listener_after = active_probe_listener_inode(address, executable)?;
        if listener_before != listener_after {
            return Err(AppError::upstream("Nginx remote-generation listener changed during readback"));
        }

        let separator = response.windows(4).position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| AppError::upstream("Nginx remote-generation probe returned malformed HTTP"))?;
        let headers = std::str::from_utf8(&response[..separator])
            .map_err(|_| AppError::upstream("Nginx remote-generation probe headers are not UTF-8"))?;
        let mut lines = headers.lines();
        let status = lines.next().unwrap_or_default();
        let mut content_length = None;
        let mut content_type_json = false;
        let mut content_type_seen = false;
        for line in lines {
            let (name, value) = line.split_once(':')
                .ok_or_else(|| AppError::upstream("Nginx remote-generation probe header is malformed"))?;
            if name.eq_ignore_ascii_case("content-length") {
                if content_length.replace(value.trim().parse::<usize>().map_err(|_| {
                    AppError::upstream("Nginx remote-generation Content-Length is malformed")
                })?).is_some() {
                    return Err(AppError::upstream("Nginx remote-generation probe repeated Content-Length"));
                }
            } else if name.eq_ignore_ascii_case("content-type") {
                if content_type_seen { return Err(AppError::upstream("Nginx remote-generation probe repeated Content-Type")); }
                content_type_seen = true;
                content_type_json = value.trim().split(';').next().is_some_and(|value| value.eq_ignore_ascii_case("application/json"));
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(AppError::upstream("Nginx remote-generation probe must not use transfer encoding"));
            }
        }
        let body = &response[separator + 4..];
        if content_length != Some(body.len()) {
            return Err(AppError::upstream("Nginx remote-generation probe HTTP framing is invalid"));
        }
        if status == "HTTP/1.1 404 Not Found" {
            return Ok(None);
        }
        if status != "HTTP/1.1 200 OK" || !content_type_json {
            return Err(AppError::upstream(format!("Nginx remote-generation probe returned unexpected status/content type: {status}")));
        }
        let probe: RemoteGenerationProbe = serde_json::from_slice(body)
            .map_err(|error| AppError::upstream(format!("parse Nginx remote-generation JSON: {error}")))?;
        if probe.generation == 0 || probe.generation > i64::MAX as u64 {
            return Err(AppError::upstream("Nginx remote-generation probe returned an invalid generation"));
        }
        match (probe.route_present, probe.candidate_sha256.as_deref()) {
            (true, Some(value)) if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) => {}
            (false, None) => {}
            _ => return Err(AppError::upstream("Nginx remote-generation probe route identity is inconsistent")),
        }
        Ok(Some(probe))
    }

    async fn verify_remote_probe_record(
        &self,
        host: &str,
        expected: Option<&NginxRemoteRouteRecord>,
    ) -> Result<(), AppError> {
        let observed = self.read_remote_generation_probe(host).await?;
        match (expected, observed) {
            (None, None) => Ok(()),
            (Some(record), Some(probe)) => {
                let expected_candidate = record.route_present
                    .then_some(record.transaction.candidate.config_sha256.as_str());
                if record.active_generation == probe.generation
                    && record.route_present == probe.route_present
                    && probe.candidate_sha256.as_deref() == expected_candidate
                {
                    Ok(())
                } else {
                    Err(AppError::upstream("Nginx loaded worker remote route differs from the typed on-disk manifest"))
                }
            }
            (None, Some(_)) => Err(AppError::upstream("Nginx worker reports an unowned remote route absent from the typed manifest")),
            (Some(_), None) => Err(AppError::upstream("Nginx worker does not expose the remote route generation recorded on disk")),
        }
    }

    fn next_local_generation(current: u64) -> Result<u64, AppError> {
        current.checked_add(1).filter(|value| *value > 0 && *value <= i64::MAX as u64)
            .ok_or_else(|| AppError::validation("Nginx local config generation is exhausted"))
    }

    /// Restore the exact prior file if Nginx rejects a published candidate.
    /// A failed restore is surfaced to the caller; it is never described as
    /// a successful rollback.
    async fn restore_previous_config(
        &self,
        previous: Option<&LiveNginxConfig>,
    ) -> Result<(), AppError> {
        let path = self.live_path();
        match previous {
            Some(previous) => {
                let tmp = self.write_private_temp_file("vhosts-restore", &previous.body).await?;
                tokio::fs::rename(&tmp, &path).await
                    .map_err(|error| AppError::upstream(format!("restore previous Nginx config: {error}")))?;
            }
            None => match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(AppError::upstream(format!("remove failed first Nginx candidate: {error}"))),
            },
        }
        self.sync_conf_dir().await?;
        let reload = Command::new(&self.nginx_binary).arg("-s").arg("reload").output().await
            .map_err(|error| AppError::upstream(format!("reload restored Nginx config: {error}")))?;
        if !reload.status.success() {
            return Err(AppError::upstream(format!(
                "Nginx previous file was restored but its reload failed: {}",
                String::from_utf8_lossy(&reload.stderr)
            )));
        }
        if let Some(previous) = previous {
            self.verify_active_generation(previous).await?;
            for remote_record in &previous.remote_routes {
                self.verify_remote_probe_record(
                    remote_record.transaction.host(), Some(remote_record),
                ).await?;
            }
        }
        Ok(())
    }

    fn remote_identity_dir(&self, upstream: &RemoteUpstream) -> PathBuf {
        self.identity_root
            .join(upstream.server_id.to_string())
            .join(upstream.identity_generation.to_string())
    }

    async fn read_remote_identity_material(
        &self,
        upstream: &RemoteUpstream,
    ) -> Result<(PathBuf, PathBuf, PathBuf, String), AppError> {
        upstream.validate()?;
        if !self.identity_root.is_absolute() {
            return Err(AppError::validation("remote proxy identity root must be absolute"));
        }
        let canonical_root = tokio::fs::canonicalize(&self.identity_root)
            .await
            .map_err(|error| AppError::upstream(format!(
                "canonicalize remote proxy identity root {}: {error}",
                self.identity_root.display()
            )))?;
        if canonical_root != self.identity_root {
            return Err(AppError::validation(
                "remote proxy identity root path must not contain symlinks or non-canonical components",
            ));
        }

        let generation_dir = self.remote_identity_dir(upstream);
        verify_private_directory(&self.identity_root).await?;
        verify_private_directory(&self.identity_root.join(upstream.server_id.to_string())).await?;
        verify_private_directory(&generation_dir).await?;

        let ca_path = generation_dir.join("ca.pem");
        let client_certificate_path = generation_dir.join("client.crt");
        let client_key_path = generation_dir.join("client.key");
        let ca = read_identity_file(&ca_path, IdentityFileKind::CertificateAuthority, 1024 * 1024).await?;
        let certificate = read_identity_file(
            &client_certificate_path,
            IdentityFileKind::ClientCertificate,
            128 * 1024,
        ).await?;
        // Private key bytes are zeroized after computing the candidate digest;
        // the candidate contains paths and fingerprints, never the key bytes.
        let key =
            read_identity_file(&client_key_path, IdentityFileKind::PrivateKey, 128 * 1024).await?;

        let ca_sha256 = hex::encode(Sha256::digest(&*ca));
        let certificate_sha256 = hex::encode(Sha256::digest(&*certificate));
        let key_sha256 = hex::encode(Sha256::digest(&*key));
        if ca_sha256 != upstream.trust_bundle_sha256 {
            return Err(AppError::validation(
                "installed remote upstream CA bundle fingerprint does not match host identity metadata",
            ));
        }
        if certificate_sha256 != upstream.client_certificate_sha256 {
            return Err(AppError::validation(
                "installed remote upstream client certificate fingerprint does not match host identity metadata",
            ));
        }
        Ok((ca_path, client_certificate_path, client_key_path, key_sha256))
    }

    async fn build_remote_candidate_internal(
        &self,
        request: &RemoteRouteRequest,
    ) -> Result<RemoteRouteCandidate, AppError> {
        request.upstream.validate()?;
        let host = normalize_host(&request.host)?;
        if host != request.host
            || host.starts_with("*.")
            || !host.contains('.')
            || host.len() > 253
            || host.parse::<std::net::IpAddr>().is_ok()
        {
            return Err(AppError::validation(
                "remote route host must be a canonical, non-wildcard DNS name (not an IP literal)",
            ));
        }
        if !(1..=120).contains(&request.timeout_secs) {
            return Err(AppError::validation(
                "remote route timeout must be between 1 and 120 seconds",
            ));
        }

        let (ca_path, client_certificate_path, client_key_path, client_key_sha256) =
            self.read_remote_identity_material(&request.upstream).await?;
        let rendered = render_remote_route_conf(
            &host,
            request.upstream.socket_addr(),
            &request.upstream.tls_server_name,
            request.timeout_secs,
            &ca_path,
            &client_certificate_path,
            &client_key_path,
        )?;
        let config = serde_json::json!({
            "format": "nginx_http_snippet_v1",
            "text": rendered,
        });
        let mut route_id = String::with_capacity(host.len() + 6);
        route_id.push_str("route-");
        for character in host.chars() {
            if character.is_ascii_alphanumeric() || character == '-' {
                route_id.push(character);
            } else {
                route_id.push('_');
            }
        }
        let digest_envelope = serde_json::json!({
            "format": RemoteRouteConfigFormat::NginxHttpSnippetV1,
            "host": &host,
            "upstream": &request.upstream,
            "client_key_sha256": &client_key_sha256,
            "config": &config,
        });
        let encoded = serde_json::to_vec(&digest_envelope)
            .map_err(|error| AppError::internal(format!("serialize remote Nginx candidate: {error}")))?;
        let config_sha256 = hex::encode(Sha256::digest(&encoded));

        Ok(RemoteRouteCandidate {
            format: RemoteRouteConfigFormat::NginxHttpSnippetV1,
            host,
            upstream: request.upstream.clone(),
            route_id,
            client_key_sha256,
            config_sha256,
            config,
        })
    }
}

impl NginxProxy {
    /// Validate the exact generated remote mTLS snippet with this adapter's
    /// Nginx executable in a standalone `http {}` config. The live route file
    /// and worker generation are only read; this method never publishes or
    /// reloads the candidate.
    pub async fn preflight_remote_candidate(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Nginx {
            return Err(AppError::validation("Nginx preflight received a non-Nginx transaction"));
        }
        let (_, _, _, client_key_sha256) = self
            .read_remote_identity_material(&transaction.candidate.upstream)
            .await?;
        if client_key_sha256 != transaction.candidate.client_key_sha256 {
            return Err(AppError::validation(
                "installed remote upstream client private key fingerprint differs from the candidate",
            ));
        }
        let text = transaction.candidate.config.get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| AppError::validation("Nginx candidate is missing its generated text"))?;
        if text.is_empty() || text.len() > 128 * 1024 || !text.is_ascii() {
            return Err(AppError::validation("Nginx remote candidate text is empty, oversized or non-ASCII"));
        }

        let _lock = self.acquire_mutation_lock()?;
        let live = self.read_live_config().await?;
        let current = live.as_ref().ok_or_else(|| AppError::unsupported(
            "Nginx remote candidate preflight requires an established Sovereign active-generation config",
        ))?;
        self.verify_active_generation(current).await?;
        if !current.remote_manifest_supported {
            return Err(AppError::unsupported("Nginx remote route activation requires a typed remote manifest; run a local route reconciliation to upgrade the generated file first"));
        }
        for route in &current.routes {
            if nginx_host_patterns_conflict(&route.host, transaction.host()) {
                return Err(AppError::Conflict("Nginx remote route ownership", 0));
            }
        }
        let existing_remote = current.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        let current_remote_generation = existing_remote.map_or(0, |record| record.active_generation);
        if current_remote_generation != transaction.expected_previous_generation {
            return Err(AppError::Conflict("Nginx remote route generation", current_remote_generation.min(i64::MAX as u64) as i64));
        }
        let active_config = current.body.as_bytes();
        let active_config_sha256 = hex::encode(Sha256::digest(active_config));
        let test_config = format!(
            "worker_processes 1;\nerror_log stderr;\nevents {{ worker_connections 128; }}\nhttp {{\n{text}\n}}\n"
        );
        let test_path = self.write_private_temp_file("remote-proxy-preflight", &test_config).await?;
        let prefix = format!("{}/", self.conf_dir.display());
        let test_result = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new(&self.nginx_binary)
                .arg("-t")
                .arg("-c")
                .arg(&test_path)
                .arg("-p")
                .arg(prefix)
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let _ = tokio::fs::remove_file(&test_path).await;
        let output = test_result
            .map_err(|_| AppError::upstream("timed out validating the Nginx remote mTLS candidate"))?
            .map_err(|error| AppError::upstream(format!("execute Nginx remote candidate syntax test: {error}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AppError::validation(format!(
                "Nginx rejected the generated remote mTLS candidate: {}",
                stderr.chars().take(500).collect::<String>()
            )));
        }
        let live_after = self.read_live_config().await?;
        let after_digest = live_after.as_ref()
            .map(|config| hex::encode(Sha256::digest(config.body.as_bytes())))
            .unwrap_or_else(|| hex::encode(Sha256::digest(b"")));
        if after_digest != active_config_sha256 {
            return Err(AppError::Conflict("Nginx active config changed during remote candidate preflight", 0));
        }
        if let Some(current) = live_after.as_ref() {
            self.verify_active_generation(current).await?;
        }
        let result = RemoteProxyCandidatePreflight {
            schema_version: 1,
            operation_id: transaction.operation_id,
            operation_sha256: transaction.request_sha256()?,
            engine: ProxyEngine::Nginx,
            server_id: transaction.server_id(),
            app_id: transaction.app_id(),
            deployment_id: transaction.deployment_id(),
            deployment_fence: transaction.deployment_fence,
            host: transaction.host().to_owned(),
            candidate_sha256: transaction.candidate.config_sha256.clone(),
            active_config_sha256,
            method: RemoteProxyPreflightMethod::NginxTestHttpV1,
            validated_at: sovereign_core::domain::Timestamp::now(),
        };
        result.validate_for(transaction)?;
        Ok(result)
    }
}

fn nginx_host_patterns_conflict(existing: &str, desired: &str) -> bool {
    let existing = existing.trim_end_matches('.').to_ascii_lowercase();
    let desired = desired.trim_end_matches('.').to_ascii_lowercase();
    if existing == "*" || existing == desired {
        return true;
    }
    if let Some(suffix) = existing.strip_prefix("*.") {
        return desired.len() > suffix.len()
            && desired.ends_with(suffix)
            && desired.as_bytes().get(desired.len() - suffix.len() - 1) == Some(&b'.');
    }
    existing.contains('*')
}

#[async_trait]
impl RemoteProxyEnginePort for NginxProxy {
    fn engine(&self) -> ProxyEngine { ProxyEngine::Nginx }

    async fn capture_remote_route_state(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineSnapshot, AppError> {
        transaction.validate()?;
        if transaction.engine != ProxyEngine::Nginx {
            return Err(AppError::validation("Nginx engine received a non-Nginx transaction"));
        }
        let _lock = self.acquire_inspection_lock()?;
        let live = self.read_live_config().await?
            .ok_or_else(|| AppError::unsupported("Nginx remote activation requires a Sovereign-managed live config"))?;
        if !live.remote_manifest_supported {
            return Err(AppError::unsupported("Nginx remote activation requires one local route reconciliation to upgrade the vhosts file to the typed remote manifest format"));
        }
        self.verify_active_generation(&live).await?;
        let record = live.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        self.verify_remote_probe_record(transaction.host(), record).await?;
        let active_generation = record.map_or(0, |record| record.active_generation);
        let previous_route_present = record.is_some_and(|record| record.route_present);
        let previous_candidate_sha256 = record.and_then(|record| {
            record.route_present.then(|| record.transaction.candidate.config_sha256.clone())
        });
        Ok(RemoteProxyEngineSnapshot {
            config: Zeroizing::new(live.body.as_bytes().to_vec()),
            config_sha256: hex::encode(Sha256::digest(live.body.as_bytes())),
            active_generation,
            previous_route_present,
            previous_candidate_sha256,
        })
    }

    async fn preflight_remote_route(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError> {
        self.preflight_remote_candidate(transaction).await
    }

    async fn commit_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        transaction.validate()?;
        let proof = self.preflight_remote_candidate(transaction).await?;
        let _lock = self.acquire_mutation_lock()?;
        let current = self.read_live_config().await?
            .ok_or_else(|| AppError::unsupported("Nginx remote commit requires a Sovereign-managed live config"))?;
        if !current.remote_manifest_supported {
            return Err(AppError::unsupported("Nginx typed remote route manifest is not installed"));
        }
        self.verify_active_generation(&current).await?;
        let current_digest = hex::encode(Sha256::digest(current.body.as_bytes()));
        if current_digest != proof.active_config_sha256 {
            return Err(AppError::Conflict("Nginx config changed after remote preflight", current.generation.min(i64::MAX as u64) as i64));
        }
        let existing = current.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        self.verify_remote_probe_record(transaction.host(), existing).await?;
        if existing.is_some_and(|record| {
            record.route_present
                && record.active_generation == transaction.generation
                && record.transaction.candidate.config_sha256 == transaction.candidate.config_sha256
        }) {
            return Ok(RemoteProxyEngineObservation {
                active_generation: transaction.generation,
                route_present: true,
                candidate_sha256: Some(transaction.candidate.config_sha256.clone()),
            });
        }
        let observed_generation = existing.map_or(0, |record| record.active_generation);
        if observed_generation != transaction.expected_previous_generation {
            return Err(AppError::Conflict("Nginx remote route generation", observed_generation.min(i64::MAX as u64) as i64));
        }
        for route in &current.routes {
            if nginx_host_patterns_conflict(&route.host, transaction.host()) {
                return Err(AppError::Conflict("Nginx local route owns requested remote hostname", current.generation.min(i64::MAX as u64) as i64));
            }
        }
        let mut remote_routes = current.remote_routes.clone();
        remote_routes.retain(|record| record.transaction.host() != transaction.host());
        remote_routes.push(NginxRemoteRouteRecord {
            transaction: transaction.clone(),
            active_generation: transaction.generation,
            route_present: true,
        });
        let new_local_generation = Self::next_local_generation(current.generation)?;
        let config = render_conf_with_remote_routes(&current.routes, &remote_routes, new_local_generation)?;
        self.apply_rendered_candidate_locked(new_local_generation, config, Some(current)).await?;
        let active = self.read_live_config().await?
            .ok_or_else(|| AppError::upstream("Nginx remote commit lost its live configuration"))?;
        let applied = active.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        self.verify_remote_probe_record(transaction.host(), applied).await?;
        let applied = applied.ok_or_else(|| AppError::upstream("Nginx remote commit did not persist its typed route record"))?;
        if !applied.route_present || applied.active_generation != transaction.generation
            || applied.transaction.candidate.config_sha256 != transaction.candidate.config_sha256
        {
            return Err(AppError::upstream("Nginx remote commit readback differs from the requested route"));
        }
        Ok(RemoteProxyEngineObservation {
            active_generation: applied.active_generation,
            route_present: true,
            candidate_sha256: Some(applied.transaction.candidate.config_sha256.clone()),
        })
    }

    async fn readback_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        transaction.validate()?;
        let _lock = self.acquire_inspection_lock()?;
        let live = self.read_live_config().await?
            .ok_or_else(|| AppError::unsupported("Nginx remote readback requires a Sovereign-managed live config"))?;
        if !live.remote_manifest_supported {
            return Err(AppError::unsupported("Nginx typed remote route manifest is not installed"));
        }
        self.verify_active_generation(&live).await?;
        let record = live.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        self.verify_remote_probe_record(transaction.host(), record).await?;
        match record {
            Some(record) => Ok(RemoteProxyEngineObservation {
                active_generation: record.active_generation,
                route_present: record.route_present,
                candidate_sha256: if record.route_present {
                    Some(record.transaction.candidate.config_sha256.clone())
                } else { None },
            }),
            None => Ok(RemoteProxyEngineObservation {
                active_generation: 0,
                route_present: false,
                candidate_sha256: None,
            }),
        }
    }

    async fn restore_remote_route_generation(
        &self,
        transaction: &RemoteProxyTransaction,
        previous_config_snapshot: &[u8],
        expected_active_generation: u64,
        restore_generation: u64,
    ) -> Result<RemoteProxyEngineObservation, AppError> {
        transaction.validate()?;
        if expected_active_generation != transaction.generation || restore_generation <= transaction.generation
            || restore_generation > i64::MAX as u64
        {
            return Err(AppError::validation("Nginx remote restore generation CAS is invalid"));
        }
        if previous_config_snapshot.is_empty() || previous_config_snapshot.len() > 16 * 1024 * 1024 {
            return Err(AppError::validation("Nginx previous configuration snapshot is empty or oversized"));
        }
        let snapshot_text = std::str::from_utf8(previous_config_snapshot)
            .map_err(|_| AppError::validation("Nginx previous configuration snapshot is not UTF-8"))?;
        let (_, _, _, previous_records, manifest_supported, _) = parse_live_provenance(snapshot_text)?;
        if !manifest_supported {
            return Err(AppError::unsupported("Nginx rollback snapshot predates the typed remote route manifest"));
        }

        let _lock = self.acquire_mutation_lock()?;
        let current = self.read_live_config().await?
            .ok_or_else(|| AppError::unsupported("Nginx remote restore requires a Sovereign-managed live config"))?;
        if !current.remote_manifest_supported {
            return Err(AppError::unsupported("Nginx typed remote route manifest is not installed"));
        }
        self.verify_active_generation(&current).await?;
        let active = current.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        self.verify_remote_probe_record(transaction.host(), active).await?;
        let active = active.ok_or_else(|| AppError::Conflict("Nginx remote route disappeared before restore", 0))?;
        if !active.route_present || active.active_generation != expected_active_generation
            || active.transaction.candidate.config_sha256 != transaction.candidate.config_sha256
        {
            return Err(AppError::Conflict("Nginx remote restore active route", active.active_generation.min(i64::MAX as u64) as i64));
        }

        // Preserve all other local and remote route owners from the current
        // typed configuration. Only the target host is restored from the
        // immutable snapshot, preventing one rollback from deleting routes
        // committed for unrelated hosts after this operation was prepared.
        let prior = previous_records.iter().find(|record| record.transaction.host() == transaction.host());
        let mut remote_routes: Vec<NginxRemoteRouteRecord> = current.remote_routes.iter()
            .filter(|record| record.transaction.host() != transaction.host())
            .cloned().collect();
        let restored_record = match prior {
            Some(previous) => {
                let mut restored = previous.clone();
                restored.active_generation = restore_generation;
                restored
            }
            None => NginxRemoteRouteRecord {
                transaction: transaction.clone(),
                active_generation: restore_generation,
                route_present: false,
            },
        };
        let route_present = restored_record.route_present;
        let candidate_sha256 = if route_present {
            Some(restored_record.transaction.candidate.config_sha256.clone())
        } else { None };
        remote_routes.push(restored_record);
        let new_local_generation = Self::next_local_generation(current.generation)?;
        let config = render_conf_with_remote_routes(&current.routes, &remote_routes, new_local_generation)?;
        self.apply_rendered_candidate_locked(new_local_generation, config, Some(current)).await?;
        let restored = self.read_live_config().await?
            .ok_or_else(|| AppError::upstream("Nginx restore lost its live configuration"))?;
        let restored_record = restored.remote_routes.iter().find(|record| record.transaction.host() == transaction.host());
        self.verify_remote_probe_record(transaction.host(), restored_record).await?;
        let restored_record = restored_record.ok_or_else(|| AppError::upstream("Nginx restore did not persist its route tombstone"))?;
        if restored_record.active_generation != restore_generation || restored_record.route_present != route_present {
            return Err(AppError::upstream("Nginx restore route generation/presence readback mismatch"));
        }
        Ok(RemoteProxyEngineObservation {
            active_generation: restore_generation,
            route_present,
            candidate_sha256,
        })
    }
}

#[async_trait]
impl RemoteProxyCandidatePreflightPort for NginxProxy {
    fn engine(&self) -> ProxyEngine {
        ProxyEngine::Nginx
    }

    async fn preflight_remote_candidate(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyCandidatePreflight, AppError> {
        NginxProxy::preflight_remote_candidate(self, transaction).await
    }
}

#[async_trait]
impl ProxyPort for NginxProxy {
    async fn add_route(&self, host: &str, upstream_port: u16) -> Result<(), AppError> {
        if host.is_empty() {
            return Err(AppError::validation("host is empty"));
        }
        ensure_upstream_port_allowed(upstream_port)?;
        let route = DesiredRoute::new(normalize_host(host)?, upstream_port);
        let _lock = self.acquire_mutation_lock()?;
        let live = self.read_live_config().await?;
        Self::ensure_legacy_mutation_mode(live.as_ref())?;
        // The managed file is the WHOLE sovereign routing table, so a
        // single-host add must be a diff against live state — replacing
        // it with one route would drop every other tenant's host.
        let mut routes = live.map(|config| config.routes).unwrap_or_default();
        routes.retain(|r| r.host != route.host);
        routes.push(route);
        self.apply_candidate_locked(0, &routes).await
    }

    async fn remove_route(&self, host: &str) -> Result<(), AppError> {
        if host.is_empty() {
            return Err(AppError::validation("host is empty"));
        }
        let host = normalize_host(host)?;
        let _lock = self.acquire_mutation_lock()?;
        let live = self.read_live_config().await?;
        Self::ensure_legacy_mutation_mode(live.as_ref())?;
        let routes = live.map(|config| config.routes).unwrap_or_default();
        let had_host = routes.iter().any(|r| r.host == host);
        if !had_host {
            // Nothing to drop: do not reload nginx over a no-op.
            return Ok(());
        }
        let remaining: Vec<DesiredRoute> =
            routes.into_iter().filter(|r| r.host != host).collect();
        self.apply_candidate_locked(0, &remaining).await
    }

    async fn reload(&self) -> Result<(), AppError> {
        let _lock = self.acquire_mutation_lock()?;
        // A reload is a possible activation of on-disk routes. Do not let
        // it activate a hand-edited, malformed or externally owned file.
        let live = self.read_live_config().await?;
        // V1 path: force a graceful reload without changing config
        // (used for fail-over to a fresh nginx). The live config is
        // already correct; just signal nginx.
        let output = Command::new(&self.nginx_binary)
            .arg("-s")
            .arg("reload")
            .output()
            .await
            .map_err(|e| AppError::upstream(format!("nginx -s reload exec failed: {e}")))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            counter!("sovereign_proxy_reload_failures_total", "engine" => "nginx").increment(1);
            return Err(AppError::upstream(format!("nginx reload failed: {stderr}")));
        }
        if let Some(live) = live.as_ref() {
            self.verify_active_generation(live).await?;
        }
        Ok(())
    }

    async fn inspect(&self) -> Result<ProxySnapshot, AppError> {
        // Read the file and worker receipt under the same cross-process lock
        // used by every writer; otherwise a valid old file could be paired
        // with a new worker receipt (or vice versa) during an apply.
        let _lock = self.acquire_inspection_lock()?;
        self.inspect_internal().await
    }

    async fn apply_candidate(
        &self,
        generation: u64,
        routes: &[DesiredRoute],
    ) -> Result<(), AppError> {
        if generation == 0 {
            return Err(AppError::validation("Nginx route generation must be positive"));
        }
        self.apply_candidate_internal(generation, routes).await
    }

    async fn build_remote_candidate(
        &self,
        request: &RemoteRouteRequest,
    ) -> Result<RemoteRouteCandidate, AppError> {
        self.build_remote_candidate_internal(request).await
    }
}

#[derive(Clone, Copy)]
enum IdentityFileKind {
    CertificateAuthority,
    ClientCertificate,
    PrivateKey,
}

async fn verify_private_directory(path: &Path) -> Result<(), AppError> {
    let metadata = tokio::fs::symlink_metadata(path).await
        .map_err(|error| AppError::upstream(format!(
            "remote proxy identity directory {} unavailable: {error}",
            path.display()
        )))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::validation(format!(
            "remote proxy identity path {} must be a real directory, not a symlink",
            path.display()
        )));
    }
    #[cfg(unix)]
    if metadata.mode() & 0o022 != 0 || metadata.mode() & 0o7000 != 0 {
        return Err(AppError::validation(format!(
            "remote proxy identity directory {} has unsafe writable or special permission bits",
            path.display()
        )));
    }
    #[cfg(not(unix))]
    return Err(AppError::unsupported(
        "remote proxy mTLS identity validation currently requires Unix permissions",
    ));
    Ok(())
}

async fn read_identity_file(
    path: &Path,
    kind: IdentityFileKind,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, AppError> {
    #[cfg(not(unix))]
    {
        let _ = (path, kind, max_bytes);
        return Err(AppError::unsupported(
            "remote proxy mTLS identity validation currently requires Unix no-follow file opens",
        ));
    }
    #[cfg(unix)]
    {
        // Verify the opened descriptor, not a second path lookup. O_NOFOLLOW
        // prevents the final identity file from being swapped for a symlink.
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true).custom_flags(
            libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        );
        let mut file = match options.open(path).await {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(AppError::validation(format!(
                    "remote proxy identity file {} must not be a symlink",
                    path.display()
                )));
            }
            Err(error) => {
                return Err(AppError::upstream(format!(
                    "remote proxy identity file {} unavailable: {error}",
                    path.display()
                )));
            }
        };
        let metadata = file.metadata().await
            .map_err(|error| AppError::upstream(format!(
                "stat remote proxy identity file {}: {error}",
                path.display()
            )))?;
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > max_bytes as u64
            || metadata.mode() & 0o7000 != 0
        {
            return Err(AppError::validation(format!(
                "remote proxy identity file {} must be a bounded, non-empty regular file",
                path.display()
            )));
        }
        if metadata.nlink() != 1
            || metadata.mode() & 0o022 != 0
            || metadata.mode() & 0o400 == 0
        {
            return Err(AppError::validation(format!(
                "remote proxy identity file {} has unsafe hardlinks or permissions",
                path.display()
            )));
        }
        if matches!(kind, IdentityFileKind::PrivateKey) && metadata.mode() & 0o177 != 0 {
            return Err(AppError::validation(
                "remote proxy client private key must have owner-only permissions",
            ));
        }

        // Keep even rejected key material in a zeroizing allocation. This
        // covers every early-return path below, not only successful hashes.
        // Reserve the full bounded read ceiling up front: if a file grows
        // between fstat and read, Vec must not reallocate and free an old
        // allocation containing key material before Zeroizing can clear it.
        let mut bytes = Zeroizing::new(Vec::with_capacity(max_bytes.saturating_add(1)));
        (&mut file).take(max_bytes as u64 + 1).read_to_end(&mut *bytes).await
            .map_err(|error| AppError::upstream(format!(
                "read remote proxy identity file {}: {error}",
                path.display()
            )))?;
        if bytes.is_empty() || bytes.len() > max_bytes {
            return Err(AppError::validation(
                "remote proxy identity file changed size while being read",
            ));
        }
        let content = std::str::from_utf8(&*bytes)
            .map_err(|_| AppError::validation("remote proxy identity material must be PEM text"))?;
        match kind {
            IdentityFileKind::CertificateAuthority | IdentityFileKind::ClientCertificate => {
                if !content.contains("-----BEGIN CERTIFICATE-----") {
                    return Err(AppError::validation(
                        "remote proxy certificate material is not a PEM certificate",
                    ));
                }
            }
            IdentityFileKind::PrivateKey => {
                if !(content.contains("-----BEGIN PRIVATE KEY-----")
                    || content.contains("-----BEGIN RSA PRIVATE KEY-----")
                    || content.contains("-----BEGIN EC PRIVATE KEY-----"))
                {
                    return Err(AppError::validation(
                        "remote proxy client key is not a recognized PEM private key",
                    ));
                }
            }
        }
        Ok(bytes)
    }
}

/// Resolve the exact Nginx executable used by the adapter and reject a
/// writable or non-root-owned binary. The listener attestation later compares
/// `/proc/<pid>/exe` against this canonical path, not merely a process name.
#[cfg(target_os = "linux")]
fn resolve_protected_nginx_executable(program: &str) -> Result<PathBuf, AppError> {
    let requested = Path::new(program);
    let candidate = if requested.components().count() > 1 || requested.is_absolute() {
        requested.to_path_buf()
    } else {
        let mut found = None;
        for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            let path = directory.join(program);
            if path.is_file() {
                found = Some(path);
                break;
            }
        }
        found.ok_or_else(|| AppError::upstream(format!("cannot resolve Nginx executable `{program}` through PATH")))?
    };
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|error| AppError::upstream(format!("canonicalize Nginx executable {candidate:?}: {error}")))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|error| AppError::upstream(format!("inspect Nginx executable {canonical:?}: {error}")))?;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.permissions().mode() & 0o7022 != 0
        || metadata.permissions().mode() & 0o111 == 0
    {
        return Err(AppError::unsupported(
            "Nginx executable must be an executable regular root-owned file without set-id bits and not writable by group or other users",
        ));
    }
    // A root-owned executable can still be replaced through a writable
    // ancestor directory. Require the complete canonical path to remain in
    // root-owned directories that are not writable by group or other users.
    let mut parent = canonical.parent();
    while let Some(directory) = parent {
        let directory_metadata = std::fs::symlink_metadata(directory)
            .map_err(|error| AppError::upstream(format!("inspect Nginx executable directory {directory:?}: {error}")))?;
        if directory_metadata.file_type().is_symlink()
            || !directory_metadata.is_dir()
            || directory_metadata.uid() != 0
            || directory_metadata.permissions().mode() & 0o022 != 0
        {
            return Err(AppError::unsupported(
                "every directory in the Nginx executable path must be root-owned and not group/world writable",
            ));
        }
        parent = directory.parent();
    }
    Ok(canonical)
}

#[cfg(not(target_os = "linux"))]
fn resolve_protected_nginx_executable(_program: &str) -> Result<PathBuf, AppError> {
    Err(AppError::unsupported(
        "Nginx active-generation process attestation currently requires Linux /proc",
    ))
}

/// Return the socket inode only when `/proc/net/tcp` and the owning process FD
/// prove that the exact loopback listener belongs to the protected Nginx
/// executable. A response from an unrelated process occupying the reserved
/// port is not accepted as worker-generation evidence.
#[cfg(target_os = "linux")]
fn active_probe_listener_inode(
    address: SocketAddr,
    expected_executable: &Path,
) -> Result<u64, AppError> {
    use std::net::IpAddr;
    use std::os::unix::fs::MetadataExt;

    let IpAddr::V4(ip) = address.ip() else {
        return Err(AppError::unsupported("Nginx active-generation listener must use IPv4 loopback"));
    };
    if !ip.is_loopback() {
        return Err(AppError::unsupported("Nginx active-generation listener must use loopback"));
    }
    let table = std::fs::read_to_string("/proc/net/tcp")
        .map_err(|error| AppError::upstream(format!("read /proc/net/tcp for Nginx probe attestation: {error}")))?;
    let expected_address = u32::from_le_bytes(ip.octets());
    let mut matches = Vec::new();
    for line in table.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[3] != "0A" {
            continue;
        }
        let Some((address_hex, port_hex)) = fields[1].split_once(':') else { continue; };
        let (Ok(address_value), Ok(port_value), Ok(uid), Ok(inode)) = (
            u32::from_str_radix(address_hex, 16),
            u16::from_str_radix(port_hex, 16),
            fields[7].parse::<u32>(),
            fields[9].parse::<u64>(),
        ) else { continue; };
        if address_value == expected_address && port_value == address.port() {
            matches.push((inode, uid));
        }
    }
    matches.sort_unstable();
    matches.dedup();
    if matches.len() != 1 {
        return Err(AppError::upstream(format!(
            "expected one Nginx loopback listener inode, found {}",
            matches.len()
        )));
    }
    let (inode, socket_uid) = matches[0];
    let proc = std::fs::read_dir("/proc")
        .map_err(|error| AppError::upstream(format!("enumerate /proc for Nginx probe owner: {error}")))?;
    let socket_link = format!("socket:[{inode}]");
    let mut matching_processes = 0usize;
    for entry in proc {
        let entry = entry.map_err(|error| AppError::upstream(format!("read /proc entry: {error}")))?;
        let pid_name = entry.file_name();
        if pid_name.to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let process_dir = entry.path();
        let process_metadata = match std::fs::metadata(&process_dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(AppError::upstream(format!("inspect Nginx probe owner process {process_dir:?}: {error}"))),
        };
        if process_metadata.uid() != socket_uid {
            continue;
        }
        let fd_dir = process_dir.join("fd");
        let descriptors = match std::fs::read_dir(&fd_dir) {
            Ok(descriptors) => descriptors,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(AppError::upstream(format!("cannot inspect Nginx candidate process descriptors {fd_dir:?}: {error}"))),
        };
        let mut owns_socket = false;
        for descriptor in descriptors {
            let descriptor = match descriptor {
                Ok(descriptor) => descriptor,
                Err(_) => continue,
            };
            match std::fs::read_link(descriptor.path()) {
                Ok(target) if target.to_string_lossy() == socket_link => {
                    owns_socket = true;
                    break;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(AppError::upstream(format!("cannot inspect Nginx process descriptor {:?}: {error}", descriptor.path()))),
            }
        }
        if !owns_socket {
            continue;
        }
        let executable = std::fs::read_link(process_dir.join("exe"))
            .map_err(|error| AppError::upstream(format!("read Nginx listener owner executable: {error}")))?;
        if executable.to_string_lossy().ends_with(" (deleted)")
            || std::fs::canonicalize(&executable).ok().as_deref() != Some(expected_executable)
        {
            return Err(AppError::unsupported(
                "reserved Nginx probe socket is held by a process other than the attested Nginx executable",
            ));
        }
        matching_processes += 1;
    }
    if matching_processes == 0 {
        return Err(AppError::upstream(
            "could not prove that the reserved Nginx probe socket is owned by the attested Nginx executable",
        ));
    }
    Ok(inode)
}

#[cfg(not(target_os = "linux"))]
fn active_probe_listener_inode(
    _address: SocketAddr,
    _expected_executable: &Path,
) -> Result<u64, AppError> {
    Err(AppError::unsupported("Nginx active-generation process attestation requires Linux /proc"))
}

#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RemoteGenerationProbe {
    generation: u64,
    route_present: bool,
    candidate_sha256: Option<String>,
}

#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ActiveGenerationProbe {
    generation: u64,
    sha256: String,
    route_count: usize,
}

/// Query the loopback-only server embedded in each Sovereign-managed Nginx
/// config. The endpoint is served by a loaded worker, so it distinguishes an
/// accepted reload from a successful signal-delivery command.
async fn read_active_generation_probe(address: SocketAddr) -> Result<ActiveGenerationProbe, AppError> {
    if !address.ip().is_loopback() {
        return Err(AppError::unsupported("Nginx active-generation probe refuses non-loopback addresses"));
    }
    let timeout = Duration::from_secs(2);
    let mut stream = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(address))
        .await
        .map_err(|_| AppError::upstream("timed out connecting to Nginx active-generation probe"))?
        .map_err(|error| AppError::upstream(format!("Nginx active-generation probe connect failed: {error}")))?;
    tokio::time::timeout(timeout, stream.write_all(
        b"GET /__sovereign_generation HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )).await
        .map_err(|_| AppError::upstream("timed out writing Nginx active-generation probe request"))?
        .map_err(|error| AppError::upstream(format!("write Nginx active-generation probe request: {error}")))?;

    let response = tokio::time::timeout(timeout, async {
        let mut bytes = Vec::with_capacity(512);
        let mut chunk = [0u8; 512];
        loop {
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            if bytes.len() + count > 4096 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "probe response exceeds 4096 bytes"));
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        Ok::<Vec<u8>, std::io::Error>(bytes)
    }).await
        .map_err(|_| AppError::upstream("timed out reading Nginx active-generation probe"))?
        .map_err(|error| AppError::upstream(format!("read Nginx active-generation probe: {error}")))?;

    let separator = response.windows(4).position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| AppError::upstream("Nginx active-generation probe returned malformed HTTP"))?;
    let headers = std::str::from_utf8(&response[..separator])
        .map_err(|_| AppError::upstream("Nginx active-generation probe headers are not UTF-8"))?;
    let mut header_lines = headers.lines();
    let status = header_lines.next().unwrap_or_default();
    if status != "HTTP/1.1 200 OK" {
        return Err(AppError::upstream(format!("Nginx active-generation probe returned {status}")));
    }
    let mut content_length = None;
    let mut content_type_json = false;
    let mut content_type_seen = false;
    for line in header_lines {
        let (name, value) = line.split_once(':')
            .ok_or_else(|| AppError::upstream("Nginx active-generation probe returned a malformed header"))?;
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.replace(value.trim().parse::<usize>().map_err(|_| {
                AppError::upstream("Nginx active-generation probe Content-Length is malformed")
            })?).is_some() {
                return Err(AppError::upstream("Nginx active-generation probe repeated Content-Length"));
            }
        } else if name.eq_ignore_ascii_case("content-type") {
            if content_type_seen {
                return Err(AppError::upstream("Nginx active-generation probe repeated Content-Type"));
            }
            content_type_seen = true;
            content_type_json = value.trim().split(';').next().is_some_and(|value| value.eq_ignore_ascii_case("application/json"));
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(AppError::upstream("Nginx active-generation probe must not use transfer encoding"));
        }
    }
    let body = &response[separator + 4..];
    if content_length != Some(body.len()) || !content_type_json {
        return Err(AppError::upstream("Nginx active-generation probe response framing or content type is invalid"));
    }
    let probe: ActiveGenerationProbe = serde_json::from_slice(body)
        .map_err(|error| AppError::upstream(format!("parse Nginx active-generation probe JSON: {error}")))?;
    if probe.generation == 0
        || probe.sha256.len() != 64
        || !probe.sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(AppError::upstream("Nginx active-generation probe identity is invalid"));
    }
    Ok(probe)
}

/// Parse provenance emitted by [`render_conf`]. A file without this exact
/// header is externally owned and cannot be mutated by Sovereign. The body
/// digest and route count are verified before its generation is trusted.
fn parse_live_provenance(body: &str) -> Result<(u64, String, Vec<DesiredRoute>, Vec<NginxRemoteRouteRecord>, bool, bool), AppError> {
    let (header, rendered_body) = body.split_once("\n\n")
        .ok_or_else(|| AppError::unsupported("Nginx live config has no Sovereign provenance header"))?;
    let mut lines = header.lines();
    if lines.next() != Some("# Sovereign-generated nginx vhosts.") {
        return Err(AppError::unsupported("Nginx live config is not owned by Sovereign"));
    }
    let mut generation = None;
    let mut digest = None;
    let mut route_count = None;
    let mut remote_manifest_b64 = None;
    for line in lines {
        if let Some(value) = line.strip_prefix("# generation: ") {
            if generation.replace(value.parse::<u64>().map_err(|_| {
                AppError::upstream("Nginx provenance generation is malformed")
            })?).is_some() {
                return Err(AppError::upstream("Nginx provenance repeats generation"));
            }
        } else if let Some(value) = line.strip_prefix("# content_sha256: ") {
            if digest.replace(value.to_string()).is_some() {
                return Err(AppError::upstream("Nginx provenance repeats content digest"));
            }
        } else if let Some(value) = line.strip_prefix("# route_count: ") {
            if route_count.replace(value.parse::<usize>().map_err(|_| {
                AppError::upstream("Nginx provenance route count is malformed")
            })?).is_some() {
                return Err(AppError::upstream("Nginx provenance repeats route count"));
            }
        } else if let Some(value) = line.strip_prefix(REMOTE_MANIFEST_HEADER) {
            if remote_manifest_b64.replace(value.to_string()).is_some() || value.is_empty() {
                return Err(AppError::upstream("Nginx provenance repeats or empties remote route manifest"));
            }
        } else if let Some(value) = line.strip_prefix(REMOTE_MANIFEST_CONT_HEADER) {
            let encoded = remote_manifest_b64.as_mut().ok_or_else(|| {
                AppError::upstream("Nginx remote route manifest continuation precedes its header")
            })?;
            if value.is_empty() || encoded.len().saturating_add(value.len()) > MAX_REMOTE_MANIFEST_BASE64_BYTES {
                return Err(AppError::upstream("Nginx remote route manifest continuation is empty or exceeds its encoded size bound"));
            }
            encoded.push_str(value);
        }
    }
    let generation = generation.ok_or_else(|| AppError::upstream("Nginx provenance has no generation"))?;
    let digest = digest.ok_or_else(|| AppError::upstream("Nginx provenance has no content digest"))?;
    let route_count = route_count.ok_or_else(|| AppError::upstream("Nginx provenance has no route count"))?;
    let remote_manifest_supported = remote_manifest_b64.is_some();
    let remote_routes = match remote_manifest_b64 {
        Some(encoded) => {
            use base64::Engine as _;
            if encoded.len() > MAX_REMOTE_MANIFEST_BASE64_BYTES || encoded.len() % 4 != 0 {
                return Err(AppError::upstream("Nginx remote route manifest base64 length is invalid"));
            }
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)
                .map_err(|_| AppError::upstream("Nginx remote route manifest base64 is malformed"))?;
            if bytes.len() > MAX_REMOTE_MANIFEST_BYTES {
                return Err(AppError::upstream("Nginx remote route manifest exceeds 2 MiB"));
            }
            let manifest: NginxRemoteRouteManifest = serde_json::from_slice(&bytes)
                .map_err(|error| AppError::upstream(format!("parse Nginx remote route manifest: {error}")))?;
            if manifest.schema_version != 1 || manifest.routes.len() > MAX_REMOTE_ROUTE_RECORDS {
                return Err(AppError::upstream("Nginx remote route manifest version or size is invalid"));
            }
            manifest.routes
        }
        None => Vec::new(),
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(AppError::upstream("Nginx provenance content digest is not lowercase SHA-256 hex"));
    }

    let (route_body, active_probe_supported) = match rendered_body.split_once(ACTIVE_GENERATION_PROBE_MARKER) {
        Some((route_body, probe_suffix)) => {
            let actual_probe = format!("{ACTIVE_GENERATION_PROBE_MARKER}{probe_suffix}");
            let expected_probe = render_active_generation_probe(generation, &digest, route_count);
            if actual_probe != expected_probe {
                return Err(AppError::upstream("Nginx active-generation probe block does not match its provenance header"));
            }
            (route_body, true)
        }
        None => {
            // Compatibility for pre-probe Sovereign files. They remain
            // readable for a generation-increment migration, but cannot be
            // credited as active by inspect() until a new probed generation
            // has been loaded.
            if crate::render::content_sha256(rendered_body) != digest {
                return Err(AppError::upstream("legacy Nginx live config body does not match its provenance digest"));
            }
            (rendered_body, false)
        }
    };
    if active_probe_supported && crate::render::content_sha256(route_body) != digest {
        return Err(AppError::upstream("Nginx live config route body does not match its provenance digest"));
    }
    let routes = parse_routes(route_body);
    if routes.len() != route_count {
        return Err(AppError::upstream("Nginx live config route count does not match its provenance header"));
    }
    if active_probe_supported && remote_manifest_supported {
        let canonical = render_conf_with_remote_routes(&routes, &remote_routes, generation)?;
        if canonical != body {
            return Err(AppError::upstream("Nginx live config does not match its canonical typed local/remote route model"));
        }
    }
    Ok((generation, digest, routes, remote_routes, remote_manifest_supported, active_probe_supported))
}

/// Return `true` only when the exact candidate is already active on disk at
/// this generation. Generation zero is reserved for legacy bootstrap writes;
/// public reconciler calls must use a positive generation.
fn validate_candidate_generation(
    current: Option<&LiveNginxConfig>,
    requested_generation: u64,
    candidate: &str,
) -> Result<bool, AppError> {
    let current_generation = current.map_or(0, |live| live.generation);
    if requested_generation == 0 {
        if current_generation > 0 {
            return Err(AppError::unsupported(
                "Nginx bootstrap mutation cannot replace a reconciler-owned generation",
            ));
        }
        return Ok(current.is_some_and(|live| live.body == candidate));
    }
    if requested_generation < current_generation {
        return Err(AppError::Conflict(
            "Nginx route generation",
            current_generation.min(i64::MAX as u64) as i64,
        ));
    }
    if requested_generation == current_generation {
        if current.is_some_and(|live| live.body == candidate) {
            return Ok(true);
        }
        return Err(AppError::Conflict(
            "Nginx route generation content",
            current_generation.min(i64::MAX as u64) as i64,
        ));
    }
    Ok(false)
}

/// Parse nginx config for the live route census. Re-exported from render.
pub fn parse_nginx_routes(body: &str) -> Vec<RouteObservation> {
    crate::render::parse_nginx_routes(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::upstream_block_name;

    #[test]
    fn normalize_host_accepts_valid_names() {
        assert_eq!(normalize_host("app.example.com").unwrap(), "app.example.com");
        // Case is *normalized*, not rejected: DNS hostnames are
        // case-insensitive and the canonical form is lowercase.
        assert_eq!(normalize_host("APP.EXAMPLE.COM").unwrap(), "app.example.com");
        assert_eq!(normalize_host("App").unwrap(), "app");
        assert_eq!(normalize_host("*.example.com").unwrap(), "*.example.com");
        assert_eq!(normalize_host("a-b-c.example.com").unwrap(), "a-b-c.example.com");
    }

    #[test]
    fn normalize_host_rejects_invalid_names() {
        for bad in [
            "",
            " ",
            "app..example.com",
            "-example.com",
            "example-.com",
            "app@example.com",
            "app!example.com",
            "http://app.example.com",
            "app.example.com/path",
        ] {
            let err = normalize_host(bad).unwrap_err();
            assert!(matches!(err, AppError::Validation(_)), "bad `{bad}` => {err:?}");
        }
    }

    #[test]
    fn normalize_host_wildcard_only_at_apex() {
        let err = normalize_host("*.sub.example.com").unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
        let err = normalize_host("*.*.example.com").unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
        assert_eq!(normalize_host("*.example.com").unwrap(), "*.example.com");
    }

    #[test]
    fn render_conf_deterministic_and_sorted() {
        let routes = vec![
            DesiredRoute::new("b.example.com", 8081),
            DesiredRoute::new("a.example.com", 8080),
        ];
        let a = render_conf(&routes, 42).unwrap();
        let b = render_conf(&routes, 42).unwrap();
        assert_eq!(a, b, "identical inputs must produce identical bytes");
        // Hosts sorted (a before b)
        let a_pos = a.find("a.example.com").unwrap();
        let b_pos = a.find("b.example.com").unwrap();
        assert!(a_pos < b_pos);
    }

    #[test]
    fn render_conf_rejects_conflicting_ports_for_same_host() {
        let routes = vec![
            DesiredRoute::new("app.example.com", 8080),
            DesiredRoute::new("app.example.com", 8081),
        ];
        let err = render_conf(&routes, 1).unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
    }

    #[test]
    fn render_conf_rejects_zero_and_platform_reserved_ports() {
        // The render chokepoint sees every candidate, so the denylist
        // is enforced here too — not only in the trait methods.
        for bad in [0u16, 2019, 20190, 20191, 2375, 2376, 7878, 7879, 8443] {
            let routes = vec![DesiredRoute::new("app.example.com", bad)];
            let err = render_conf(&routes, 1).unwrap_err();
            assert!(
                matches!(&err, AppError::Validation(m) if m.contains("zero") || m.contains("reserved")),
                "port {bad} must be rejected, got {err:?}"
            );
        }
    }

    #[test]
    fn remote_renderer_emits_verified_mtls_and_rejects_unsafe_paths() {
        let rendered = render_remote_route_conf(
            "app.example.com",
            "10.20.30.40:9443".parse().unwrap(),
            "agent-01.fleet.internal",
            30,
            Path::new("/etc/sovereign/proxy/identities/server/7/ca.pem"),
            Path::new("/etc/sovereign/proxy/identities/server/7/client.crt"),
            Path::new("/etc/sovereign/proxy/identities/server/7/client.key"),
        ).unwrap();
        assert!(rendered.contains("proxy_pass https://sovereign_remote_"));
        assert!(rendered.contains("proxy_ssl_server_name on;"));
        assert!(rendered.contains("proxy_ssl_name agent-01.fleet.internal;"));
        assert!(rendered.contains("proxy_ssl_verify on;"));
        assert!(rendered.contains("proxy_ssl_trusted_certificate /etc/sovereign/proxy/identities/server/7/ca.pem;"));
        assert!(rendered.contains("proxy_ssl_certificate_key /etc/sovereign/proxy/identities/server/7/client.key;"));
        assert!(rendered.contains("proxy_ssl_protocols TLSv1.2 TLSv1.3;"));
        assert!(!rendered.contains("insecure_skip_verify"));

        let unsafe_path = render_remote_route_conf(
            "app.example.com",
            "10.20.30.40:9443".parse().unwrap(),
            "agent-01.fleet.internal",
            30,
            Path::new("/tmp/unsafe path/ca.pem"),
            Path::new("/tmp/client.crt"),
            Path::new("/tmp/client.key"),
        ).unwrap_err();
        assert!(matches!(unsafe_path, AppError::Validation(_)));
    }

    #[test]
    fn content_sha256_is_deterministic() {
        let h1 = content_sha256("same");
        let h2 = content_sha256("same");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn upstream_block_name_is_numeric_only() {
        assert_eq!(upstream_block_name(8080), "sovereign_app_8080");
        assert_eq!(upstream_block_name(9999), "sovereign_app_9999");
    }

    #[test]
    fn parse_routes_round_trips_rendered_config() {
        // The legacy add/remove diff path depends on reading back
        // exactly what we render — including two hosts that share an
        // upstream port.
        let routes = vec![
            DesiredRoute::new("b.example.com", 8081),
            DesiredRoute::new("a.example.com", 8080),
            DesiredRoute::new("shared.example.com", 8080),
        ];
        let conf = render_conf(&routes, 7).unwrap();
        let mut back = parse_routes(&conf);
        back.sort_by(|x, y| x.host.cmp(&y.host));
        let got: Vec<(String, u16)> =
            back.into_iter().map(|r| (r.host, r.upstream_port)).collect();
        assert_eq!(
            got,
            vec![
                ("a.example.com".to_string(), 8080),
                ("b.example.com".to_string(), 8081),
                ("shared.example.com".to_string(), 8080),
            ]
        );
    }

    #[cfg(unix)]
    fn write_remote_identity_fixture(
        identity_root: &Path,
        upstream: &RemoteUpstream,
        ca: &[u8],
        certificate: &[u8],
        key: &[u8],
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let generation_dir = identity_root
            .join(upstream.server_id.to_string())
            .join(upstream.identity_generation.to_string());
        std::fs::create_dir_all(&generation_dir).unwrap();
        for directory in [
            identity_root.to_path_buf(),
            identity_root.join(upstream.server_id.to_string()),
            generation_dir.clone(),
        ] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (name, bytes) in [
            ("ca.pem", ca),
            ("client.crt", certificate),
            ("client.key", key),
        ] {
            let path = generation_dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        generation_dir
    }

    #[cfg(unix)]
    fn remote_fixture_material() -> (RemoteUpstream, Vec<u8>, Vec<u8>, Vec<u8>) {
        use sovereign_core::domain::{AppId, DeploymentId, ServerId};

        let ca = b"-----BEGIN CERTIFICATE-----\nCAFIXTURE\n-----END CERTIFICATE-----\n".to_vec();
        let certificate = b"-----BEGIN CERTIFICATE-----\nCERTFIXTURE\n-----END CERTIFICATE-----\n".to_vec();
        let key = b"-----BEGIN PRIVATE KEY-----\nKEYFIXTURE\n-----END PRIVATE KEY-----\n".to_vec();
        let upstream = RemoteUpstream {
            app_id: AppId::generate(),
            deployment_id: DeploymentId::generate(),
            server_id: ServerId::generate(),
            address: "10.20.30.40".parse().unwrap(),
            port: 9443,
            tls_server_name: "agent-01.fleet.internal".into(),
            identity_generation: 7,
            trust_bundle_sha256: hex::encode(Sha256::digest(&ca)),
            client_certificate_sha256: hex::encode(Sha256::digest(&certificate)),
        };
        (upstream, ca, certificate, key)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_candidate_preflight_runs_nginx_test_without_mutating_live_routes() {
        use std::os::unix::fs::PermissionsExt;
        use sovereign_core::{
            domain::ProxyEngine,
            ports::{RemoteProxyCandidatePreflightPort, RemoteProxyTransaction, RemoteRouteRequest},
        };

        let temp = tempfile::tempdir().unwrap();
        let identity_root = temp.path().join("identities");
        std::fs::create_dir(&identity_root).unwrap();
        let conf_dir = temp.path().join("conf");
        std::fs::create_dir(&conf_dir).unwrap();
        let fake = temp.path().join("nginx-preflight");
        std::fs::write(
            &fake,
            "#!/bin/sh\n[ \"$1\" = \"-t\" ] || exit 8\n[ -f \"$3\" ] || exit 9\ngrep -q 'proxy_ssl_verify on;' \"$3\" || exit 10\nexit 0\n",
        ).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (upstream, ca, certificate, key) = remote_fixture_material();
        write_remote_identity_fixture(&identity_root, &upstream, &ca, &certificate, &key);
        let proxy = NginxProxy::for_testing_with_identity_root(
            fake.to_str().unwrap(), &conf_dir, &identity_root,
        );
        std::fs::write(conf_dir.join(LIVE_VHOSTS), render_conf(&[], 1).unwrap()).unwrap();
        let candidate = proxy.build_remote_candidate(&RemoteRouteRequest {
            host: "preflight.example.com".into(),
            upstream: upstream.clone(),
            timeout_secs: 30,
        }).await.unwrap();
        let transaction = RemoteProxyTransaction {
            schema_version: 1,
            operation_id: uuid::Uuid::new_v4(),
            engine: ProxyEngine::Nginx,
            generation: 1,
            expected_previous_generation: 0,
            deployment_fence: 1,
            candidate,
        };
        // The remote route is part of the same typed file model as local
        // routes. A later local reconciliation must preserve it byte-for-byte.
        let remote_record = NginxRemoteRouteRecord {
            transaction: transaction.clone(),
            active_generation: transaction.generation,
            route_present: true,
        };
        let mixed = render_conf_with_remote_routes(
            &[DesiredRoute::new("local.example.com", 8080)],
            &[remote_record.clone()],
            2,
        ).unwrap();
        let (_, _, local_routes, parsed_remote, manifest, active_probe) = parse_live_provenance(&mixed).unwrap();
        assert!(manifest && active_probe);
        assert_eq!(local_routes, vec![DesiredRoute::new("local.example.com", 8080)]);
        assert_eq!(parsed_remote, vec![remote_record.clone()]);
        let token = hex::encode(Sha256::digest(transaction.host().as_bytes()));
        assert!(mixed.contains(&format!("/__sovereign_remote_generation/{token}")));
        assert_eq!(NginxProxy::remote_probe_path(transaction.host()), format!("/__sovereign_remote_generation/{token}"));

        let next_local_reconcile = render_conf_with_remote_routes(
            &[DesiredRoute::new("another-local.example.com", 8081)],
            &parsed_remote,
            3,
        ).unwrap();
        let (_, _, next_local_routes, preserved_remote, _, _) = parse_live_provenance(&next_local_reconcile).unwrap();
        assert_eq!(next_local_routes, vec![DesiredRoute::new("another-local.example.com", 8081)]);
        assert_eq!(preserved_remote, vec![remote_record.clone()]);

        // A tombstone proves absence at a generation without re-emitting the
        // public server block. Exact and wildcard local ownership conflicts
        // are both rejected.
        let mut tombstone = remote_record.clone();
        tombstone.active_generation = 2;
        tombstone.route_present = false;
        let tombstone_conf = render_conf_with_remote_routes(&[], &[tombstone.clone()], 4).unwrap();
        assert!(!tombstone_conf.contains("server_name preflight.example.com;"));
        assert!(tombstone_conf.contains("\"route_present\":false"));
        let (_, _, _, tombstones, _, _) = parse_live_provenance(&tombstone_conf).unwrap();
        assert_eq!(tombstones, vec![tombstone]);
        assert!(render_conf_with_remote_routes(
            &[DesiredRoute::new("preflight.example.com", 8080)],
            &[remote_record.clone()], 5,
        ).is_err());
        assert!(render_conf_with_remote_routes(
            &[DesiredRoute::new("*.example.com", 8080)],
            &[remote_record], 5,
        ).is_err());

        let before = std::fs::read(conf_dir.join(LIVE_VHOSTS)).ok();
        let result = proxy.preflight_remote_candidate(&transaction).await.unwrap();
        result.validate_for(&transaction).unwrap();
        assert_eq!(result.method, RemoteProxyPreflightMethod::NginxTestHttpV1);
        assert_eq!(result.engine, ProxyEngine::Nginx);
        assert_eq!(result.candidate_sha256, transaction.candidate.config_sha256);
        assert_eq!(std::fs::read(conf_dir.join(LIVE_VHOSTS)).ok(), before);
        assert!(!conf_dir.read_dir().unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().contains("remote-proxy-preflight")
        }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_upstream_candidate_renders_mtls_without_activating_nginx() {
        use std::os::unix::fs::PermissionsExt;
        use sovereign_core::ports::RemoteRouteRequest;

        let temp = tempfile::tempdir().unwrap();
        let identity_root = temp.path().join("identities");
        std::fs::create_dir(&identity_root).unwrap();
        let conf_dir = temp.path().join("conf");
        std::fs::create_dir(&conf_dir).unwrap();
        let (upstream, ca, certificate, key) = remote_fixture_material();
        let generation_dir = write_remote_identity_fixture(
            &identity_root,
            &upstream,
            &ca,
            &certificate,
            &key,
        );
        let proxy = NginxProxy::for_testing_with_identity_root(
            "nginx-not-spawned",
            &conf_dir,
            &identity_root,
        );
        let request = RemoteRouteRequest {
            host: "app.example.com".into(),
            upstream: upstream.clone(),
            timeout_secs: 30,
        };
        let candidate = proxy.build_remote_candidate(&request).await.unwrap();
        assert_eq!(candidate.format, RemoteRouteConfigFormat::NginxHttpSnippetV1);
        assert_eq!(candidate.host, "app.example.com");
        assert_eq!(candidate.upstream, upstream);
        assert_eq!(candidate.route_id, "route-app_example_com");
        assert_eq!(candidate.config_sha256.len(), 64);
        assert_eq!(candidate.config.get("format").and_then(serde_json::Value::as_str), Some("nginx_http_snippet_v1"));

        let text = candidate.config.get("text").and_then(serde_json::Value::as_str).unwrap();
        for required in [
            "proxy_pass https://sovereign_remote_",
            "proxy_ssl_server_name on;",
            "proxy_ssl_name agent-01.fleet.internal;",
            "proxy_ssl_verify on;",
            "proxy_ssl_verify_depth 3;",
            "proxy_ssl_protocols TLSv1.2 TLSv1.3;",
            "proxy_ssl_session_reuse on;",
            "proxy_read_timeout 30s;",
        ] {
            assert!(text.contains(required), "missing `{required}` in candidate:\n{text}");
        }
        assert!(text.contains(&generation_dir.join("ca.pem").display().to_string()));
        assert!(text.contains(&generation_dir.join("client.crt").display().to_string()));
        assert!(text.contains(&generation_dir.join("client.key").display().to_string()));
        assert!(!text.contains("insecure_skip_verify"));
        assert!(!text.contains("KEYFIXTURE"));
        assert!(!serde_json::to_string(&candidate).unwrap().contains("KEYFIXTURE"));
        assert!(!conf_dir.join(LIVE_VHOSTS).exists(), "candidate construction must not mutate active config");

        let mut different_deployment = request.clone();
        different_deployment.upstream.deployment_id =
            sovereign_core::domain::DeploymentId::generate();
        let deployment_variant = proxy.build_remote_candidate(&different_deployment).await.unwrap();
        assert_ne!(candidate.config_sha256, deployment_variant.config_sha256);

        // A same-path key replacement changes the candidate digest even when
        // the host identity generation was not advanced by the fixture.
        let key_path = generation_dir.join("client.key");
        let rotated_key = b"-----BEGIN PRIVATE KEY-----\nROTATED\n-----END PRIVATE KEY-----\n";
        std::fs::write(&key_path, rotated_key).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let rotated = proxy.build_remote_candidate(&request).await.unwrap();
        assert_ne!(candidate.config_sha256, rotated.config_sha256);
        assert!(!serde_json::to_string(&rotated).unwrap().contains("ROTATED"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_upstream_candidate_fails_closed_on_identity_tampering() {
        use std::os::unix::fs::PermissionsExt;
        use sovereign_core::ports::RemoteRouteRequest;

        let temp = tempfile::tempdir().unwrap();
        let identity_root = temp.path().join("identities");
        std::fs::create_dir(&identity_root).unwrap();
        let conf_dir = temp.path().join("conf");
        std::fs::create_dir(&conf_dir).unwrap();
        let (upstream, ca, certificate, key) = remote_fixture_material();
        let generation_dir = write_remote_identity_fixture(&identity_root, &upstream, &ca, &certificate, &key);
        let proxy = NginxProxy::for_testing_with_identity_root("nginx-not-spawned", &conf_dir, &identity_root);
        let request = RemoteRouteRequest {
            host: "app.example.com".into(),
            upstream: upstream.clone(),
            timeout_secs: 30,
        };

        let key_path = generation_dir.join("client.key");
        std::fs::remove_file(&key_path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &key_path).unwrap();
        assert!(matches!(proxy.build_remote_candidate(&request).await, Err(AppError::Validation(_))));

        std::fs::remove_file(&key_path).unwrap();
        std::fs::write(&key_path, &key).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(proxy.build_remote_candidate(&request).await, Err(AppError::Validation(_))));
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(proxy.build_remote_candidate(&request).await, Err(AppError::Validation(_))));

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let hardlink_path = generation_dir.join("client-key-hardlink");
        std::fs::hard_link(&key_path, &hardlink_path).unwrap();
        assert!(matches!(proxy.build_remote_candidate(&request).await, Err(AppError::Validation(_))));
        std::fs::remove_file(&hardlink_path).unwrap();

        let mut wrong_fingerprint = request.clone();
        wrong_fingerprint.upstream.trust_bundle_sha256 = "c".repeat(64);
        assert!(matches!(proxy.build_remote_candidate(&wrong_fingerprint).await, Err(AppError::Validation(_))));
        wrong_fingerprint.upstream = request.upstream.clone();
        wrong_fingerprint.upstream.client_certificate_sha256 = "d".repeat(64);
        assert!(matches!(proxy.build_remote_candidate(&wrong_fingerprint).await, Err(AppError::Validation(_))));

        std::fs::set_permissions(&identity_root, std::fs::Permissions::from_mode(0o2700)).unwrap();
        assert!(matches!(proxy.build_remote_candidate(&request).await, Err(AppError::Validation(_))));
    }

    #[tokio::test]
    async fn remove_route_on_a_fresh_box_is_a_silent_noop() {
        // No live file => the host cannot be in it. Success without
        // touching (or spawning) nginx.
        let dir = tempfile::tempdir().expect("tempdir");
        let proxy = NginxProxy::for_testing("nginx-not-spawned", dir.path());
        proxy.remove_route("app.example.com").await.expect("noop");
        assert!(!dir.path().join(LIVE_VHOSTS).exists());
    }

    #[tokio::test]
    async fn legacy_methods_validate_before_any_io() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proxy = NginxProxy::for_testing("nginx-not-spawned", dir.path());

        // Reserved upstream port: rejected by the guard, not by IO.
        let err = proxy.add_route("app.example.com", 2019).await.unwrap_err();
        assert!(
            matches!(&err, AppError::Validation(m) if m.contains("reserved")),
            "got {err:?}"
        );
        // Malformed host: rejected pre-IO.
        let err = proxy.remove_route("app example.com").await.unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "got {err:?}");
        assert!(!dir.path().join(LIVE_VHOSTS).exists());
    }

    #[test]
    fn live_nginx_provenance_checks_generation_digest_and_route_count() {
        let routes = [DesiredRoute::new("app.example.com", 8080)];
        let rendered = render_conf(&routes, 9).unwrap();
        let (generation, _digest, parsed, remote_routes, manifest_supported, probe_supported) = parse_live_provenance(&rendered).unwrap();
        assert!(remote_routes.is_empty());
        assert!(manifest_supported);
        assert_eq!(generation, 9);
        assert_eq!(parsed, routes.to_vec());
        assert!(probe_supported);

        let corrupt = rendered.replace("127.0.0.1:8080", "127.0.0.1:8081");
        assert!(parse_live_provenance(&corrupt).is_err());
        assert!(parse_live_provenance("server { listen 80; }\n").is_err());
        let bad_count = rendered.replace("# route_count: 1", "# route_count: 2");
        assert!(parse_live_provenance(&bad_count).is_err());
    }

    #[test]
    fn active_generation_probe_is_embedded_and_bound_to_provenance() {
        let routes = [DesiredRoute::new("probe.example.com", 8090)];
        let rendered = render_conf(&routes, 11).unwrap();
        assert!(rendered.contains("listen 127.0.0.1:20190 default_server;"));
        assert!(rendered.contains("location = /__sovereign_generation"));
        let (_, _, parsed, remote_routes, manifest_supported, supported) = parse_live_provenance(&rendered).unwrap();
        assert!(remote_routes.is_empty());
        assert!(manifest_supported);
        assert!(supported);
        assert_eq!(parsed, routes.to_vec());
        assert_eq!(parse_nginx_routes(&rendered).len(), 1, "control probe must not appear as an application route");

        let forged = rendered.replace("\"generation\":11", "\"generation\":10");
        assert!(parse_live_provenance(&forged).is_err());
    }

    #[test]
    fn pre_probe_generated_file_is_parseable_but_marked_unverifiable() {
        let routes = [DesiredRoute::new("legacy.example.com", 8088)];
        let current = render_conf(&routes, 3).unwrap();
        let (_, rendered_body) = current.split_once("\n\n").unwrap();
        let (route_body, _) = rendered_body.split_once(ACTIVE_GENERATION_PROBE_MARKER).unwrap();
        let header = current.split_once("\n\n").unwrap().0;
        let legacy = format!("{header}\n\n{route_body}");
        let (generation, _digest, parsed, remote_routes, manifest_supported, active_probe_supported) = parse_live_provenance(&legacy).unwrap();
        assert!(remote_routes.is_empty());
        assert!(!manifest_supported);
        assert_eq!(generation, 3);
        assert_eq!(parsed, routes.to_vec());
        assert!(!active_probe_supported);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn active_generation_probe_requires_exact_worker_receipt() {
        use tokio::net::TcpListener;

        let routes = [DesiredRoute::new("probe.example.com", 8090)];
        let rendered = render_conf(&routes, 12).unwrap();
        let (generation, content_sha256, routes, remote_routes, remote_manifest_supported, active_probe_supported) = parse_live_provenance(&rendered).unwrap();
        let expected = LiveNginxConfig {
            body: rendered,
            generation,
            content_sha256: content_sha256.clone(),
            routes,
            remote_routes,
            remote_manifest_supported,
            active_probe_supported,
        };

        let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let address = listener.local_addr().unwrap();
        let listener_task = listener.clone();
        let body = format!(
            "{{\"generation\":{generation},\"sha256\":\"{content_sha256}\",\"route_count\":1}}"
        );
        tokio::spawn(async move {
            let (mut stream, _) = listener_task.accept().await.unwrap();
            let mut request = [0u8; 256];
            let _ = stream.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let mut proxy = NginxProxy::for_testing("nginx-not-spawned", Path::new("/tmp/unused"));
        proxy.active_probe_addr = Some(address);
        proxy.expected_executable = Some(std::env::current_exe().unwrap());
        proxy.verify_active_generation(&expected).await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn active_generation_probe_rejects_stale_worker_receipt() {
        use tokio::net::TcpListener;

        let routes = [DesiredRoute::new("probe.example.com", 8091)];
        let rendered = render_conf(&routes, 13).unwrap();
        let (generation, content_sha256, routes, remote_routes, remote_manifest_supported, active_probe_supported) = parse_live_provenance(&rendered).unwrap();
        let expected = LiveNginxConfig {
            body: rendered,
            generation,
            content_sha256,
            routes,
            remote_routes,
            remote_manifest_supported,
            active_probe_supported,
        };

        let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let address = listener.local_addr().unwrap();
        let listener_task = listener.clone();
        tokio::spawn(async move {
            let (mut stream, _) = listener_task.accept().await.unwrap();
            let mut request = [0u8; 256];
            let _ = stream.read(&mut request).await;
            let body = "{\"generation\":12,\"sha256\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"route_count\":1}";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let mut proxy = NginxProxy::for_testing("nginx-not-spawned", Path::new("/tmp/unused"));
        proxy.active_probe_addr = Some(address);
        proxy.expected_executable = Some(std::env::current_exe().unwrap());
        assert!(proxy.verify_active_generation(&expected).await.is_err());
    }

    #[test]
    fn nginx_generation_fence_rejects_stale_and_same_generation_divergence() {
        let old_routes = [DesiredRoute::new("app.example.com", 8080)];
        let old_body = render_conf(&old_routes, 8).unwrap();
        let (generation, content_sha256, routes, remote_routes, remote_manifest_supported, active_probe_supported) = parse_live_provenance(&old_body).unwrap();
        let current = LiveNginxConfig {
            body: old_body.clone(),
            generation,
            content_sha256,
            routes,
            remote_routes,
            remote_manifest_supported,
            active_probe_supported,
        };

        assert!(validate_candidate_generation(Some(&current), 8, &old_body).unwrap());
        assert!(matches!(
            validate_candidate_generation(Some(&current), 7, &old_body),
            Err(AppError::Conflict("Nginx route generation", 8))
        ));
        let divergent = render_conf(&[DesiredRoute::new("app.example.com", 8081)], 8).unwrap();
        assert!(matches!(
            validate_candidate_generation(Some(&current), 8, &divergent),
            Err(AppError::Conflict("Nginx route generation content", 8))
        ));
        assert!(!validate_candidate_generation(Some(&current), 9, &divergent).unwrap());
        assert!(matches!(
            validate_candidate_generation(Some(&current), 0, &old_body),
            Err(AppError::Unsupported(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn nginx_proxy_mutation_lock_is_exclusive_between_instances() {
        let dir = tempfile::tempdir().unwrap();
        let first = NginxProxy::for_testing("nginx-not-spawned", dir.path());
        let second = NginxProxy::for_testing("nginx-not-spawned", dir.path());
        let lock = first.acquire_mutation_lock().unwrap();
        assert!(matches!(
            second.acquire_mutation_lock(),
            Err(AppError::Conflict("Nginx proxy configuration lock", 0))
        ));
        drop(lock);
        assert!(second.acquire_mutation_lock().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn nginx_shared_inspection_locks_exclude_writers_but_allow_readers() {
        let dir = tempfile::tempdir().unwrap();
        let first = NginxProxy::for_testing("nginx-not-spawned", dir.path());
        let second = NginxProxy::for_testing("nginx-not-spawned", dir.path());
        let reader_one = first.acquire_inspection_lock().unwrap();
        let _reader_two = second.acquire_inspection_lock().unwrap();
        assert!(matches!(
            second.acquire_mutation_lock(),
            Err(AppError::Conflict("Nginx proxy configuration lock", 0))
        ));
        drop(reader_one);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nginx_reconciler_generation_takes_over_and_fences_legacy_methods() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("nginx-success");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let conf_dir = dir.path().join("conf");
        std::fs::create_dir(&conf_dir).unwrap();
        let proxy = NginxProxy::for_testing(fake.to_str().unwrap(), &conf_dir);
        let generation_one = [DesiredRoute::new("app.example.com", 8080)];
        proxy.apply_candidate(4, &generation_one).await.unwrap();

        let error = proxy.add_route("other.example.com", 8081).await.unwrap_err();
        assert!(matches!(error, AppError::Unsupported(_)));
        let error = proxy.remove_route("app.example.com").await.unwrap_err();
        assert!(matches!(error, AppError::Unsupported(_)));

        assert!(proxy.apply_candidate(4, &generation_one).await.is_ok());
        let divergent = [DesiredRoute::new("app.example.com", 8081)];
        assert!(matches!(
            proxy.apply_candidate(4, &divergent).await,
            Err(AppError::Conflict("Nginx route generation content", 4))
        ));
        proxy.apply_candidate(5, &divergent).await.unwrap();
        let active = proxy.read_live_config().await.unwrap().unwrap();
        assert_eq!(active.generation, 5);
        assert_eq!(active.routes[0].upstream_port, 8081);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nginx_failed_reload_restores_previous_file_and_reloads_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let conf_dir = dir.path().join("conf");
        std::fs::create_dir(&conf_dir).unwrap();
        let fail_once = dir.path().join("fail-next-reload");
        let fake = dir.path().join("nginx-fake");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-s\" ] && [ -f '{}' ]; then rm '{}'; echo simulated >&2; exit 1; fi\nexit 0\n",
            fail_once.display(), fail_once.display()
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let proxy = NginxProxy::for_testing(fake.to_str().unwrap(), &conf_dir);
        let old = [DesiredRoute::new("app.example.com", 8080)];
        proxy.apply_candidate(1, &old).await.unwrap();
        let previous = std::fs::read_to_string(conf_dir.join(LIVE_VHOSTS)).unwrap();

        std::fs::write(&fail_once, "fail").unwrap();
        let next = [DesiredRoute::new("app.example.com", 8081)];
        assert!(proxy.apply_candidate(2, &next).await.is_err());
        let restored = std::fs::read_to_string(conf_dir.join(LIVE_VHOSTS)).unwrap();
        assert_eq!(restored, previous);
        assert_eq!(proxy.read_live_config().await.unwrap().unwrap().generation, 1);
    }
}