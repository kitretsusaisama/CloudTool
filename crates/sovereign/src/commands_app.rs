//! `sovereign app` — app registration for the local control plane.
//!
//! Every consumer of an app does a name lookup in the local SQLite
//! database first: `sovereign deploy --app <NAME>`, `sovereign status`,
//! the dashboard, the TUI, and the webhook all call
//! `get_app_by_name` before anything else. This module owns that row's
//! creation and is shared by both CLI surfaces that promise it:
//!
//! * `sovereign app create` — explicit registration (the web UI's
//!   empty-state hint points here), and
//! * `sovereign init` — registers the app it scaffolds, so the
//!   "Run `sovereign init` to create one" hints in `deploy`/`status`
//!   are actually true. See [`register_app`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sovereign_core::domain::{AppEnv, AppId, AppUpdate, DeployMode, NewApp, SecretStatus};
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use tracing::{info, instrument};

use crate::app_yaml::AppConfig;
use crate::cli::{AppCmd, SetArgs};
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// What [`register_app`] does when the name is already taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnExists {
    /// Return [`RegisterError::AlreadyExists`]. `app create` is an
    /// explicit create and must not clobber an existing row.
    Reject,
    /// Refresh the stored `config_yaml`/`health_path` from the file
    /// the caller just wrote. Used by `init --force`, which rewrites
    /// `app.yaml` — the row must not drift from disk.
    Refresh,
}

/// The outcome of a successful [`register_app`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    /// A new row was inserted.
    Created(AppId),
    /// The name was taken and `on_exists` was [`OnExists::Refresh`];
    /// the stored config was refreshed from the caller's input.
    Refreshed(AppId),
}

/// Why [`register_app`] failed.
#[derive(Debug)]
pub enum RegisterError {
    /// The name is taken and the caller passed [`OnExists::Reject`].
    AlreadyExists,
    /// The database could not be opened, or a query/insert/update
    /// failed. Carries the adapter's message (which includes input
    /// validation such as an empty name).
    Failed(String),
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyExists => f.write_str("app name already registered"),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Everything [`register_app`] needs to describe an app.
pub struct RegisterInput<'a> {
    /// The (globally unique) app name.
    pub name: &'a str,
    /// Owning principal: `system`, `user:<id>`, or `team:<name>`.
    pub owner: &'a str,
    /// Target environment.
    pub env: AppEnv,
    /// The verbatim `app.yaml` body to store.
    pub config_yaml: &'a str,
    /// Parsed form of `config_yaml` — supplies `health_path` and the
    /// optional `source:` block (repo, branch, deploy mode, auto-deploy).
    pub cfg: &'a AppConfig,
}

/// Open the local database and ensure a row for `input.name` exists.
///
/// * [`OnExists::Reject`] — fail with [`RegisterError::AlreadyExists`]
///   when the name is taken (`sovereign app create`).
/// * [`OnExists::Refresh`] — update the stored `config_yaml` and
///   `health_path` from `input` and keep everything else (owner, env,
///   audit history) untouched (`sovereign init` re-scaffolding).
///
/// Both paths write an audit event through the storage adapter's
/// transactional writers; the actor is recorded as `cli`.
pub async fn register_app(
    db_path: &Path,
    input: &RegisterInput<'_>,
    on_exists: OnExists,
) -> Result<Registration, RegisterError> {
    let state = SqliteState::open(db_path)
        .await
        .map_err(|e| RegisterError::Failed(format!("cannot open {}: {e}", db_path.display())))?;
    let storage: Arc<dyn StoragePort> = Arc::new(state);

    let existing = storage
        .get_app_by_name(input.name)
        .await
        .map_err(|e| RegisterError::Failed(e.to_string()))?;

    if let Some(app) = existing {
        return match on_exists {
            OnExists::Reject => Err(RegisterError::AlreadyExists),
            OnExists::Refresh => {
                let update = AppUpdate {
                    config_yaml: Some(input.config_yaml.to_string()),
                    health_path: Some(Some(input.cfg.health_path.clone())),
                    port: Some(input.cfg.port),
                    ..Default::default()
                };
                let refreshed = storage
                    .update_app(app.id, update, app.version, "cli")
                    .await
                    .map_err(|e| RegisterError::Failed(e.to_string()))?;
                Ok(Registration::Refreshed(refreshed.id))
            }
        };
    }

    let source = input.cfg.source.as_ref();
    let new = NewApp {
        name: input.name.to_string(),
        owner: input.owner.to_string(),
        env: input.env,
        git_repo: source.and_then(|s| s.repo.clone()),
        image_ref: None,
        config_yaml: input.config_yaml.to_string(),
        health_path: Some(input.cfg.health_path.clone()),
        // The port the app listens on inside the container. Taken from
        // `app.yaml` so the runtime publishes the right port and the
        // health probe hits the right path.
        port: input.cfg.port,
        deploy_mode: source
            .map(|s| deploy_mode_from_str(&s.deploy_mode))
            .unwrap_or_default(),
        source_repo: source.and_then(|s| s.repo.clone()),
        source_branch: source.map(|s| s.branch.clone()),
        auto_deploy: source.map(|s| s.auto_deploy).unwrap_or(false),
        auto_deploy_window: source.and_then(|s| s.auto_deploy_window.clone()),
        max_auto_deploys_per_hour: source.map(|s| s.max_auto_deploys_per_hour).unwrap_or(0),
        kind: sovereign_core::domain::AppKind::Primary,
    };
    match storage.create_app(new, "cli").await {
        Ok(created) => Ok(Registration::Created(created.id)),
        // Two racers can both pass the `get_app_by_name` probe; the
        // adapter turns the losing INSERT into this same error shape,
        // so classify it back to `AlreadyExists`.
        Err(sovereign_core::error::AppError::Validation(msg)) if msg.contains("already exists") => {
            Err(RegisterError::AlreadyExists)
        }
        Err(e) => Err(RegisterError::Failed(e.to_string())),
    }
}

