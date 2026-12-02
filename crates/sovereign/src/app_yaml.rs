// F4.7: `app.yaml` schema + validator.
//
// `app.yaml` is the operator-facing config that `sovereign init`
// writes and `sovereign validate` checks. The schema is a flat
// list of fields (no nested objects in V0) so the validator can
// be a 30-line function that returns `Result<AppConfig, Vec<String>>`.
//
// The schema is intentionally permissive: extra fields are
// allowed (forward-compat for V1+ fields the V0 binary doesn't
// know about) and the type system enforces the required fields
// at parse time via serde.
//
// # Why a real validator and not "just parse the YAML"
//
// Two reasons:
//  1. The CLI catches typos at `init` time, not at `deploy` time.
//     A typo like `prot: 8000` would otherwise propagate to a
//     confusing error from the deploy use case 30s later.
//  2. The validator is a single source of truth for the schema
//     docs (the JSON Schema can be generated from `AppConfig` in
//     V0.5; the V0 hand-doc is the comment block above the
//     struct).

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The V0 `app.yaml` schema. See `docs/phase-00-mvp.md` §F4 for
/// the full field reference. Fields marked OPTIONAL may be
/// absent; all others must be present.
///
/// ## Strictness (Apps & Deploy contract)
///
/// The schema rejects unknown fields at the deserialize layer — a
/// typo like `healty_path` must fail validation, not silently
/// configure the default and pull the rug at deploy time. Forward
/// compatibility is by deliberate field addition, not by silently
/// swallowing what we don't understand; an `apiVersion` field
/// (`sovereign/v1`) lets the contract version bump loudly when V1
/// changes shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// The deployment spec version the file was written for.
    /// Optional in V1 files (absent means `sovereign/v1`, so every
    /// pre-existing `app.yaml` keeps validating); a present value
    /// MUST be exactly `sovereign/v1` — anything else is rejected so
    /// a v2 file cannot be half-interpreted by a v1 loader.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "apiVersion"
    )]
    pub api_version: Option<String>,

    /// The app's name. Must be DNS-label safe (lowercase
    /// alphanumeric + `-`); used as the vhost prefix and the
    /// Docker container name prefix.
    pub name: String,

    /// The framework. One of the `Framework` enum variants
    /// (`auto`, `fastapi`, `flask`, `django`, `nextjs`, `nuxt`,
    /// `sveltekit`, `remix`, `express`, `go`, `rails`, `laravel`,
    /// `astro`, `phoenix`, `deno`, `static`, `generic`).
    /// The validator only checks the spelling; the deploy use
    /// case treats unknown frameworks as `Generic`.
    pub framework: String,

    /// The port the app listens on inside the container. Must
    /// be 1-65535. The Caddy reverse proxy is pinned to this
    /// port (V0 design; see F6).
    pub port: u16,

    /// The HTTP path the prober hits to determine health.
    /// Must start with `/`. A 200 response within `timeout` is
    /// a pass.
    pub health_path: String,

    /// The deploy strategy. One of `bluegreen` (default),
    /// `rolling` (V1+), `recreate` (V1+). V0 only ships
    /// `bluegreen`; the other values are accepted and
    /// normalized to `bluegreen` with a warning.
    #[serde(default = "default_strategy")]
    pub strategy: String,

    /// Grace period for stopping the old container during a
    /// blue/green cutover. V0 default 10s; V1 will make this
    /// per-strategy.
    #[serde(default = "default_grace_period")]
    pub shutdown_grace_period: String,

    /// The container image. Optional — `sovereign deploy` can
    /// override via `--image`. When set, must be a valid
    /// OCI/Docker reference (e.g. `alpine:3.20`,
    /// `ghcr.io/you/app:v1.2.3`).
    #[serde(default)]
    pub image: Option<String>,

    /// The build command. `sovereign deploy` runs this in a
    /// BuildKit container (V0: shell exec; V1.5: BuildKit
    /// proper). When absent, the deploy is "run from image"
    /// only.
    #[serde(default)]
    pub build_cmd: Option<String>,

    /// The run command. `sovereign deploy` starts the container
    /// with this as the entrypoint. When absent, the image's
    /// default ENTRYPOINT is used.
    #[serde(default)]
    pub run_cmd: Option<String>,

    /// Source configuration for git-based deploy. When present,
    /// enables deploy modes: pull (CI builds image), build
    /// (VPS clones + builds), pack (CI ships .sov archive).
    #[serde(default)]
    pub source: Option<SourceYaml>,

    /// The app's database, if it has one.
    ///
    /// This is what makes `sovereign backup create --app <name>`
    /// honest. Without it, a backup of an app that keeps its data in
    /// PostgreSQL would silently snapshot the control-plane state
    /// database instead and report success — the operator would
    /// believe their database was protected when it was not.
    ///
    /// Declaring the database is what lets the backup use case dump
    /// it (or refuse, loudly, when it cannot).
    #[serde(default)]
    pub database: Option<DatabaseYaml>,

    /// Runtime isolation and resource limits.
    #[serde(default)]
    pub runtime: Option<RuntimeYaml>,

    /// Volume and bind mounts.
    #[serde(default)]
    pub mounts: Vec<MountYaml>,
}

