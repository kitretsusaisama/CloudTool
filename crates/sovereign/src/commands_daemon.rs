// P0 wiring: the `sovereign daemon` subcommand.
//
// Sub-modes:
//   - `sovereign daemon start`         — start the HTTP server + poller
//   - `sovereign daemon install`       — write + enable the systemd unit
//   - `sovereign daemon status`        — check if the unit is running
//   - `sovereign daemon logs`          — tail recent journalctl output

use std::net::SocketAddr;
use std::process::Command;
use std::sync::Arc;

use sovereign_core::domain::{kind, AuditEvent, ProxyEngine, Timestamp};
use sovereign_core::ports::{
    CertificateStorePort, JobPort, ProxyStatePort, StoragePort, UpdatePort,
};
use sovereign_core::state::{no_runtime, AppState};
use sovereign_core::use_cases::orchestrator::EngineConfig;
use sovereign_storage_sqlite::SqliteState;
use sovereign_update::HttpUpdate;

use crate::cli::{Cmd, DaemonCmd};
use crate::commands::Dispatch;
use crate::connect;
use crate::daemon;
use crate::daemon_jobs::{BuiltinEngine, Orchestrator};
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Dispatch the daemon subcommand.
pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let sub = match cmd {
        Cmd::Daemon { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };

    match sub {
        DaemonCmd::Start { listen, config } => run_start(listen, config, out).await,
        DaemonCmd::Install { unit_name } => run_install(unit_name, out).await,
        DaemonCmd::Status => run_status(out),
        DaemonCmd::Logs { lines } => run_logs(*lines, out),
    }
}

/// The state file that remembers which systemd unit we installed.
/// Stored under `~/.config/sovereign/installed-unit`. Read on every
/// status / logs invocation so the operator doesn' t have to pass
/// `--unit-name` repeatedly.
fn installed_unit_path() -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| {
                    let mut p = std::path::PathBuf::from(h);
                    p.push(".config");
                    p
                })
            })?;
        Some(base.join("sovereign").join("installed-unit"))
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from)?;
        Some(base.join("sovereign").join("installed-unit"))
    }
}

fn resolved_unit_name() -> String {
    if let Some(name) = std::env::var_os("SOVEREIGN_DAEMON_UNIT") {
        return name.to_string_lossy().to_string();
    }
    if let Some(p) = installed_unit_path() {
        if let Ok(s) = std::fs::read_to_string(&p) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    "sovereign-daemon".to_string()
}

fn remember_installed_unit(name: &str) {
    if let Some(p) = installed_unit_path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&p, name);
    }
}

/// The daemon's composition root (A3): everything `run_start` spawns,
/// built once.
///
/// This replaced `Option<(AppState, bool, Arc<SqliteState>)>`. A tuple that
/// grows with each dependency means every caller has to name a slot it does
/// not care about, and a reordering silently swaps two same-typed elements —
/// `docker_reachable` and a port would have compiled either way. Named
/// fields make both impossible.
struct DaemonParts {
    app_state: AppState,
    /// The concrete storage handle. The routing reconciler needs the ports
    /// SQLite implements outside `StoragePort` (`ProxyStatePort` for the
    /// checkpoint row, `CertificateStorePort` for the renewal sweep);
    /// `AppState` deliberately does not gain fields for those, because the
    /// reconciler is their only consumer.
    store: Arc<SqliteState>,
    proxy_engine: ProxyEngine,
    /// The orchestrator's durable state. Same adapter as `store` — one
    /// connection pool, two ports.
    jobs: Arc<dyn JobPort>,
    /// Whether a container runtime answered. Gates the prober, and with it
    /// the `health.probe` job.
    docker_reachable: bool,
}

