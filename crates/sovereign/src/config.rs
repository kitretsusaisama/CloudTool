//! Daemon configuration: `sovereign.toml` loaded via figment.
//!
//! Sources, lowest to highest precedence:
//!   1. built-in defaults (the listen address defaults to
//!      `127.0.0.1:8443`)
//!   2. a TOML file — the `--config` path, else `$SOVEREIGN_CONFIG`,
//!      else `/etc/sovereign/sovereign.toml` when it exists
//!   3. `SOVEREIGN_*` environment variables (`SOVEREIGN_LISTEN`)
//!   4. the `--listen` CLI flag (applied by the caller, not here)
//!
//! An explicitly requested file that does not exist is an error: a
//! typo'd `--config` must not silently run with defaults.

use std::path::{Path, PathBuf};

use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};

/// The daemon's HTTP listen address, e.g. `"127.0.0.1:8443"`.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8443";

/// Default config path (matches `ConfigurationDirectory=sovereign` in
/// the systemd unit).
pub const DEFAULT_CONFIG_PATH: &str = "/etc/sovereign/sovereign.toml";

/// Values the daemon reads from config. Every field is optional so an
/// empty file (or no file at all) is valid.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonConfig {
    /// HTTP listen address.
    pub listen: Option<String>,
    /// Which public ingress engine drives route changes on this
    /// server (`caddy` | `nginx`). Absent means "whatever the
    /// server's audited hosting mode says" — never an implicit
    /// engine switch during an upgrade (V0.6 hosting blueprint §2).
    /// Env override: `SOVEREIGN_PROXY_ENGINE`.
    pub proxy_engine: Option<String>,
}

impl DaemonConfig {
    /// Load config from the optional explicit path (falling back to
    /// `$SOVEREIGN_CONFIG`, then the default path when present),
    /// overlaid with `SOVEREIGN_*` env vars.
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, String> {
        let (path, explicit) = resolve_path(explicit_path);

        // Base layer: all-None defaults under Profile::Default, so a
        // missing file/env still extracts a valid (empty) config.
        let mut figment = Figment::from(Serialized::defaults(DaemonConfig::default()));
        if let Some(p) = path {
            if explicit && !p.is_file() {
                return Err(format!("config file not found: {}", p.display()));
            }
            if p.is_file() {
                figment = figment.merge(Toml::file(&p));
            }
        }

        figment
            .merge(Env::prefixed("SOVEREIGN_"))
            .extract()
            .map_err(|e| format!("invalid config: {e}"))
    }
}

/// Which config file (if any) to read, and whether it was requested
/// explicitly (must exist) or probed (may be absent).
fn resolve_path(explicit: Option<&Path>) -> (Option<PathBuf>, bool) {
    if let Some(p) = explicit {
        return (Some(p.to_path_buf()), true);
    }
    if let Some(p) = std::env::var_os("SOVEREIGN_CONFIG") {
        return (Some(PathBuf::from(p)), true);
    }
    let default = Path::new(DEFAULT_CONFIG_PATH);
    (default.exists().then(|| default.to_path_buf()), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "").unwrap();
        let cfg = DaemonConfig::load(Some(&p)).unwrap();
        assert_eq!(cfg, DaemonConfig::default());
    }

    #[test]
    fn toml_listen_is_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "listen = \"0.0.0.0:9000\"\n").unwrap();
        let cfg = DaemonConfig::load(Some(&p)).unwrap();
        assert_eq!(cfg.listen.as_deref(), Some("0.0.0.0:9000"));
    }

    #[test]
    fn toml_proxy_engine_is_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "proxy_engine = \"nginx\"\n").unwrap();
        let cfg = DaemonConfig::load(Some(&p)).unwrap();
        assert_eq!(cfg.proxy_engine.as_deref(), Some("nginx"));
    }

    #[test]
    fn proxy_engine_env_maps_to_the_key() {
        // SOVEREIGN_PROXY_ENGINE must land in `proxy_engine` through
        // the prefixed-Env layer — this is the documented escape
        // hatch for engine selection.
        let _guard = crate::test_support::env_lock_sync();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "proxy_engine = \"caddy\"\n").unwrap();
        std::env::set_var("SOVEREIGN_PROXY_ENGINE", "nginx");
        let cfg = DaemonConfig::load(Some(&p)).unwrap();
        std::env::remove_var("SOVEREIGN_PROXY_ENGINE");
        assert_eq!(
            cfg.proxy_engine.as_deref(),
            Some("nginx"),
            "env must override the file"
        );
    }

    #[test]
    fn explicit_missing_file_is_an_error() {
        let err = DaemonConfig::load(Some(Path::new("Z:\\definitely\\not\\here\\sovereign.toml")))
            .unwrap_err();
        assert!(err.contains("not found"), "got: {err}");
    }

    #[test]
    fn malformed_toml_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "listen = [\n").unwrap();
        let err = DaemonConfig::load(Some(&p)).unwrap_err();
        assert!(err.contains("invalid config"), "got: {err}");
    }

    #[test]
    fn env_overrides_toml() {
        // Env is the documented override layer; it must win over the
        // file. Uses the shared env lock so parallel tests don't race.
        let guard = crate::test_support::env_lock_sync();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "listen = \"127.0.0.1:1111\"\n").unwrap();
        std::env::set_var("SOVEREIGN_LISTEN", "127.0.0.1:2222");
        let cfg = DaemonConfig::load(Some(&p)).unwrap();
        std::env::remove_var("SOVEREIGN_LISTEN");
        drop(guard);
        assert_eq!(cfg.listen.as_deref(), Some("127.0.0.1:2222"));
    }

    #[test]
    fn unknown_keys_are_tolerated() {
        // Forward compatibility: a newer installer may write keys this
        // build doesn't know; the daemon must not refuse to boot.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sovereign.toml");
        std::fs::write(&p, "listen = \"127.0.0.1:8443\"\nfuture_knob = true\n").unwrap();
        let cfg = DaemonConfig::load(Some(&p)).unwrap();
        assert_eq!(cfg.listen.as_deref(), Some("127.0.0.1:8443"));
    }
}