/// The `database:` block in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DatabaseYaml {
    /// The database engine. Only `postgres` is implemented in V0.
    /// The YAML key is `type`; the field is `db_type` because `type`
    /// is a Rust keyword.
    #[serde(rename = "type")]
    pub db_type: String,
    /// The secret key holding the connection URL. Defaults to
    /// `DATABASE_URL` when absent.
    #[serde(default = "default_url_ref")]
    pub url_ref: String,
    /// Stable provider resource identifier used to bind signed encryption
    /// evidence to the exact database instance (not a hostname or secret).
    /// Required by policy evidence for production database deployments.
    #[serde(default)]
    pub resource_id: Option<String>,
    /// Optional pool safety settings used by deploy-time policy checks.
    /// This is configuration, not proof that the database actually
    /// enforces the value; the runtime adapter must verify effective state.
    #[serde(default)]
    pub pool: Option<DatabasePoolYaml>,
}

/// Database connection-pool controls accepted in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct DatabasePoolYaml {
    /// PostgreSQL lock timeout, e.g. `5s` or `5000ms`.
    #[serde(default)]
    pub lock_timeout: Option<String>,
}

fn default_url_ref() -> String {
    "DATABASE_URL".to_string()
}

/// The database engines the backup use case knows how to dump.
pub const KNOWN_DB_TYPES: &[&str] = &["postgres"];

/// Runtime isolation and resource limits in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct RuntimeYaml {
    /// CPU limit, e.g. "1.5", "1.5 cores", "500m", or 1.5.
    #[serde(default)]
    pub cpu: Option<serde_json::Value>,
    /// Memory limit hard cap, e.g. "64M", "512MiB", "1G", or bytes as integer.
    #[serde(default)]
    pub memory: Option<serde_json::Value>,
    /// Task/PID limit.
    #[serde(default)]
    pub pids: Option<u32>,
    /// Network egress policy: "isolated" (default) or "egress" with rules.
    #[serde(default)]
    pub network: Option<NetworkYaml>,
    /// Port publishing policy: "none" (default) or "allowlist" with ports.
    #[serde(default)]
    pub ports: Option<PortYaml>,
    /// User namespace mode: "host" (default) or "remap".
    #[serde(default)]
    pub userns: Option<String>,
    /// Read-only root filesystem.
    #[serde(default)]
    pub read_only_root: Option<bool>,
}

/// Volume or bind mount in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MountYaml {
    /// Host source path, validated to be under the app's data root.
    pub source: String,
    /// Container/unit target path.
    pub target: String,
    /// Mount as read-only.
    #[serde(default)]
    pub read_only: Option<bool>,
}

/// Network policy block in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NetworkYaml {
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub allow: Vec<EgressRuleYaml>,
}

/// Outbound egress rule in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EgressRuleYaml {
    pub cidr: String,
    #[serde(default)]
    pub port: Option<u16>,
}

/// Port publishing block in `app.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PortYaml {
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub allow: Vec<u16>,
}

/// Source configuration block in `app.yaml`. Controls how the app's
/// code is fetched and deployed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceYaml {
    /// Git repository URL (SSH or HTTPS).
    pub repo: Option<String>,

    /// Branch or tag to deploy. Defaults to "main".
    #[serde(default = "default_branch")]
    pub branch: String,

    /// Deploy mode: "pull" (CI builds image), "build" (VPS clones + builds),
    /// "pack" (CI ships .sov archive). Defaults to "pull".
    #[serde(default = "default_deploy_mode")]
    pub deploy_mode: String,

    /// Key in the secrets store for the webhook HMAC secret.
    pub webhook_secret_ref: Option<String>,

    /// Whether to auto-deploy on webhook push.
    #[serde(default)]
    pub auto_deploy: bool,

    /// Time window for auto-deploys (e.g. "09:00-17:00 UTC").
    pub auto_deploy_window: Option<String>,

    /// Max auto-deploys per hour. 0 = no limit.
    #[serde(default)]
    pub max_auto_deploys_per_hour: u32,
}

fn default_branch() -> String {
    "main".into()
}
fn default_deploy_mode() -> String {
    "pull".into()
}

fn default_strategy() -> String {
    "bluegreen".to_string()
}
fn default_grace_period() -> String {
    "10s".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            api_version: None,
            name: String::new(),
            framework: "generic".to_string(),
            port: 8080,
            health_path: "/health".to_string(),
            strategy: default_strategy(),
            shutdown_grace_period: default_grace_period(),
            image: None,
            build_cmd: None,
            run_cmd: None,
            source: None,
            database: None,
            runtime: None,
            mounts: Vec::new(),
        }
    }
}

/// The list of valid framework names. Matches the clap
/// `Framework` enum minus `Auto` (the CLI uses `Auto` as a
/// sentinel; the YAML must hold a concrete name).
pub const KNOWN_FRAMEWORKS: &[&str] = &[
    "fastapi",
    "flask",
    "django",
    "nextjs",
    "nuxt",
    "sveltekit",
    "remix",
    "express",
    "go",
    "rails",
    "laravel",
    "astro",
    "static",
    "phoenix",
    "deno",
    "generic",
];

/// The list of valid strategy names.
pub const KNOWN_STRATEGIES: &[&str] = &["bluegreen", "rolling", "recreate"];

/// The current `app.yaml` contract version. Absent in old files —
/// the loader treats a missing `apiVersion` as this value, so every
/// pre-existing app.yaml keeps validating.
pub const SOVEREIGN_API_VERSION: &str = "sovereign/v1";

/// The list of valid run strategy names that V0 actually
/// implements (only `bluegreen`).
pub const V0_IMPLEMENTED_STRATEGIES: &[&str] = &["bluegreen"];