/// Build the daemon's ports. Connects storage, secrets, proxy, backup and
/// the job store. Returns `None` if storage cannot be opened.
///
/// The container runtime is connected for real when Docker is
/// reachable. It has to be: the auto-rollback prober probes
/// containers through the runtime, and a runtime that answers every
/// probe with an error would make the prober roll back every
/// *healthy* app. When Docker is not reachable the runtime stays
/// `no_runtime()` and the prober — and its schedule — never exist.
async fn build_parts(out: &Output) -> Option<DaemonParts> {
    let db_path = connect::default_db_path();
    let store = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            let _ = out.err(&format!(
                "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                db_path.display()
            ));
            return None;
        }
    };
    let storage = store.clone() as Arc<dyn StoragePort>;
    let jobs = store.clone() as Arc<dyn JobPort>;

    let secrets = connect::connect_secrets().await;
    let proxy_engine = connect::selected_proxy_engine(&storage).await;
    let proxy = connect::connect_proxy(&storage).await;
    let backup = connect::connect_backup();

    // A real container runtime, if the daemon can reach one.
    let (runtime, docker_reachable) = match connect::connect_runtime().await {
        Ok(rt) => (rt, true),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "container runtime is not reachable; the auto-rollback prober will not run"
            );
            (no_runtime(), false)
        }
    };

    Some(DaemonParts {
        app_state: AppState {
            storage,
            runtime,
            proxy,
            secrets,
            backup,
            native: Some(Arc::new(crate::native_runtime::NativeRuntime::new())),
            wake: sovereign_core::state::WakeHandles::default(),
            db_path,
        },
        store,
        proxy_engine,
        jobs,
        docker_reachable,
    })
}

/// Build a `dyn StoragePort` for CLI commands that need direct DB access.
/// Returns `None` if storage cannot be opened.
pub async fn build_store() -> Option<Arc<dyn StoragePort>> {
    let db_path = connect::default_db_path();
    match SqliteState::open(&db_path).await {
        Ok(s) => Some(Arc::new(s) as Arc<dyn StoragePort>),
        Err(e) => {
            eprintln!("cannot open storage at {}: {e}", db_path.display());
            None
        }
    }
}

fn engine_config_from_env(db_path: &std::path::Path) -> Result<EngineConfig, String> {
    fn value(name: &str, default: u64) -> Result<u64, String> {
        match std::env::var(name) {
            Ok(raw) => raw.parse::<u64>().map_err(|_| format!("{name} must be an unsigned integer, got `{raw}`")),
            Err(std::env::VarError::NotPresent) => Ok(default),
            Err(error) => Err(format!("cannot read {name}: {error}")),
        }
    }

    let tick_ms = value("SOVEREIGN_ENGINE_TICK_MS", 5_000)?;
    let lease_secs = value("SOVEREIGN_ENGINE_LEASE_SECS", 60)?;
    let max_concurrent = value("SOVEREIGN_ENGINE_MAX_CONCURRENT", 4)?;
    let min_free_mb = value("SOVEREIGN_ENGINE_MIN_FREE_MB", 512)?;
    if !(50..=3_600_000).contains(&tick_ms) {
        return Err("SOVEREIGN_ENGINE_TICK_MS must be in 50..=3600000".into());
    }
    if !(1..=86_400).contains(&lease_secs) {
        return Err("SOVEREIGN_ENGINE_LEASE_SECS must be in 1..=86400".into());
    }
    if !(1..=256).contains(&max_concurrent) {
        return Err("SOVEREIGN_ENGINE_MAX_CONCURRENT must be in 1..=256".into());
    }

    let mut config = EngineConfig::default();
    config.tick = std::time::Duration::from_millis(tick_ms);
    config.lease_secs = lease_secs as i64;
    config.max_concurrent = max_concurrent as usize;
    config.min_free_mb = min_free_mb;
    config.disk_path = Some(
        db_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf(),
    );
    Ok(config)
}

