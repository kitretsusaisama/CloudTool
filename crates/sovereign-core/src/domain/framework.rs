//! Per-framework resource hints. The auto-optimize use case
//! (`sovereign-core/src/use_cases/optimize.rs`) consults this
//! table to translate observed 5-minute metric windows into
//! container resource limits + runtime env vars.
//!
//! Adding a new framework is a one-row change: detect it in
//! `commands_init::detect_framework` (the existing
//! framework detector) and add a row to the `FrameworkHints`
//! table below.

use serde::{Deserialize, Serialize};

/// The framework family. The discriminator is the runtime
/// (JVM, Python, Node, Go, PHP, .NET). This matches the six
/// per-runtime formulas in the V1.0 design doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrameworkFamily {
    Jvm,
    Python,
    Node,
    Go,
    Php,
    Dotnet,
    /// A binary that we don't recognize. The optimizer falls
    /// back to a default profile (request = p50, limit = p99
    /// + 20%) and sets no runtime env vars.
    Static,
}

impl std::fmt::Display for FrameworkFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Jvm => "jvm",
            Self::Python => "python",
            Self::Node => "node",
            Self::Go => "go",
            Self::Php => "php",
            Self::Dotnet => "dotnet",
            Self::Static => "static",
        };
        f.write_str(s)
    }
}

impl std::str::FromStr for FrameworkFamily {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "jvm" | "java" | "spring" | "quarkus" | "micronaut" => Ok(Self::Jvm),
            "python" | "django" | "flask" | "fastapi" | "uvicorn" | "gunicorn" => Ok(Self::Python),
            "node" | "nodejs" | "express" | "next" | "nest" => Ok(Self::Node),
            "go" | "golang" => Ok(Self::Go),
            "php" | "php-fpm" | "laravel" | "symfony" => Ok(Self::Php),
            "dotnet" | ".net" | "aspnet" => Ok(Self::Dotnet),
            "static" | "binary" | "c" | "rust" | "go-static" => Ok(Self::Static),
            other => Err(format!("unknown framework `{other}`")),
        }
    }
}

/// A row in the framework-hint table. The optimizer computes
/// the final values from the row's `compute` function.
#[derive(Debug, Clone)]
pub struct FrameworkHints {
    pub family: FrameworkFamily,
    /// Container memory request, in MiB. The optimizer tunes
    /// this to the p50 observed RSS.
    pub mem_request_mib: u32,
    /// Container memory limit, in MiB. The optimizer tunes this
    /// to p99 + 20% headroom (capped at the family default).
    pub mem_limit_mib: u32,
    /// Container CPU millicore request. The optimizer tunes
    /// this to p50 observed CPU usage.
    pub cpu_request_milli: u32,
    /// Container CPU millicore limit. The optimizer tunes this
    /// to p99 + 20% headroom (capped at the family default).
    pub cpu_limit_milli: u32,
    /// Runtime env vars to inject. The optimizer sets
    /// `-Xmx`, `GOMEMLIMIT`, etc. based on the family's
    /// formula.
    pub env: Vec<(String, String)>,
    /// Worker process formula, if applicable (gunicorn,
    /// uvicorn, php-fpm). The optimizer sets the worker count
    /// env var.
    pub worker_env: Option<(String, String)>,
    /// Family-specific default. Used as a fallback when the
    /// metric window is too short to compute a recommendation.
    pub default_workers: u32,
}

/// Look up hints for a framework name. The lookup is
/// case-insensitive and accepts common aliases
/// (`spring`, `django`, etc.).
pub fn hints_for(framework: &str) -> Option<FrameworkHints> {
    let family: FrameworkFamily = framework.parse().ok()?;
    Some(defaults_for(family))
}