/// Parse a YAML string into an `AppConfig` AND run the
/// field-level validations. The errors are returned as a
/// `Vec<String>` so the CLI can print one error per line.
pub fn validate(yaml: &str) -> Result<AppConfig, Vec<String>> {
    let cfg: AppConfig = match serde_yaml::from_str(yaml) {
        Ok(c) => c,
        Err(e) => {
            // serde_yaml's error message is detailed but includes
            // line/col info; we surface it verbatim. The location
            // is critical for fixing the typo quickly.
            return Err(vec![format!("YAML parse error: {e}")]);
        }
    };
    let mut errors = Vec::new();
    // Contract version gate: absent = `sovereign/v1` (compat), a
    // present value must be exact. This is the schema layer's version
    // guard — a v2 file must be rejected wholesale, never
    // half-interpreted.
    if let Some(v) = &cfg.api_version {
        if v != SOVEREIGN_API_VERSION {
            errors.push(format!(
                "`apiVersion` is `{v}`, but this loader only understands `{SOVEREIGN_API_VERSION}`; \
                 upgrade the binary or fix the value"
            ));
        }
    }
    if cfg.name.is_empty() {
        errors.push("`name` is required and must be non-empty".to_string());
    } else if !is_dns_label_safe(&cfg.name) {
        errors.push(format!(
            "`name` must be DNS-label safe (lowercase alphanumeric + `-`); got `{}`",
            cfg.name
        ));
    }
    if cfg.port == 0 {
        errors.push("`port` must be in 1-65535; got 0".to_string());
    }
    if !cfg.health_path.starts_with('/') {
        errors.push(format!(
            "`health_path` must start with `/`; got `{}`",
            cfg.health_path
        ));
    }
    if !KNOWN_FRAMEWORKS.contains(&cfg.framework.as_str()) {
        errors.push(format!(
            "`framework` must be one of {:?}; got `{}`",
            KNOWN_FRAMEWORKS, cfg.framework
        ));
    }
    if !KNOWN_STRATEGIES.contains(&cfg.strategy.as_str()) {
        errors.push(format!(
            "`strategy` must be one of {:?}; got `{}`",
            KNOWN_STRATEGIES, cfg.strategy
        ));
    } else if !V0_IMPLEMENTED_STRATEGIES.contains(&cfg.strategy.as_str()) {
        // Not a hard error; V0 will treat it as bluegreen and
        // warn at init/validate time.
        errors.push(format!(
            "`strategy={}` is a V1+ feature; V0 will fall back to `bluegreen`",
            cfg.strategy
        ));
    }
    // A duration string parse for grace period: must be
    // <positive integer><s|m|h>. V0 only supports seconds (no
    // fractional). The V0 deploy use case parses it; we
    // validate the format here.
    if let Err(e) = parse_grace_period(&cfg.shutdown_grace_period) {
        errors.push(format!("`shutdown_grace_period`: {e}"));
    }
    if let Some(image) = &cfg.image {
        if !is_valid_image_ref(image) {
            errors.push(format!(
                "`image` must be a valid OCI/Docker reference (e.g. `alpine:3.20`); got `{image}`"
            ));
        }
    }
    // Validate source block if present
    if let Some(ref source) = cfg.source {
        let valid_modes = ["pull", "build", "pack", "native"];
        if !valid_modes.contains(&source.deploy_mode.as_str()) {
            errors.push(format!(
                "`source.deploy_mode` must be one of {:?}; got `{}`",
                valid_modes, source.deploy_mode
            ));
        }
        if source.repo.is_some() && source.deploy_mode != "pull" {
            // For build/pack modes, repo is recommended but not required
            // (pack can get the .sov from URL)
        }
        if source.auto_deploy {
            if let Some(ref window) = source.auto_deploy_window {
                if let Err(e) = parse_deploy_window(window) {
                    errors.push(format!("`source.auto_deploy_window`: {e}"));
                }
            }
        }
    }
    // Validate the database block if present.
    if let Some(ref database) = cfg.database {
        if !KNOWN_DB_TYPES.contains(&database.db_type.as_str()) {
            errors.push(format!(
                "`database.type` must be one of {:?}; got `{}`",
                KNOWN_DB_TYPES, database.db_type
            ));
        }
        if database.url_ref.trim().is_empty() {
            errors.push("`database.url_ref` must name a secret key".to_string());
        }
    }

    // Validate the runtime block if present.
    if let Some(ref rt) = cfg.runtime {
        if let Some(ref cpu_val) = rt.cpu {
            let cpu_str = match cpu_val {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => {
                    errors.push("`runtime.cpu` must be a string or number".to_string());
                    String::new()
                }
            };
            if !cpu_str.is_empty() {
                if let Err(e) = sovereign_core::domain::CpuQuota::parse(&cpu_str) {
                    errors.push(format!("`runtime.cpu`: {e}"));
                }
            }
        }
        if let Some(ref mem_val) = rt.memory {
            let mem_str = match mem_val {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => {
                    errors.push("`runtime.memory` must be a string or integer bytes".to_string());
                    String::new()
                }
            };
            if !mem_str.is_empty() {
                if let Err(e) = sovereign_core::domain::ByteSize::parse(&mem_str) {
                    errors.push(format!("`runtime.memory`: {e}"));
                }
            }
        }
        if let Some(pids) = rt.pids {
            if pids < 1 {
                errors.push("`runtime.pids` must be >= 1".to_string());
            }
        }
        if let Some(ref userns) = rt.userns {
            if let Err(e) = sovereign_core::domain::UsernsMode::parse(userns) {
                errors.push(format!("`runtime.userns`: {e}"));
            }
        }
        if let Some(ref net) = rt.network {
            if let Some(ref pol) = net.policy {
                if pol != "isolated" && pol != "egress" {
                    errors.push(format!(
                        "`runtime.network.policy` must be 'isolated' or 'egress'; got '{pol}'"
                    ));
                }
            }
        }
        if let Some(ref ports) = rt.ports {
            if let Some(ref pol) = ports.policy {
                if pol != "none" && pol != "allowlist" {
                    errors.push(format!(
                        "`runtime.ports.policy` must be 'none' or 'allowlist'; got '{pol}'"
                    ));
                }
            }
            for p in &ports.allow {
                if *p == 0 {
                    errors.push("`runtime.ports.allow` port must be in 1-65535".to_string());
                }
            }
        }
    }

    // Validate the mounts list.
    let mut seen_targets = std::collections::HashSet::new();
    for mount in &cfg.mounts {
        let spec = sovereign_core::domain::MountSpec::new(
            &mount.source,
            &mount.target,
            mount.read_only.unwrap_or(false),
        );
        if let Err(e) = spec.validate_source(&cfg.name) {
            errors.push(format!("`mounts`: {e}"));
        }
        if !seen_targets.insert(mount.target.clone()) {
            errors.push(format!(
                "`mounts`: duplicate target path '{}'",
                mount.target
            ));
        }
    }
    if errors.is_empty() {
        Ok(cfg)
    } else {
        Err(errors)
    }
}