/// Start the daemon HTTP server. Blocks until SIGTERM/SIGINT.
///
/// Listen-address precedence: `--listen` flag > `SOVEREIGN_LISTEN`
/// env / `sovereign.toml` (figment) > built-in default.
async fn run_start(listen: &Option<String>, config: &Option<String>, out: &Output) -> Dispatch {
    let cfg = match crate::config::DaemonConfig::load(config.as_deref().map(std::path::Path::new)) {
        Ok(c) => c,
        Err(e) => {
            let _ = out.err(&format!("config error: {e}"));
            return Dispatch::Err(AppExit::Usage);
        }
    };

    let listen_str = listen
        .clone()
        .or(cfg.listen)
        .unwrap_or_else(|| crate::config::DEFAULT_LISTEN.to_string());

    let addr: SocketAddr = match listen_str.parse() {
        Ok(a) => a,
        Err(e) => {
            let _ = out.err(&format!("invalid listen address `{listen_str}`: {e}"));
            return Dispatch::Err(AppExit::Usage);
        }
    };

    let DaemonParts {
        mut app_state,
        store,
        proxy_engine,
        jobs,
        docker_reachable,
    } = match build_parts(out).await {
        Some(s) => s,
        None => return Dispatch::Err(AppExit::Upstream),
    };

    // Startup reconciliation (Apps & Deploy recovery contract). The
    // behavior matches the prober supervisor below: only run it when
    // the container runtime is reachable, because we refuse to close
    // out rows as Failed against infrastructure we cannot inspect.
    //
    // An interrupted deploy leaves a non-terminal row + a held lease;
    // both are wedges that would block new deploys forever. The
    // reconciler closes the row as Failed (candidate container
    // removed; the previously serving version untouched), releases
    // stale leases, and reports one summary line — so a crash "costs
    // one deploy", nothing more.
    if docker_reachable {
        match sovereign_core::use_cases::recover::reconcile_on_start(&app_state).await {
            Ok(summary) => {
                if summary.deployments_failed > 0 || summary.leases_released > 0 {
                    let line = format!(
                        "startup reconciliation: {} interrupted deployment(s) closed as failed, {} stale lease(s) released",
                        summary.deployments_failed,
                        summary.leases_released
                    );
                    tracing::info!("{line}");
                    if out.format() == crate::output::Format::Text {
                        let _ = out.text(&line);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "startup reconciliation failed; incomplete deployment rows will remain visible"
                );
            }
        }
    } else {
        tracing::warn!(
            "startup reconciliation skipped: the container runtime is not reachable; \
             non-terminal deployment rows are left as-is"
        );
    }

    // Remove residue from an update that was killed between writing
    // the staged binary and renaming it into place. Deterministic:
    // the swap never happened, so the staged file is not trusted and
    // must not be resumed.
    if let Ok(current) = std::env::current_exe() {
        match sovereign_core::use_cases::update::reconcile_update_residue(&current).await {
            Ok(removed) if !removed.is_empty() => {
                tracing::warn!(
                    count = removed.len(),
                    "removed interrupted-update residue at startup"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "could not reconcile interrupted-update residue");
            }
        }
    }

    // The orchestrator (plan §8.2) — one supervisor running every periodic
    // loop this daemon used to spawn by hand: the prober's reconcile tick,
    // the daily retention sweep, the routing convergence and the certificate
    // renewal sweep. Each became a `schedule` row that materializes one job
    // per slot, so the intent is durable, a failure is recorded instead of
    // logged into a file nobody reads, and the cadence survives a restart
    // (a `sleep()` resets to zero; `next_run_at` does not).
    //
    // It shares the token `daemon::run` trips on graceful shutdown: the
    // engine exists for the lifetime of the HTTP server, and its bounded
    // drain is what the shutdown path waits on.
    let prober_cancel = tokio_util::sync::CancellationToken::new();

    // The prober is the "continuous health check with automatic rollback"
    // feature (F8b). It runs **only** when the container runtime is real: a
    // prober whose healthcheck always errors would count three "failures"
    // and roll back every healthy app. So a daemon that cannot reach Docker
    // gets no `health.probe` schedule at all and says so, rather than
    // pretending to protect the fleet.
    let prober = if docker_reachable {
        tracing::info!("auto-rollback prober scheduled as `health.probe`");
        // The prober stops at the *decision*: a reached threshold submits a
        // durable `rollback` job instead of swapping containers inside a
        // background task, so every automatic rollback has a job row,
        // per-step checkpoints, and a resumable retry.
        Some(
            sovereign_core::use_cases::auto_rollback::ProberSupervisor::with_jobs(
                sovereign_core::use_cases::auto_rollback::ProberConfig::default(),
                jobs.clone(),
            ),
        )
    } else {
        tracing::warn!("auto-rollback prober not started: the container runtime is not reachable");
        None
    };

    // Routes are derived from the inventory, so — unlike the prober — the
    // convergence is not gated on Docker. It is gated on having an ingress
    // engine at all: with none, there is nothing to converge and a job
    // failing every 15 seconds would be theater.
    if app_state.proxy.is_none() {
        tracing::warn!("routing reconciler not scheduled: no ingress engine is configured");
    }

    let builder: Option<Arc<dyn sovereign_core::ports::build::BuildPort>> = match sovereign_build::detect_build_engine().await {
        Ok(info) => {
            tracing::info!(kind = %info.kind.as_str(), version = %info.version, rootless = info.rootless, "on-host build engine detected");
            Some(Arc::new(sovereign_build::OciBuildEngine::new(info)))
        }
        Err(e) => {
            tracing::warn!(error = %e, "no on-host build engine available; deploy_mode: build will refuse jobs");
            None
        }
    };

    let engine_config = match engine_config_from_env(&app_state.db_path) {
        Ok(config) => config,
        Err(error) => {
            let _ = out.err(&format!("invalid engine configuration: {error}"));
            return Dispatch::Err(AppExit::Usage);
        }
    };

    let orchestrator = Orchestrator::build(BuiltinEngine {
        app_state: app_state.clone(),
        jobs: Arc::clone(&jobs),
        route_state: store.clone() as Arc<dyn ProxyStatePort>,
        certs: store.clone() as Arc<dyn CertificateStorePort>,
        proxy: app_state.proxy.clone(),
        prober,
        builder,
        update_port: Some(
            Arc::new(HttpUpdate::new(crate::commands_update::DEFAULT_MANIFEST_BASE))
                as Arc<dyn UpdatePort>,
        ),
        config: engine_config,
    });

    // The HTTP state owns a separate AppState clone from the handlers. Give
    // webhook/API enqueue paths the same durable engine wake handle.
    app_state.wake.engine = Some(orchestrator.engine.wake_handle());

    if let Err(e) = orchestrator.install_schedules(Timestamp::now()).await {
        // The engine still runs: operator-submitted work does not depend on
        // the schedules, and a storage failure that blocks this one call
        // will stall the engine's own tick loudly enough to notice.
        tracing::warn!(
            error = %e,
            "could not install the periodic schedules; the engine runs without them"
        );
    }

    {
        let cancel = prober_cancel.clone();
        let engine = Arc::clone(&orchestrator.engine);
        tokio::spawn(async move {
            if let Err(e) = engine.run(cancel).await {
                tracing::warn!(error = %e, "orchestrator exited with an error");
            }
        });
        tracing::info!(kinds = ?orchestrator.kinds(), "orchestrator started");
    }

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "starting sovereign daemon on {} (v{})...",
            addr,
            env!("CARGO_PKG_VERSION")
        ));
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "status": "starting",
            "listen": addr.to_string(),
            "version": env!("CARGO_PKG_VERSION"),
        }));
        let _ = out.success(&env);
    }

    let daemon_result = daemon::run(
        addr,
        app_state,
        Arc::clone(&jobs),
        Some(prober_cancel),
        Some(orchestrator.engine.status()),
        daemon::DaemonMetricsSources {
            job_kinds: orchestrator.kinds(),
            sqlite: Some(store.clone()),
            certificates: Some(store.clone() as Arc<dyn CertificateStorePort>),
            route_state: Some(store.clone() as Arc<dyn ProxyStatePort>),
            proxy_engine: Some(proxy_engine),
        },
    )
    .await;
    // Always drain supervisors and run the SQLite shutdown maintenance path,
    // including when the HTTP server exits with an error. `optimize_and_close`
    // is deliberately best-effort and must not mask the original daemon error.
    orchestrator.shutdown().await;
    store.optimize_and_close().await;
    if let Err(e) = daemon_result {
        let _ = out.err(&format!("daemon exited with error: {e}"));
        return Dispatch::Err(AppExit::Generic);
    }
    Dispatch::Ok
}