/// Map the `source.deploy_mode` string from `app.yaml` onto the
/// domain enum. Unknown values fall back to the domain default
/// (`Pull`), matching how the deploy use case treats unknown
/// frameworks as `Generic`.
fn deploy_mode_from_str(s: &str) -> DeployMode {
    match s {
        "build" => DeployMode::Build,
        "pack" => DeployMode::Pack,
        "native" => DeployMode::Native,
        _ => DeployMode::Pull,
    }
}

#[instrument(skip(out))]
pub async fn run(cmd: &AppCmd, out: &Output) -> Dispatch {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match cmd {
        AppCmd::Create { name, env, owner } => {
            create(
                &connect::default_db_path(),
                name.as_deref(),
                env,
                owner,
                &cwd,
                out,
            )
            .await
        }
        AppCmd::Set { name, args } => {
            let (update, changed) = match build_set_update(args) {
                Ok(v) => v,
                Err(msg) => return err(out, AppExit::Usage, &msg),
            };
            set(&connect::default_db_path(), name, update, &changed, out).await
        }
        AppCmd::Config { cmd } => match cmd {
            crate::cli::AppConfigCmd::Show { app } => {
                config_show(&connect::default_db_path(), app, out).await
            }
            crate::cli::AppConfigCmd::Set {
                app,
                cpu,
                memory,
                pids,
                network,
                egress_allow,
                ports,
                port_allowlist,
                userns,
                read_only_root,
            } => {
                config_set(
                    &connect::default_db_path(),
                    app,
                    cpu.as_deref(),
                    memory.as_deref(),
                    *pids,
                    network.as_deref(),
                    egress_allow,
                    ports.as_deref(),
                    port_allowlist,
                    userns.as_deref(),
                    *read_only_root,
                    out,
                )
                .await
            }
        },
        AppCmd::List { all } => list(*all, out).await,
    }
}

/// `sovereign app list` — list registered apps (primary only by default, --all includes preview).
async fn list(all: bool, out: &Output) -> Dispatch {
    let db_path = connect::default_db_path();
    let state = match SqliteState::open(&db_path).await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot open database: {e}")),
    };

    let apps = if all {
        let mut all_apps = match state.list_apps_by_kind(sovereign_core::domain::AppKind::Primary).await {
            Ok(a) => a,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot list apps: {e}")),
        };
        if let Ok(previews) = state.list_apps_by_kind(sovereign_core::domain::AppKind::Preview).await {
            all_apps.extend(previews);
        }
        all_apps
    } else {
        match state.list_apps_by_kind(sovereign_core::domain::AppKind::Primary).await {
            Ok(a) => a,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot list apps: {e}")),
        }
    };

    if out.format() == crate::output::Format::Text {
        if apps.is_empty() {
            let _ = out.text("No apps registered.");
        } else {
            let mut lines = Vec::new();
            lines.push(format!("{:<20} {:<10} {:<10} {:<15}", "NAME", "ENV", "KIND", "OWNER"));
            for app in apps {
                lines.push(format!("{:<20} {:<10} {:<10} {:<15}", app.name, app.env.as_str(), app.kind.as_str(), app.owner));
            }
            let _ = out.text(&lines.join("\n"));
        }
    } else {
        let env = Envelope::ok(apps);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// `sovereign app create` — register an app row.
///
/// Name resolution: explicit `NAME` argument, else `app.yaml`'s
/// `name:` (when the file exists and validates), else the normalized
/// current-directory name — the same fallback `init` uses.
///
/// Config resolution: the verbatim `app.yaml` when present; otherwise
/// a generated Generic stub, because the storage layer rejects an
/// empty `config_yaml`.
async fn create(
    db_path: &Path,
    name: Option<&str>,
    env: &str,
    owner: &str,
    cwd: &Path,
    out: &Output,
) -> Dispatch {
    let env: AppEnv = match env.parse() {
        Ok(e) => e,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };

    let yaml_path = cwd.join("app.yaml");
    let on_disk = match std::fs::read_to_string(&yaml_path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("cannot read {}: {e}", yaml_path.display()),
            )
        }
    };

    // Phase 1: validate app.yaml (if any) and resolve the name.
    let yaml_cfg = match &on_disk {
        Some(yaml) => match crate::app_yaml::validate(yaml) {
            Ok(cfg) => Some(cfg),
            Err(errs) => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("{} is invalid:\n{}", yaml_path.display(), errs.join("\n")),
                )
            }
        },
        None => None,
    };
    let resolved = name
        .map(str::to_string)
        .or_else(|| yaml_cfg.as_ref().map(|c| c.name.clone()))
        .unwrap_or_else(|| crate::commands_init::default_app_name(cwd));
    if let Some(cfg) = &yaml_cfg {
        if cfg.name != resolved {
            info!(
                yaml_name = %cfg.name,
                registering_as = %resolved,
                "explicit name overrides app.yaml"
            );
        }
    }

    // Phase 2: the config to store.
    let (config_yaml, cfg) = match (&on_disk, &yaml_cfg) {
        (Some(yaml), Some(cfg)) => (yaml.clone(), cfg.clone()),
        _ => {
            let yaml = crate::commands_init::stub_config_yaml(&resolved);
            // Self-validation, same posture as `init`: a generated
            // stub that fails our own validator is a bug, not a
            // user error.
            let cfg = crate::app_yaml::validate(&yaml).unwrap_or_else(|errs| {
                panic!(
                    "app create: generated stub failed validation (this is a bug):\n{}",
                    errs.join("\n")
                )
            });
            (yaml, cfg)
        }
    };

    let input = RegisterInput {
        name: &resolved,
        owner,
        env,
        config_yaml: &config_yaml,
        cfg: &cfg,
    };
    match register_app(db_path, &input, OnExists::Reject).await {
        Ok(reg) => {
            let id = match reg {
                Registration::Created(id) | Registration::Refreshed(id) => id,
            };
            info!(app = %resolved, id = %id, "app registered");
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!(
                    "registered app `{resolved}` (env={env}, owner={owner}, id={id})"
                ));
                let _ = out.ok(&format!(
                    "Next: run `sovereign deploy --app {resolved}` to ship."
                ));
            } else {
                let payload = Envelope::ok(serde_json::json!({
                    "name": resolved,
                    "id": id.to_string(),
                    "env": env.to_string(),
                    "owner": owner,
                    "status": "active",
                }));
                let _ = out.success(&payload);
            }
            Dispatch::Ok
        }
        Err(RegisterError::AlreadyExists) => err(
            out,
            AppExit::Usage,
            &format!(
                "app `{resolved}` is already registered; pick another name or run `sovereign status` to inspect it"
            ),
        ),
        Err(RegisterError::Failed(e)) => {
            err(out, AppExit::Upstream, &format!("cannot register app `{resolved}`: {e}"))
        }
    }
}