/// Read a YAML file from `path` and validate it. Convenience
/// wrapper for `sovereign validate <PATH>`.
pub fn validate_path(path: &Path) -> Result<AppConfig, Vec<String>> {
    let yaml = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return Err(vec![format!("cannot read {}: {e}", path.display())]);
        }
    };
    validate(&yaml)
}

impl AppConfig {
    /// Convert validated `AppConfig` runtime and mounts into a domain `AppRuntimeConfig`.
    #[allow(dead_code)]
    pub fn to_runtime_config(&self) -> Result<sovereign_core::domain::AppRuntimeConfig, String> {
        let mut cfg = sovereign_core::domain::AppRuntimeConfig::default();
        if let Some(ref rt) = self.runtime {
            if let Some(ref cpu_val) = rt.cpu {
                let s = match cpu_val {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return Err("invalid cpu format".to_string()),
                };
                cfg.cpu_quota = Some(sovereign_core::domain::CpuQuota::parse(&s)?);
            }
            if let Some(ref mem_val) = rt.memory {
                let s = match mem_val {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return Err("invalid memory format".to_string()),
                };
                cfg.memory_max = Some(sovereign_core::domain::ByteSize::parse(&s)?);
            }
            if let Some(pids) = rt.pids {
                cfg.pids_max = Some(pids);
            }
            if let Some(ref userns) = rt.userns {
                cfg.userns = sovereign_core::domain::UsernsMode::parse(userns)?;
            }
            if let Some(ro) = rt.read_only_root {
                cfg.read_only_root = ro;
            }
            if let Some(ref net) = rt.network {
                let pol = net.policy.as_deref().unwrap_or("isolated");
                cfg.network = match pol {
                    "egress" => {
                        let allow = net
                            .allow
                            .iter()
                            .map(|r| sovereign_core::domain::EgressRule {
                                cidr: r.cidr.clone(),
                                port: r.port,
                            })
                            .collect();
                        sovereign_core::domain::NetworkPolicy::Egress { allow }
                    }
                    _ => sovereign_core::domain::NetworkPolicy::Isolated,
                };
            }
            if let Some(ref ports) = rt.ports {
                let pol = ports.policy.as_deref().unwrap_or("none");
                cfg.ports = match pol {
                    "allowlist" => sovereign_core::domain::PortPolicy::Allowlist(ports.allow.clone()),
                    _ => sovereign_core::domain::PortPolicy::None,
                };
            }
        }
        cfg.mounts = self
            .mounts
            .iter()
            .map(|m| {
                sovereign_core::domain::MountSpec::new(
                    &m.source,
                    &m.target,
                    m.read_only.unwrap_or(false),
                )
            })
            .collect();
        Ok(cfg)
    }
}