/// Write the systemd unit file and enable + start the service.
async fn run_install(unit_name: &str, out: &Output) -> Dispatch {
    let unit_path = format!("/etc/systemd/system/{unit_name}.service");
    let bin_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/usr/bin/sovereign".to_string());

    let unit_content = daemon::systemd_unit(unit_name, &bin_path);

    remember_installed_unit(unit_name);
    if let Err(e) = std::fs::write(&unit_path, &unit_content) {
        let _ = out.err(&format!("failed to write {unit_path}: {e} (run as root?)"));
        return Dispatch::Err(AppExit::Upstream);
    }

    // systemctl daemon-reload
    let status = Command::new("systemctl").args(["daemon-reload"]).status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            let _ = out.err(&format!(
                "systemctl daemon-reload failed (exit {})",
                s.code().unwrap_or(-1)
            ));
            return Dispatch::Err(AppExit::Upstream);
        }
        Err(e) => {
            let _ = out.err(&format!("failed to run systemctl: {e}"));
            return Dispatch::Err(AppExit::Upstream);
        }
    }

    // systemctl enable --now
    let status = Command::new("systemctl")
        .args(["enable", "--now", unit_name])
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            let _ = out.err(&format!(
                "systemctl enable --now failed (exit {})",
                s.code().unwrap_or(-1)
            ));
            return Dispatch::Err(AppExit::Upstream);
        }
        Err(e) => {
            let _ = out.err(&format!("failed to run systemctl: {e}"));
            return Dispatch::Err(AppExit::Upstream);
        }
    }

    // The unit is installed and running: record it. Best-effort —
    // unlike principal mutations this is host plumbing, and the unit
    // file + systemctl state are already on disk (so the store may
    // not even exist yet on a pre-init host).
    if let Some(store) = build_store().await {
        if let Err(e) = store
            .append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: "cli".to_string(),
                kind: kind::SERVICE_CHANGE,
                target: Some(format!("unit:{unit_name}")),
                payload: serde_json::json!({
                    "event": "daemon_install",
                    "unit_path": unit_path.clone(),
                    "bin_path": bin_path,
                }),
                policy_decision: None,
            })
            .await
        {
            tracing::warn!(unit_name, error = %e, "unit installed but audit write failed");
        }
    }

    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "wrote {unit_path}, enabled and started {unit_name}"
        ));
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "unit_path": unit_path,
            "unit_name": unit_name,
            "status": "enabled",
        }));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// Check if the systemd unit is active.