/// Map `sovereign app set` flags onto an [`AppUpdate`] patch plus the
/// column names that change (the command's output and the storage
/// adapter's audit row both report that list). Validation happens
/// here, before the database is touched, so bad values are usage
/// errors rather than half-applied updates.
fn build_set_update(args: &SetArgs) -> Result<(AppUpdate, Vec<&'static str>), String> {
    let mut update = AppUpdate::default();
    let mut changed: Vec<&'static str> = Vec::new();

    if let Some(v) = args.auto_deploy {
        update.auto_deploy = Some(v);
        changed.push("auto_deploy");
    }
    if let Some(s) = &args.source_branch {
        update.source_branch = Some(Some(s.clone()));
        changed.push("source_branch");
    }
    if let Some(s) = &args.source_repo {
        update.source_repo = Some(Some(s.clone()));
        changed.push("source_repo");
    }
    if let Some(s) = &args.image_ref {
        update.image_ref = Some(Some(s.clone()));
        changed.push("image_ref");
    }
    if let Some(w) = &args.auto_deploy_window {
        if crate::webhook::parse_window(w).is_none() {
            return Err(format!(
                "invalid --auto-deploy-window `{w}` (expected `HH:MM-HH:MM UTC`, \
                 e.g. `09:00-17:00 UTC`)"
            ));
        }
        update.auto_deploy_window = Some(Some(w.clone()));
        changed.push("auto_deploy_window");
    }
    if let Some(m) = &args.deploy_mode {
        let mode = match m.as_str() {
            "pull" => DeployMode::Pull,
            "build" => DeployMode::Build,
            "pack" => DeployMode::Pack,
            "native" => DeployMode::Native,
            other => {
                return Err(format!(
                    "unknown deploy mode `{other}` (valid: pull, build, pack, native)"
                ))
            }
        };
        update.deploy_mode = Some(mode);
        changed.push("deploy_mode");
    }
    if let Some(n) = args.max_auto_deploys_per_hour {
        update.max_auto_deploys_per_hour = Some(n);
        changed.push("max_auto_deploys_per_hour");
    }

    // `--unset` clears the nullable fields. A clear wins over a set of
    // the same field in the same invocation, and each column is
    // reported once.
    for field in &args.unset {
        let (name, slot): (&'static str, &mut Option<Option<String>>) = match field.as_str() {
            "source_branch" => ("source_branch", &mut update.source_branch),
            "source_repo" => ("source_repo", &mut update.source_repo),
            "image_ref" => ("image_ref", &mut update.image_ref),
            "auto_deploy_window" => ("auto_deploy_window", &mut update.auto_deploy_window),
            other => {
                return Err(format!(
                    "unknown field `{other}` for --unset (valid: source_branch, \
                     source_repo, image_ref, auto_deploy_window)"
                ))
            }
        };
        *slot = Some(None);
        if !changed.contains(&name) {
            changed.push(name);
        }
    }

    if changed.is_empty() {
        return Err(
            "nothing to change: pass at least one of --auto-deploy, --source-branch, \
             --source-repo, --image-ref, --auto-deploy-window, --deploy-mode, \
             --max-auto-deploys-per-hour, or --unset <FIELD>"
                .to_string(),
        );
    }
    Ok((update, changed))
}