/// True iff `s` is a non-empty DNS-label safe string. DNS
/// labels are 1-63 chars of `[a-z0-9-]`, not starting or ending
/// with `-`. We use this for the app name (it's a vhost prefix
/// + a Docker container name prefix).
fn is_dns_label_safe(s: &str) -> bool {
    if s.is_empty() || s.len() > 63 {
        return false;
    }
    if s.starts_with('-') || s.ends_with('-') {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Parse a duration string of the form `<N><unit>` where `unit`
/// is `s`, `m`, or `h`. The V0 deploy use case only supports
/// `s`; the others are accepted but treated as seconds in V0.
fn parse_grace_period(s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Err("must be non-empty (e.g. `10s`)".into());
    }
    let (num, unit) = s.split_at(
        s.find(|c: char| !c.is_ascii_digit())
            .ok_or_else(|| "missing unit (e.g. `s`); got a bare number".to_string())?,
    );
    let n: u64 = num
        .parse()
        .map_err(|_| format!("not a positive integer: `{num}`"))?;
    if n == 0 {
        return Err("must be > 0".into());
    }
    match unit {
        "s" | "m" | "h" => Ok(()),
        other => Err(format!("unknown unit `{other}`; expected `s`, `m`, or `h`")),
    }
}

/// Parse a deploy window string of the form `"HH:MM-HH:MM TZ"`.
/// Examples: `"09:00-17:00 UTC"`, `"08:30-18:30 America/New_York"`.
fn parse_deploy_window(s: &str) -> Result<(), String> {
    // Split on space to get time range and timezone
    let parts: Vec<&str> = s.splitn(2, ' ').collect();
    if parts.len() != 2 {
        return Err("must be `HH:MM-HH:MM TZ` (e.g. `09:00-17:00 UTC`)".into());
    }
    let time_range = parts[0];
    let tz = parts[1];

    // Parse time range
    let range_parts: Vec<&str> = time_range.splitn(2, '-').collect();
    if range_parts.len() != 2 {
        return Err("time range must be `HH:MM-HH:MM`".into());
    }
    let start = parse_time(range_parts[0])?;
    let end = parse_time(range_parts[1])?;

    if start >= end {
        return Err("start time must be before end time".into());
    }

    // Validate timezone (basic check)
    if tz.is_empty() {
        return Err("timezone must not be empty".into());
    }

    Ok(())
}

/// Parse a time string of the form `"HH:MM"`.
fn parse_time(s: &str) -> Result<u32, String> {
    let parts: Vec<&str> = s.splitn(2, ':').collect();
    if parts.len() != 2 {
        return Err(format!("time must be `HH:MM`; got `{s}`"));
    }
    let hour: u32 = parts[0]
        .parse()
        .map_err(|_| format!("invalid hour in `{s}`"))?;
    let min: u32 = parts[1]
        .parse()
        .map_err(|_| format!("invalid minute in `{s}`"))?;
    if hour > 23 {
        return Err(format!("hour must be 0-23; got {hour}"));
    }
    if min > 59 {
        return Err(format!("minute must be 0-59; got {min}"));
    }
    Ok(hour * 60 + min)
}

/// True iff `s` looks like a Docker image reference:
///   - `[registry/]name[:tag][@digest]`
///   - registry is optional
///   - name is required and must be lowercase alphanumeric + `_-./`
///   - tag is optional; if present, it's `[A-Za-z0-9_.-]+`
///   - digest is optional; if present, it's `sha256:<64 hex>`
///
/// This is a permissive check; the real validation is at
/// deploy time when Docker tries to pull the image. The V0
/// validator just catches obviously-wrong references.
fn is_valid_image_ref(s: &str) -> bool {
    if s.is_empty() || s.len() > 255 {
        return false;
    }
    // Split off the digest first.
    let (rest, _digest_ok) = match s.split_once('@') {
        Some((rest, digest)) => (
            rest,
            digest.starts_with("sha256:") && digest.len() == 7 + 64,
        ),
        None => (s, true),
    };
    // Split off the tag.
    let (name, _tag_ok) = match rest.split_once(':') {
        Some((name, tag)) => {
            let tag_ok = !tag.is_empty()
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-');
            (name, tag_ok)
        }
        None => (rest, true),
    };
    // The name is `[registry/]path`. Each component is allowed
    // to contain `[a-z0-9_.-]+` (the `.` lets us accept
    // `ghcr.io`, `docker.io`, `registry.gitlab.com`); the first
    // component is the registry iff it contains a `.` or `:`.
    // We don't try to be more strict than that here — the real
    // validation happens at deploy time when Docker tries to
    // pull the ref.
    name.split('/').all(|part| {
        !part.is_empty()
            && part.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' || c == '.'
            })
    }) && _digest_ok
        && _tag_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_yaml() -> &'static str {
        r#"