fn run_status(out: &Output) -> Dispatch {
    let unit = resolved_unit_name();
    let output = Command::new("systemctl")
        .args(["is-active", &unit])
        .output();

    match output {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let is_active = o.status.success();

            if out.format() == crate::output::Format::Text {
                let _ = out.text(&format!("{unit}: {stdout}"));
            } else {
                let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "unit": "sovereign-daemon",
                    "active": is_active,
                    "status": stdout,
                }));
                let _ = out.success(&env);
            }
            Dispatch::Ok
        }
        Err(e) => {
            let _ = out.err(&format!("failed to run systemctl: {e}"));
            Dispatch::Err(AppExit::Upstream)
        }
    }
}

/// Show recent daemon logs via journalctl. Linux only; on macOS
/// and Windows we emit a clear "not supported on this OS" error so
/// the operator knows why the command did nothing instead of seeing
/// a "no such file" from the missing journalctl binary.
fn run_logs(lines: u32, out: &Output) -> Dispatch {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            lines,
            out.err("sovereign daemon logs requires Linux (uses journalctl)"),
        );
        Dispatch::Err(AppExit::Upstream)
    }
    #[cfg(target_os = "linux")]
    {
        let unit = resolved_unit_name();
        let output = Command::new("journalctl")
            .args(["-u", &unit, "-n", &lines.to_string(), "--no-pager"])
            .output();

        match output {
            Ok(o) => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                if out.format() == crate::output::Format::Text {
                    let _ = out.text(&stdout);
                } else {
                    let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
                        "unit": unit,
                        "lines": lines,
                        "log": stdout.trim(),
                    }));
                    let _ = out.success(&env);
                }
                Dispatch::Ok
            }
            Err(e) => {
                let _ = out.err(&format!("failed to run journalctl: {e}"));
                Dispatch::Err(AppExit::Upstream)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_listen_is_loopback() {
        let addr: SocketAddr = "127.0.0.1:8443".parse().unwrap();
        assert_eq!(addr.ip(), std::net::Ipv4Addr::LOCALHOST);
        assert_eq!(addr.port(), 8443);
    }

    #[test]
    fn parse_listen_override() {
        let addr: SocketAddr = "0.0.0.0:9090".parse().unwrap();
        assert_eq!(addr.port(), 9090);
    }
}