/// `sovereign app set` — resolve the app, apply the patch, report the
/// change. The storage adapter bumps the OCC version and writes the
/// `app.update` audit event inside the same transaction, so the
/// command only reports.
async fn set(
    db_path: &Path,
    name: &str,
    update: AppUpdate,
    changed: &[&'static str],
    out: &Output,
) -> Dispatch {
    let state = match SqliteState::open(db_path).await {
        Ok(s) => s,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("cannot open {}: {e}", db_path.display()),
            )
        }
    };
    let storage: Arc<dyn StoragePort> = Arc::new(state);

    let app = match storage.get_app_by_name(name).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            return err(
                out,
                AppExit::Usage,
                &format!("no app named `{name}`. Run `sovereign init` to create one."),
            )
        }
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("cannot read app `{name}`: {e}"),
            )
        }
    };

    match storage.update_app(app.id, update, app.version, "cli").await {
        Ok(updated) => {
            info!(app = %name, version = updated.version, changed = ?changed, "app updated");
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!(
                    "updated app `{name}` (changed: {}, version={})",
                    changed.join(", "),
                    updated.version
                ));
                if changed.contains(&"auto_deploy") {
                    if updated.auto_deploy {
                        match updated.source_branch.as_deref() {
                            Some(branch) => {
                                let _ = out.ok(&format!(
                                    "Auto-deploy armed for `refs/heads/{branch}` \
                                     (other refs are accepted, not dispatched)."
                                ));
                            }
                            None => {
                                let _ = out.ok("Auto-deploy armed for every branch \
                                     (pin one with `--source-branch`).");
                            }
                        }
                        // Arming is pointless without a webhook secret:
                        // the route fails closed with 503 on pushes.
                        if let Ok(secrets) = storage.list_secrets(updated.id).await {
                            let configured = secrets.iter().any(|s| {
                                s.key == "WEBHOOK_HMAC_SECRET" && s.status == SecretStatus::Active
                            });
                            if !configured {
                                let _ = out.ok(&format!(
                                    "Warning: no active `WEBHOOK_HMAC_SECRET` for `{name}` — \
                                     webhook pushes will be rejected (503). Run \
                                     `sovereign secret set WEBHOOK_HMAC_SECRET --app {name}`."
                                ));
                            }
                        }
                    } else {
                        let _ = out.ok(
                            "Auto-deploy disabled: webhook pushes are accepted, not dispatched.",
                        );
                    }
                }
            } else {
                let payload = Envelope::ok(serde_json::json!({
                    "name": name,
                    "id": updated.id.to_string(),
                    "changed": changed,
                    "version": updated.version,
                }));
                let _ = out.success(&payload);
            }
            Dispatch::Ok
        }
        Err(AppError::Conflict(_, current)) => err(
            out,
            AppExit::Upstream,
            &format!("app `{name}` changed concurrently (now version {current}); retry"),
        ),
        Err(e) => err(
            out,
            AppExit::Upstream,
            &format!("cannot update app `{name}`: {e}"),
        ),
    }
}

async fn config_show(db_path: &Path, app_name: &str, out: &Output) -> Dispatch {
    let storage = match SqliteState::open(db_path).await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot open database: {e}")),
    };

    let app = match storage.get_app_by_name(app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(out, AppExit::Usage, &format!("app '{app_name}' not found")),
        Err(e) => return err(out, AppExit::Upstream, &format!("storage: {e}")),
    };

    let cfg = match storage.get_app_runtime_config(app.id).await {
        Ok(c) => c,
        Err(e) => return err(out, AppExit::Upstream, &format!("storage: {e}")),
    };

    if out.format() == crate::output::Format::Json {
        let val = serde_json::to_value(&cfg).unwrap_or_default();
        let payload = Envelope::ok(val);
        let _ = out.success(&payload);
    } else {
        let _ = out.ok(&format!("App: {app_name}"));
        let _ = out.ok(&format!(
            "CPU quota: {}",
            cfg.cpu_quota
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".into())
        ));
        let _ = out.ok(&format!(
            "Memory limit: {}",
            cfg.memory_max
                .map(|m| m.to_string())
                .unwrap_or_else(|| "none".into())
        ));
        let _ = out.ok(&format!(
            "Tasks max (pids): {}",
            cfg.pids_max
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        ));
        match &cfg.network {
            sovereign_core::domain::NetworkPolicy::Isolated => {
                let _ = out.ok("Network policy: isolated");
            }
            sovereign_core::domain::NetworkPolicy::Egress { allow } => {
                let _ = out.ok(&format!("Network policy: egress ({} rules)", allow.len()));
                for rule in allow {
                    let port_str = rule.port.map(|p| format!(":{p}")).unwrap_or_default();
                    let _ = out.ok(&format!("  - {}{port_str}", rule.cidr));
                }
            }
        }
        match &cfg.ports {
            sovereign_core::domain::PortPolicy::None => {
                let _ = out.ok("Port policy: none");
            }
            sovereign_core::domain::PortPolicy::Allowlist(ports) => {
                let _ = out.ok(&format!("Port policy: allowlist ({:?})", ports));
            }
        }
        let _ = out.ok(&format!("User namespace: {}", cfg.userns));
        let _ = out.ok(&format!("Read-only root: {}", cfg.read_only_root));
        if cfg.mounts.is_empty() {
            let _ = out.ok("Mounts: none");
        } else {
            let _ = out.ok(&format!("Mounts ({}):", cfg.mounts.len()));
            for m in &cfg.mounts {
                let ro = if m.read_only { " [ro]" } else { "" };
                let _ = out.ok(&format!("  - {} -> {}{ro}", m.source, m.target));
            }
        }
    }

    Dispatch::Ok
}