name: myapp
framework: fastapi
port: 8000
health_path: /health
strategy: bluegreen
shutdown_grace_period: 10s
image: ghcr.io/you/myapp:v1.2.3
build_cmd: "pip install -r requirements.txt"
run_cmd: "uvicorn main:app --host 0.0.0.0 --port 8000"
"#
    }

    #[test]
    fn parses_minimal_valid_yaml() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        let cfg = validate(yaml).unwrap();
        assert_eq!(cfg.name, "myapp");
        assert_eq!(cfg.framework, "fastapi");
        assert_eq!(cfg.port, 8000);
        assert_eq!(cfg.health_path, "/health");
        // Defaults kick in for the optional fields.
        assert_eq!(cfg.strategy, "bluegreen");
        assert_eq!(cfg.shutdown_grace_period, "10s");
        assert_eq!(cfg.image, None);
        assert_eq!(cfg.build_cmd, None);
        assert_eq!(cfg.run_cmd, None);
    }

    #[test]
    fn parses_full_yaml() {
        let cfg = validate(valid_yaml()).unwrap();
        assert_eq!(cfg.image.as_deref(), Some("ghcr.io/you/myapp:v1.2.3"));
        assert_eq!(
            cfg.build_cmd.as_deref(),
            Some("pip install -r requirements.txt")
        );
    }

    #[test]
    fn rejects_missing_name() {
        let yaml = "framework: fastapi\nport: 8000\nhealth_path: /health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("`name`")));
    }

    #[test]
    fn rejects_invalid_name() {
        // uppercase
        let yaml = "name: MyApp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("DNS-label safe")));
        // leading dash
        let yaml = "name: -myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("DNS-label safe")));
    }

    #[test]
    fn rejects_zero_port() {
        let yaml = "name: myapp\nframework: fastapi\nport: 0\nhealth_path: /health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("port")));
    }

    #[test]
    fn rejects_health_path_without_slash() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("health_path")));
    }

    #[test]
    fn rejects_unknown_framework() {
        let yaml = "name: myapp\nframework: rocket\nport: 8000\nhealth_path: /health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("framework")));
    }

    /// The `database:` block is optional — an app with no external
    /// database is the common case.
    #[test]
    fn accepts_a_config_without_a_database_block() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        let cfg = validate(yaml).expect("must validate");
        assert!(cfg.database.is_none());
    }

    /// A `database:` block naming postgres is read and validated.
    #[test]
    fn accepts_a_postgres_database_block() {
        let yaml = "name: shop\nframework: generic\nport: 8080\nhealth_path: /health\n\
                    database:\n  type: postgres\n  url_ref: SHOP_DB\n";
        let cfg = validate(yaml).expect("must validate");
        let db = cfg.database.expect("the database block must be parsed");
        assert_eq!(db.db_type, "postgres");
        assert_eq!(db.url_ref, "SHOP_DB");
    }

    /// Policy checks read the documented lock timeout from the canonical
    /// `database.pool` path. Missing pool configuration remains valid YAML,
    /// but the PostgreSQL policy will deny it at deploy time.
    #[test]
    fn accepts_postgres_pool_lock_timeout() {
        let yaml = "name: shop\nframework: generic\nport: 8080\nhealth_path: /health\n\
                    database:\n  type: postgres\n  pool:\n    lock_timeout: 5s\n";
        let cfg = validate(yaml).expect("database pool lock timeout must parse");
        let db = cfg.database.expect("the database block must be parsed");
        let pool = db.pool.expect("the database pool must be parsed");
        assert_eq!(pool.lock_timeout.as_deref(), Some("5s"));
    }

    #[test]
    fn database_resource_id_is_parsed_for_signed_policy_evidence() {
        let yaml = "name: shop\nframework: generic\nport: 8080\nhealth_path: /health\n\
                    database:\n  type: postgres\n  resource_id: pg-prod-01\n";
        let cfg = validate(yaml).expect("resource ID must be accepted");
        assert_eq!(cfg.database.unwrap().resource_id.as_deref(), Some("pg-prod-01"));
    }

    /// `url_ref` defaults to `DATABASE_URL` — the name the README
    /// and the product docs use everywhere.
    #[test]
    fn database_url_ref_defaults_to_database_url() {
        let yaml = "name: shop\nframework: generic\nport: 8080\nhealth_path: /health\n\
                    database:\n  type: postgres\n";
        let cfg = validate(yaml).expect("must validate");
        let db = cfg.database.expect("the database block must be parsed");
        assert_eq!(db.url_ref, "DATABASE_URL");
    }

    /// An engine the backup code cannot dump is rejected at config
    /// time, not at backup time.
    #[test]
    fn rejects_an_unknown_database_type() {
        let yaml = "name: shop\nframework: generic\nport: 8080\nhealth_path: /health\n\
                    database:\n  type: mysql\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("database.type")));
    }

    #[test]
    fn warns_on_v1_strategy() {
        // rolling is a V1+ strategy; V0 validates the spelling
        // but emits a warning that V0 will fall back to
        // bluegreen. This is what the operator wants — a
        // graceful path forward, not a hard fail.
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nstrategy: rolling\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.contains("V1+") || e.contains("rolling")));
    }

    #[test]
    fn rejects_invalid_grace_period() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nshutdown_grace_period: forever\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.contains("grace_period") || e.contains("unit")));
    }

    #[test]
    fn accepts_alpine_image() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nimage: alpine:3.20\n";
        validate(yaml).unwrap();
    }

    #[test]
    fn accepts_ghcr_image() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nimage: ghcr.io/owner/app:v1.2.3\n";
        validate(yaml).unwrap();
    }

    #[test]
    fn accepts_image_with_digest() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nimage: alpine@sha256:0000000000000000000000000000000000000000000000000000000000000000\n";
        validate(yaml).unwrap();
    }

    #[test]
    fn rejects_image_with_invalid_chars() {
        let yaml =
            "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nimage: BAD IMAGE\n";
        let errs = validate(yaml).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("image")));
    }

    #[test]
    fn unknown_top_level_fields_are_rejected() {
        // Apps & Deploy: unknown fields fail at the schema layer. A
        // typo like `healty_path` used to silently configure the
        // default and pull the rug at deploy time.
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nunknown_field: future\n";
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.to_lowercase().contains("unknown field")),
            "expected an unknown-field error, got: {errs:?}"
        );
    }

    #[test]
    fn unknown_nested_source_fields_are_rejected() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\nsource:\n  deploy_mode: pull\n  replics: 2\n";
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.to_lowercase().contains("unknown field")),
            "expected an unknown-field error for the `source:` block, got: {errs:?}"
        );
    }

    #[test]
    fn unknown_nested_database_fields_are_rejected() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\ndatabase:\n  type: postgres\n  username: root\n";
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.to_lowercase().contains("unknown field")),
            "expected an unknown-field error for the `database:` block, got: {errs:?}"
        );
    }

    #[test]
    fn api_version_absent_still_validates() {
        let yaml = "name: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        validate(yaml).unwrap();
    }

    #[test]
    fn api_version_sovereign_v1_validates() {
        let yaml = "apiVersion: sovereign/v1\nname: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        let cfg = validate(yaml).unwrap();
        assert_eq!(cfg.api_version.as_deref(), Some("sovereign/v1"));
    }

    #[test]
    fn api_version_from_a_newer_spec_is_rejected_wholesale() {
        // A v2 file must not be half-interpreted: one clear error.
        let yaml = "apiVersion: sovereign/v2\nname: myapp\nframework: fastapi\nport: 8000\nhealth_path: /health\n";
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("sovereign/v1") && e.contains("apiVersion")),
            "expected a clear apiVersion rejection, got: {errs:?}"
        );
    }

    /// Round-trip: a validated config serializes without a null
    /// `apiVersion` line (skip_serializing_if keeps old files' shape)
    /// and deserializes again unchanged.
    #[test]
    fn round_trip_keeps_api_version_absent() {
        let yaml = "name: myapp\nframework: generic\nport: 8080\nhealth_path: /health\n";
        let cfg = validate(yaml).unwrap();
        let text = serde_yaml::to_string(&cfg).unwrap();
        assert!(!text.contains("apiVersion"));
        validate(&text).unwrap();
    }

    #[test]
    fn dns_label_safe_accepts_valid() {
        assert!(is_dns_label_safe("myapp"));
        assert!(is_dns_label_safe("my-app"));
        assert!(is_dns_label_safe("app123"));
        assert!(is_dns_label_safe("a"));
    }

    #[test]
    fn dns_label_safe_rejects_invalid() {
        assert!(!is_dns_label_safe(""));
        assert!(!is_dns_label_safe("MyApp"));
        assert!(!is_dns_label_safe("-myapp"));
        assert!(!is_dns_label_safe("myapp-"));
        assert!(!is_dns_label_safe("my_app"));
        assert!(!is_dns_label_safe(&"a".repeat(64)));
    }

    #[test]
    fn grace_period_parser_accepts_known_units() {
        assert!(parse_grace_period("10s").is_ok());
        assert!(parse_grace_period("1m").is_ok());
        assert!(parse_grace_period("2h").is_ok());
    }

    #[test]
    fn grace_period_parser_rejects_invalid() {
        assert!(parse_grace_period("").is_err());
        assert!(parse_grace_period("10").is_err());
        assert!(parse_grace_period("0s").is_err());
        assert!(parse_grace_period("10x").is_err());
        assert!(parse_grace_period("forever").is_err());
    }

    #[test]
    fn validate_path_reads_file() {
        let dir = std::env::temp_dir().join(format!("sovereign-validate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.yaml");
        std::fs::write(&path, valid_yaml()).unwrap();
        let cfg = validate_path(&path).unwrap();
        assert_eq!(cfg.name, "myapp");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn validate_path_errors_on_missing_file() {
        let path = std::path::PathBuf::from("/nonexistent/app.yaml");
        let errs = validate_path(&path).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("cannot read")));
    }
}