pub fn defaults_for(family: FrameworkFamily) -> FrameworkHints {
    match family {
        FrameworkFamily::Jvm => FrameworkHints {
            family,
            mem_request_mib: 512,
            mem_limit_mib: 1024,
            cpu_request_milli: 250,
            cpu_limit_milli: 1000,
            env: vec![(
                "JAVA_TOOL_OPTIONS".to_string(),
                "-XX:+UseG1GC -XX:MaxRAMPercentage=70.0".to_string(),
            )],
            worker_env: None,
            default_workers: 1,
        },
        FrameworkFamily::Python => FrameworkHints {
            family,
            mem_request_mib: 256,
            mem_limit_mib: 512,
            cpu_request_milli: 250,
            cpu_limit_milli: 1000,
            env: vec![],
            worker_env: Some(("WEB_CONCURRENCY".to_string(), "2".to_string())),
            default_workers: 2,
        },
        FrameworkFamily::Node => FrameworkHints {
            family,
            mem_request_mib: 256,
            mem_limit_mib: 512,
            cpu_request_milli: 250,
            cpu_limit_milli: 1000,
            env: vec![
                (
                    "NODE_OPTIONS".to_string(),
                    "--max-old-space-size=358".to_string(),
                ),
                ("UV_THREADPOOL_SIZE".to_string(), "4".to_string()),
            ],
            worker_env: None,
            default_workers: 1,
        },
        FrameworkFamily::Go => FrameworkHints {
            family,
            mem_request_mib: 128,
            mem_limit_mib: 256,
            cpu_request_milli: 200,
            cpu_limit_milli: 1000,
            env: vec![("GOMEMLIMIT".to_string(), "180MiB".to_string())],
            worker_env: None,
            default_workers: 1,
        },
        FrameworkFamily::Php => FrameworkHints {
            family,
            mem_request_mib: 128,
            mem_limit_mib: 256,
            cpu_request_milli: 200,
            cpu_limit_milli: 1000,
            env: vec![],
            worker_env: Some(("PM_MAX_CHILDREN".to_string(), "4".to_string())),
            default_workers: 4,
        },
        FrameworkFamily::Dotnet => FrameworkHints {
            family,
            mem_request_mib: 256,
            mem_limit_mib: 512,
            cpu_request_milli: 250,
            cpu_limit_milli: 1000,
            env: vec![
                (
                    "DOTNET_GCHeapHardLimit".to_string(),
                    "0xC0000000".to_string(),
                ),
                ("DOTNET_GCConserveMemory".to_string(), "9".to_string()),
            ],
            worker_env: None,
            default_workers: 1,
        },
        FrameworkFamily::Static => FrameworkHints {
            family,
            mem_request_mib: 64,
            mem_limit_mib: 128,
            cpu_request_milli: 100,
            cpu_limit_milli: 500,
            env: vec![],
            worker_env: None,
            default_workers: 1,
        },
    }
}

/// The result of running the auto-optimizer on a single app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppResourceProfile {
    pub framework: String,
    pub family: FrameworkFamily,
    pub mem_request_mib: u32,
    pub mem_limit_mib: u32,
    pub cpu_request_milli: u32,
    pub cpu_limit_milli: u32,
    pub env: Vec<(String, String)>,
    /// Plain-language diff of `before -> after` for the
    /// `sovereign optimize` dry-run.
    pub rationale: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_jvm() {
        assert_eq!(
            "spring".parse::<FrameworkFamily>().unwrap(),
            FrameworkFamily::Jvm
        );
        assert_eq!(
            "JAVA".parse::<FrameworkFamily>().unwrap(),
            FrameworkFamily::Jvm
        );
    }

    #[test]
    fn parse_python_aliases() {
        assert_eq!(
            "django".parse::<FrameworkFamily>().unwrap(),
            FrameworkFamily::Python
        );
        assert_eq!(
            "gunicorn".parse::<FrameworkFamily>().unwrap(),
            FrameworkFamily::Python
        );
    }

    #[test]
    fn parse_unknown_errors() {
        assert!("haskell".parse::<FrameworkFamily>().is_err());
    }

    #[test]
    fn hints_for_known_framework() {
        let h = hints_for("spring").unwrap();
        assert_eq!(h.family, FrameworkFamily::Jvm);
        assert!(h.mem_limit_mib >= h.mem_request_mib);
    }

    #[test]
    fn defaults_have_request_le_limit() {
        for f in [
            FrameworkFamily::Jvm,
            FrameworkFamily::Python,
            FrameworkFamily::Node,
            FrameworkFamily::Go,
            FrameworkFamily::Php,
            FrameworkFamily::Dotnet,
            FrameworkFamily::Static,
        ] {
            let h = defaults_for(f);
            assert!(h.mem_limit_mib >= h.mem_request_mib, "mem for {f}");
            assert!(h.cpu_limit_milli >= h.cpu_request_milli, "cpu for {f}");
        }
    }

    #[test]
    fn go_has_gomemlimit() {
        let h = defaults_for(FrameworkFamily::Go);
        let has = h.env.iter().any(|(k, _)| k == "GOMEMLIMIT");
        assert!(has, "Go default must set GOMEMLIMIT");
    }

    #[test]
    fn jvm_sets_g1gc() {
        let h = defaults_for(FrameworkFamily::Jvm);
        let to = h.env.iter().find(|(k, _)| k == "JAVA_TOOL_OPTIONS");
        assert!(to.is_some());
        assert!(to.unwrap().1.contains("G1GC"));
    }
}