#[allow(clippy::too_many_arguments)]
async fn config_set(
    db_path: &Path,
    app_name: &str,
    cpu: Option<&str>,
    memory: Option<&str>,
    pids: Option<u32>,
    network: Option<&str>,
    egress_allow: &[String],
    ports: Option<&str>,
    port_allowlist: &[u16],
    userns: Option<&str>,
    read_only_root: Option<bool>,
    out: &Output,
) -> Dispatch {
    let storage = match SqliteState::open(db_path).await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot open database: {e}")),
    };

    let app = match storage.get_app_by_name(app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(out, AppExit::Usage, &format!("app '{app_name}' not found")),
        Err(e) => return err(out, AppExit::Upstream, &format!("storage: {e}")),
    };

    let mut cfg = match storage.get_app_runtime_config(app.id).await {
        Ok(c) => c,
        Err(e) => return err(out, AppExit::Upstream, &format!("storage: {e}")),
    };

    if let Some(c) = cpu {
        match sovereign_core::domain::CpuQuota::parse(c) {
            Ok(q) => cfg.cpu_quota = Some(q),
            Err(e) => return err(out, AppExit::Usage, &format!("invalid cpu: {e}")),
        }
    }
    if let Some(m) = memory {
        match sovereign_core::domain::ByteSize::parse(m) {
            Ok(b) => cfg.memory_max = Some(b),
            Err(e) => return err(out, AppExit::Usage, &format!("invalid memory: {e}")),
        }
    }
    if let Some(p) = pids {
        if p < 1 {
            return err(out, AppExit::Usage, "pids must be >= 1");
        }
        cfg.pids_max = Some(p);
    }
    if let Some(net) = network {
        match net.to_lowercase().as_str() {
            "isolated" => cfg.network = sovereign_core::domain::NetworkPolicy::Isolated,
            "egress" => {
                let rules = egress_allow
                    .iter()
                    .map(|s| {
                        if let Some((cidr, port_str)) = s.split_once(':') {
                            let port = port_str.parse().ok();
                            sovereign_core::domain::EgressRule {
                                cidr: cidr.to_string(),
                                port,
                            }
                        } else {
                            sovereign_core::domain::EgressRule {
                                cidr: s.clone(),
                                port: None,
                            }
                        }
                    })
                    .collect();
                cfg.network = sovereign_core::domain::NetworkPolicy::Egress { allow: rules };
            }
            other => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("network policy must be 'isolated' or 'egress', got '{other}'"),
                )
            }
        }
    }
    if let Some(p) = ports {
        match p.to_lowercase().as_str() {
            "none" => cfg.ports = sovereign_core::domain::PortPolicy::None,
            "allowlist" => {
                cfg.ports = sovereign_core::domain::PortPolicy::Allowlist(port_allowlist.to_vec())
            }
            other => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("port policy must be 'none' or 'allowlist', got '{other}'"),
                )
            }
        }
    }
    if let Some(u) = userns {
        match sovereign_core::domain::UsernsMode::parse(u) {
            Ok(mode) => cfg.userns = mode,
            Err(e) => return err(out, AppExit::Usage, &e),
        }
    }
    if let Some(ro) = read_only_root {
        cfg.read_only_root = ro;
    }

    if let Err(e) = cfg.validate(&app.name) {
        return err(out, AppExit::Usage, &format!("invalid runtime configuration: {e}"));
    }

    if let Err(e) = storage.set_app_runtime_config(app.id, &cfg).await {
        return err(out, AppExit::Upstream, &format!("storage: {e}"));
    }

    let note = "Updated runtime configuration. Note: A re-deploy is required for changes to take effect.";
    if out.format() == crate::output::Format::Json {
        let mut data = serde_json::to_value(&cfg).unwrap_or_default();
        if let serde_json::Value::Object(ref mut map) = data {
            map.insert("app".into(), serde_json::Value::String(app.name.clone()));
            map.insert("note".into(), serde_json::Value::String(note.into()));
        }
        let payload = Envelope::ok(data);
        let _ = out.success(&payload);
    } else {
        let _ = out.ok(&format!("{note} ({app_name})"));
    }
    Dispatch::Ok
}