#[cfg(test)]
mod proptests {
    //! Property tests for the `app.yaml` parser.
    //!
    //! Every function here reads operator-supplied config — `sovereign init`
    //! renders it, `sovereign validate` re-reads it, and deploy parses it —
    //! so a panic in any of them is a denial of service against config
    //! handling.
    //!
    //! This module is deliberately in `src/` rather than `tests/`: the
    //! `sovereign` crate is binary-only, so there is no lib target for an
    //! integration test to link against, and cargo-fuzz cannot reach these
    //! functions either (it needs a lib target too). Property tests are the
    //! only coverage tool available for this parser.
    //!
    //! Invariants covered:
    //!
    //!   * **Totality**: none of the parsers, and not `validate` itself,
    //!     panic on any input — arbitrary UTF-8, multi-byte included.
    //!   * **`split_at` stays on a char boundary**: `parse_grace_period`
    //!     splits the numeric prefix at an index from `str::find`, which is
    //!     always a boundary. This is the exact shape of the bug fixed in
    //!     `sovereign-auth`'s `parse_ttl`, which used `split_at(len() - 1)`
    //!     and panicked on a multi-byte final character; these properties
    //!     pin that this parser cannot regress the same way.
    //!   * **Bounded success**: `parse_time` only ever accepts 0..=1439
    //!     minutes, and `is_dns_label_safe` only ever accepts <= 63 bytes
    //!     with no leading/trailing `-`.
    //!   * **Accepted configs satisfy their own validator**: whenever
    //!     `validate` returns `Ok`, the config still passes every check
    //!     that `validate` applies (no way to accept a config the next
    //!     call would reject).

    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Totality: `validate` walks serde_yaml plus every sub-validator,
        /// so it is the broadest single entry point in this module.
        #[test]
        fn validate_never_panics(yaml in ".*") {
            let _ = validate(&yaml);
        }

        #[test]
        fn parse_grace_period_never_panics(s in ".*") {
            let _ = parse_grace_period(&s);
        }

        #[test]
        fn parse_deploy_window_never_panics(s in ".*") {
            let _ = parse_deploy_window(&s);
        }

        #[test]
        fn parse_time_never_panics(s in ".*") {
            let _ = parse_time(&s);
        }

        #[test]
        fn dns_label_never_panics(s in ".*") {
            let _ = is_dns_label_safe(&s);
        }

        #[test]
        fn image_ref_never_panics(s in ".*") {
            let _ = is_valid_image_ref(&s);
        }

        /// The regression guard for the `parse_ttl` bug class: feed
        /// arbitrary *characters* (not bytes) so the input is guaranteed
        /// to contain multi-byte UTF-8, which is precisely what made the
        /// byte-index `split_at` panic.
        #[test]
        fn parse_grace_period_handles_multibyte(
            chars in proptest::collection::vec(any::<char>(), 0..24)
        ) {
            let s: String = chars.into_iter().collect();
            let _ = parse_grace_period(&s);
        }

        #[test]
        fn parse_deploy_window_handles_multibyte(
            chars in proptest::collection::vec(any::<char>(), 0..24)
        ) {
            let s: String = chars.into_iter().collect();
            let _ = parse_deploy_window(&s);
        }

        /// A successful time parse is always a real minute-of-day.
        #[test]
        fn parse_time_success_is_bounded(s in ".*") {
            if let Ok(minutes) = parse_time(&s) {
                prop_assert!(minutes <= 23 * 60 + 59, "got {minutes} minutes");
            }
        }

        /// An accepted app name satisfies every constraint `validate`
        /// claims to enforce for it.
        #[test]
        fn dns_label_accepted_implies_its_constraints(s in ".*") {
            if is_dns_label_safe(&s) {
                prop_assert!(!s.is_empty(), "empty string accepted");
                prop_assert!(s.len() <= 63, "over-length accepted: {}", s.len());
                prop_assert!(!s.starts_with('-'), "leading `-` accepted: {s}");
                prop_assert!(!s.ends_with('-'), "trailing `-` accepted: {s}");
                prop_assert!(
                    s.chars().all(|c| c.is_ascii_lowercase()
                        || c.is_ascii_digit() || c == '-'),
                    "non DNS-label char accepted: {s}"
                );
            }
        }

        /// End-to-end: a config `validate` accepts still satisfies every
        /// check `validate` performs, so validation is stable rather than
        /// "accept now, reject on the next call".
        ///
        /// The generated values are deliberately shaped to be valid: the
        /// name is prefixed `app` so it can never collide with a YAML
        /// 1.1 bool/null scalar (`no`, `on`, `true`...), which would fail
        /// to deserialize into `String` and vacuous the property.
        #[test]
        fn accepted_configs_satisfy_their_own_validator(
            name in proptest::string::string_regex("app[a-z0-9]{0,59}").unwrap(),
            port in 1u16..=65535,
            health in proptest::string::string_regex("/[a-z0-9-]{0,12}").unwrap(),
        ) {
            let yaml = format!(
                "name: {name}\nframework: fastapi\nport: {port}\nhealth_path: {health}\n"
            );
            let cfg = validate(&yaml).expect("generated config must validate");

            prop_assert!(is_dns_label_safe(&cfg.name), "name: {}", cfg.name);
            prop_assert!(cfg.port != 0, "port: {}", cfg.port);
            prop_assert!(
                cfg.health_path.starts_with('/'),
                "health_path: {}",
                cfg.health_path
            );
            prop_assert!(
                KNOWN_FRAMEWORKS.contains(&cfg.framework.as_str()),
                "framework: {}",
                cfg.framework
            );
            prop_assert!(
                parse_grace_period(&cfg.shutdown_grace_period).is_ok(),
                "shutdown_grace_period: {}",
                cfg.shutdown_grace_period
            );
        }
    }

    #[test]
    fn runtime_config_roundtrips_every_field() {
        let yaml = r#"
name: myapp
framework: fastapi
port: 8000
health_path: /health
runtime:
  cpu: "1.5 cores"
  memory: "512MiB"
  pids: 500
  network:
    policy: egress
    allow:
      - cidr: 10.0.0.0/8
        port: 443
  ports:
    policy: allowlist
    allow: [8000, 8443]
  userns: host
  read_only_root: true
mounts:
  - source: data/uploads
    target: /var/data/uploads
    read_only: false
"#;
        let cfg = validate(yaml).expect("runtime config must validate");
        let rt = cfg.to_runtime_config().expect("convert to runtime config");
        assert_eq!(rt.cpu_quota.unwrap().cores(), 1.5);
        assert_eq!(rt.memory_max.unwrap().as_mib(), 512);
        assert_eq!(rt.pids_max, Some(500));
        assert!(matches!(rt.network, sovereign_core::domain::NetworkPolicy::Egress { .. }));
        assert!(matches!(rt.ports, sovereign_core::domain::PortPolicy::Allowlist(ref p) if p == &[8000, 8443]));
        assert_eq!(rt.userns, sovereign_core::domain::UsernsMode::Host);
        assert!(rt.read_only_root);
        assert_eq!(rt.mounts.len(), 1);
        assert_eq!(rt.mounts[0].source, "data/uploads");
        assert_eq!(rt.mounts[0].target, "/var/data/uploads");
    }

    #[test]
    fn unknown_nested_runtime_fields_are_rejected() {
        let yaml = r#"
name: myapp
framework: fastapi
port: 8000
health_path: /health
runtime:
  cpu: 1.5
  unknown_knob: true
"#;
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter().any(|e| e.to_lowercase().contains("unknown field")),
            "expected unknown field error, got {errs:?}"
        );
    }

    #[test]
    fn unknown_nested_mount_fields_are_rejected() {
        let yaml = r#"
name: myapp
framework: fastapi
port: 8000
health_path: /health
mounts:
  - source: data
    target: /data
    unknown_mount_field: 123
"#;
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter().any(|e| e.to_lowercase().contains("unknown field")),
            "expected unknown field error, got {errs:?}"
        );
    }

    #[test]
    fn mount_source_outside_app_data_root_is_rejected() {
        let yaml = r#"
name: myapp
framework: fastapi
port: 8000
health_path: /health
mounts:
  - source: /etc/shadow
    target: /data/shadow
"#;
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("forbidden system path") || e.contains("must reside under")),
            "expected mount source error, got {errs:?}"
        );
    }

    #[test]
    fn duplicate_mount_targets_are_rejected() {
        let yaml = r#"
name: myapp
framework: fastapi
port: 8000
health_path: /health
mounts:
  - source: data/a
    target: /data
  - source: data/b
    target: /data
"#;
        let errs = validate(yaml).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("duplicate target path")),
            "expected duplicate target error, got {errs:?}"
        );
    }
}