/// Dual-format error: human text on stderr in text mode, the standard
/// error envelope in JSON mode (same posture as `commands_init::err`).
fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env =
            Envelope::<serde_json::Value>::err(code, serde_json::json!({ "error": msg }), msg);
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp dir holding only the database path; the caller gets its
    /// own project dir for `app.yaml` fixtures.
    fn temp_db() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("sovereign.db");
        (dir, db)
    }

    fn fresh_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sovereign-appcmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn json_out() -> Output {
        Output::new(crate::output::Format::Json, true)
    }

    fn text_out() -> Output {
        Output::new(crate::output::Format::Text, true)
    }

    #[tokio::test]
    async fn create_registers_row_with_stub_config() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let out = json_out();
        let d = create(&db, Some("demo-api"), "dev", "system", &cwd, &out).await;
        assert!(matches!(d, Dispatch::Ok), "create should succeed");

        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .get_app_by_name("demo-api")
            .await
            .expect("query")
            .expect("row registered");
        assert_eq!(app.env, AppEnv::Dev);
        assert_eq!(app.owner, "system");
        assert_eq!(app.status.to_string(), "active");
        // No app.yaml in cwd: the stored config is the generated
        // Generic stub, never empty (storage rejects empty).
        assert!(!app.config_yaml.is_empty());
        assert!(app.config_yaml.contains("framework: generic"));
    }

    #[tokio::test]
    async fn create_rejects_duplicate_name() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let out = json_out();
        let first = create(&db, Some("dup"), "dev", "system", &cwd, &out).await;
        assert!(matches!(first, Dispatch::Ok));
        let second = create(&db, Some("dup"), "dev", "system", &cwd, &out).await;
        assert!(matches!(second, Dispatch::Err(AppExit::Usage)));
    }

    #[tokio::test]
    async fn create_rejects_unknown_env() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let out = json_out();
        let d = create(&db, Some("any"), "production", "system", &cwd, &out).await;
        assert!(matches!(d, Dispatch::Err(AppExit::Usage)));
        // Nothing was written.
        let state = SqliteState::open(&db).await.expect("open");
        assert!(state.get_app_by_name("any").await.expect("query").is_none());
    }

    #[tokio::test]
    async fn create_uses_app_yaml_name_and_config() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let yaml = "name: from-yaml\nframework: fastapi\nport: 8000\nhealth_path: /health\nstrategy: bluegreen\nshutdown_grace_period: 10s\nimage: python:3.12-slim\nrun_cmd: uvicorn main:app\n";
        std::fs::write(cwd.join("app.yaml"), yaml).unwrap();
        let out = json_out();
        let d = create(&db, None, "staging", "team:platform", &cwd, &out).await;
        assert!(matches!(d, Dispatch::Ok), "create should succeed");

        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .get_app_by_name("from-yaml")
            .await
            .expect("query")
            .expect("row registered");
        // The file's body is stored verbatim.
        assert_eq!(app.config_yaml, yaml);
        assert_eq!(app.env, AppEnv::Staging);
        assert_eq!(app.owner, "team:platform");
        assert_eq!(app.health_path.as_deref(), Some("/health"));
    }

    #[tokio::test]
    async fn create_maps_source_block_onto_row() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let yaml = "name: gitapp\nframework: generic\nport: 8080\nhealth_path: /health\nstrategy: bluegreen\nshutdown_grace_period: 10s\nsource:\n  repo: https://example.com/acme/gitapp.git\n  deploy_mode: build\n  auto_deploy: true\n  max_auto_deploys_per_hour: 6\n";
        std::fs::write(cwd.join("app.yaml"), yaml).unwrap();
        let out = json_out();
        let d = create(&db, None, "dev", "system", &cwd, &out).await;
        assert!(matches!(d, Dispatch::Ok), "create should succeed");

        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .get_app_by_name("gitapp")
            .await
            .expect("query")
            .expect("row registered");
        assert_eq!(app.deploy_mode, DeployMode::Build);
        assert_eq!(
            app.source_repo.as_deref(),
            Some("https://example.com/acme/gitapp.git")
        );
        assert_eq!(
            app.git_repo.as_deref(),
            Some("https://example.com/acme/gitapp.git")
        );
        assert!(app.auto_deploy);
        assert_eq!(app.max_auto_deploys_per_hour, 6);
    }

    #[tokio::test]
    async fn refresh_updates_config_without_clobbering_owner() {
        let (db_dir, db) = temp_db();
        let cfg = AppConfig::default();

        // First registration: owner `team:platform`, config A.
        let input_a = RegisterInput {
            name: "keep",
            owner: "team:platform",
            env: AppEnv::Prod,
            config_yaml: "name: keep\nframework: generic\nport: 8080\nhealth_path: /health\n",
            cfg: &cfg,
        };
        let reg = register_app(&db, &input_a, OnExists::Reject)
            .await
            .expect("create");
        assert!(matches!(reg, Registration::Created(_)));

        // Re-register (init --force posture) with a different config
        // and a different owner value: only config/health may change.
        let cfg2 = AppConfig {
            health_path: "/readyz".into(),
            ..AppConfig::default()
        };
        let input_b = RegisterInput {
            name: "keep",
            owner: "system",
            env: AppEnv::Dev,
            config_yaml: "name: keep\nframework: fastapi\nport: 9000\nhealth_path: /readyz\n",
            cfg: &cfg2,
        };
        let reg = register_app(&db, &input_b, OnExists::Refresh)
            .await
            .expect("refresh");
        assert!(matches!(reg, Registration::Refreshed(_)));

        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .get_app_by_name("keep")
            .await
            .expect("query")
            .expect("row");
        assert!(app.config_yaml.contains("framework: fastapi"));
        assert_eq!(app.health_path.as_deref(), Some("/readyz"));
        assert_eq!(app.owner, "team:platform", "owner must not be clobbered");
        assert_eq!(app.env, AppEnv::Prod, "env must not be clobbered");
        drop(db_dir);
    }

    #[tokio::test]
    async fn reject_mode_reports_already_exists() {
        let (_db_dir, db) = temp_db();
        let cfg = AppConfig::default();
        let input = RegisterInput {
            name: "taken",
            owner: "system",
            env: AppEnv::Dev,
            config_yaml: "name: taken\n",
            cfg: &cfg,
        };
        register_app(&db, &input, OnExists::Reject)
            .await
            .expect("first create");
        let second = register_app(&db, &input, OnExists::Reject).await;
        assert!(matches!(second, Err(RegisterError::AlreadyExists)));
    }

    /// A `SetArgs` with every flag off; tests override what they need.
    fn set_args() -> SetArgs {
        SetArgs {
            auto_deploy: None,
            source_branch: None,
            deploy_mode: None,
            image_ref: None,
            source_repo: None,
            auto_deploy_window: None,
            max_auto_deploys_per_hour: None,
            unset: Vec::new(),
        }
    }

    #[tokio::test]
    async fn set_updates_fields_and_records_audit() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let out = json_out();
        let created = create(&db, Some("setme"), "dev", "system", &cwd, &out).await;
        assert!(matches!(created, Dispatch::Ok));

        let args = SetArgs {
            auto_deploy: Some(true),
            source_branch: Some("main".to_string()),
            deploy_mode: Some("native".to_string()),
            image_ref: Some("ghcr.io/acme/setme:v2".to_string()),
            ..set_args()
        };
        let (update, changed) = build_set_update(&args).expect("flags validate");
        assert_eq!(
            changed,
            ["auto_deploy", "source_branch", "image_ref", "deploy_mode"]
        );

        let d = set(&db, "setme", update, &changed, &out).await;
        assert!(matches!(d, Dispatch::Ok), "set should succeed");

        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .get_app_by_name("setme")
            .await
            .expect("query")
            .expect("row registered");
        assert!(app.auto_deploy);
        assert_eq!(app.source_branch.as_deref(), Some("main"));
        assert_eq!(app.deploy_mode, DeployMode::Native);
        assert_eq!(app.image_ref.as_deref(), Some("ghcr.io/acme/setme:v2"));
        // Untouched columns stay put; the OCC version bumps.
        assert_eq!(app.env, AppEnv::Dev);
        assert_eq!(app.owner, "system");
        assert_eq!(app.version, 2);

        // The adapter wrote the app.update audit row in the same
        // transaction as the patch.
        let events = state.query_audit(Default::default()).await.expect("audit");
        let upd = events
            .iter()
            .find(|e| e.payload.get("expected_version").is_some())
            .expect("app.update audit event");
        assert_eq!(upd.actor, "cli");
        assert_eq!(upd.kind, sovereign_core::domain::kind::APP_UPDATE);
        let listed = upd.payload["changed"]
            .as_array()
            .expect("changed array in audit payload");
        assert!(listed
            .iter()
            .any(|c| c.as_str().unwrap_or_default().contains("auto_deploy")));
    }

    #[tokio::test]
    async fn set_unset_clears_nullable_field() {
        let (_db_dir, db) = temp_db();
        let cwd = fresh_dir();
        let out = json_out();
        assert!(matches!(
            create(&db, Some("unsetme"), "dev", "system", &cwd, &out).await,
            Dispatch::Ok
        ));

        // Arm two nullable fields, then clear both via --unset.
        let arm = SetArgs {
            source_branch: Some("release".to_string()),
            auto_deploy_window: Some("09:00-17:00 UTC".to_string()),
            ..set_args()
        };
        let (update, changed) = build_set_update(&arm).expect("flags validate");
        assert!(matches!(
            set(&db, "unsetme", update, &changed, &out).await,
            Dispatch::Ok
        ));

        let clear = SetArgs {
            unset: vec![
                "source_branch".to_string(),
                "auto_deploy_window".to_string(),
            ],
            ..set_args()
        };
        let (update, changed) = build_set_update(&clear).expect("flags validate");
        assert_eq!(changed, ["source_branch", "auto_deploy_window"]);
        assert!(matches!(
            set(&db, "unsetme", update, &changed, &out).await,
            Dispatch::Ok
        ));

        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .get_app_by_name("unsetme")
            .await
            .expect("query")
            .expect("row registered");
        assert!(app.source_branch.is_none(), "branch cleared");
        assert!(app.auto_deploy_window.is_none(), "window cleared");
        assert_eq!(app.version, 3, "one bump per set");
    }

    #[tokio::test]
    async fn set_unknown_app_is_usage_error() {
        let (_db_dir, db) = temp_db();
        let out = json_out();
        let args = SetArgs {
            auto_deploy: Some(true),
            ..set_args()
        };
        let (update, changed) = build_set_update(&args).expect("flags validate");
        let d = set(&db, "ghost", update, &changed, &out).await;
        assert!(matches!(d, Dispatch::Err(AppExit::Usage)));
    }

    #[test]
    fn build_set_update_rejects_bad_flags() {
        let bad_mode = SetArgs {
            deploy_mode: Some("banana".to_string()),
            ..set_args()
        };
        let e = build_set_update(&bad_mode).expect_err("unknown mode");
        assert!(e.contains("unknown deploy mode"), "{e}");

        let bad_unset = SetArgs {
            unset: vec!["owner".to_string()],
            ..set_args()
        };
        let e = build_set_update(&bad_unset).expect_err("unknown field");
        assert!(e.contains("--unset"), "{e}");

        let bad_window = SetArgs {
            auto_deploy_window: Some("banana".to_string()),
            ..set_args()
        };
        let e = build_set_update(&bad_window).expect_err("unparseable window");
        assert!(e.contains("auto-deploy-window"), "{e}");

        let e = build_set_update(&set_args()).expect_err("no flags");
        assert!(e.contains("nothing to change"), "{e}");
    }

    #[test]
    fn build_set_update_unset_wins_and_reports_once() {
        let args = SetArgs {
            auto_deploy: Some(true),
            source_branch: Some("main".to_string()),
            unset: vec!["source_branch".to_string()],
            ..set_args()
        };
        let (update, changed) = build_set_update(&args).expect("flags validate");
        assert_eq!(update.auto_deploy, Some(true));
        assert_eq!(update.source_branch, Some(None), "clear wins over set");
        assert_eq!(
            changed,
            ["auto_deploy", "source_branch"],
            "column reported once"
        );
    }

    #[tokio::test]
    async fn config_set_updates_isolation_and_show_displays_it() {
        let (_db_dir, db) = temp_db();
        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .create_app(
                NewApp {
                    name: "mybox".into(),
                    owner: "dev".into(),
                    env: AppEnv::Dev,
                    git_repo: None,
                    image_ref: Some("alpine:latest".into()),
                    config_yaml: "name: mybox\n".into(),
                    health_path: Some("/health".into()),
                    port: 8080,
                    deploy_mode: DeployMode::Pull,
                    source_repo: None,
                    source_branch: None,
                    auto_deploy: false,
                    auto_deploy_window: None,
                    max_auto_deploys_per_hour: 0,
                    kind: sovereign_core::domain::AppKind::Primary,
                },
                "user:test",
            )
            .await
            .expect("create app");

        let out = text_out();
        let res = config_set(
            &db,
            &app.name,
            Some("1.5"),
            Some("512MiB"),
            Some(200),
            Some("egress"),
            &["10.0.0.0/8:443".into()],
            Some("allowlist"),
            &[8080],
            Some("host"),
            Some(true),
            &out,
        )
        .await;
        assert!(matches!(res, Dispatch::Ok));

        let stored = state
            .get_app_runtime_config(app.id)
            .await
            .expect("get runtime config");
        assert_eq!(stored.cpu_quota.unwrap().cores(), 1.5);
        assert_eq!(stored.memory_max.unwrap().as_mib(), 512);
        assert_eq!(stored.pids_max, Some(200));
        assert!(matches!(stored.network, sovereign_core::domain::NetworkPolicy::Egress { .. }));
        assert!(matches!(stored.ports, sovereign_core::domain::PortPolicy::Allowlist(ref p) if p == &[8080]));
        assert!(stored.read_only_root);

        let show_res = config_show(&db, &app.name, &out).await;
        assert!(matches!(show_res, Dispatch::Ok));
    }

    #[tokio::test]
    async fn config_set_validates_memory_and_cpu() {
        let (_db_dir, db) = temp_db();
        let state = SqliteState::open(&db).await.expect("open");
        let app = state
            .create_app(
                NewApp {
                    name: "limittest".into(),
                    owner: "dev".into(),
                    env: AppEnv::Dev,
                    git_repo: None,
                    image_ref: Some("alpine:latest".into()),
                    config_yaml: "name: limittest\n".into(),
                    health_path: Some("/health".into()),
                    port: 8080,
                    deploy_mode: DeployMode::Pull,
                    source_repo: None,
                    source_branch: None,
                    auto_deploy: false,
                    auto_deploy_window: None,
                    max_auto_deploys_per_hour: 0,
                    kind: sovereign_core::domain::AppKind::Primary,
                },
                "user:test",
            )
            .await
            .expect("create app");

        let out = text_out();
        // Zero CPU is invalid
        let res = config_set(
            &db,
            &app.name,
            Some("0"),
            None,
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            &out,
        )
        .await;
        assert!(matches!(res, Dispatch::Err(AppExit::Usage)));

        // Below 1 MiB memory is invalid
        let res2 = config_set(
            &db,
            &app.name,
            None,
            Some("512k"),
            None,
            None,
            &[],
            None,
            &[],
            None,
            None,
            &out,
        )
        .await;
        assert!(matches!(res2, Dispatch::Err(AppExit::Usage)));
    }
}
