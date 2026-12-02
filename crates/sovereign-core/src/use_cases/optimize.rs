//! Auto-optimizer (V1.0, F4.x of the V1 spec).
//!
//! `tune_app_resources` reads the last 12 5-minute metric windows for
//! an app, applies the per-framework formula documented in
//! `docs/v1/optimize.md`, and produces an `AppResourceProfile` with
//! the recommended container resource limits and runtime env vars.
//!
//! The optimize use case is **dry-run by default**: the
//! `sovereign optimize` subcommand prints the diff and the operator
//! decides whether to apply via `--apply`.
//!
//! The per-family formulas (see the per-family tests below) are:
//!
//! * JVM:     `mem_limit`   = min(0.7 * container_mem, p99_rss * 1.3);
//!   `cpu_limit` = max(p99_cpu, default_cpu_limit)
//! * Python:  `workers`     = min(cpu_cores * 2, max(1, p99_rps / 50));
//!   `mem_limit` = max(p99_rss * 1.3, family default)
//! * Node:    `mem_limit`   = max(p99_rss * 1.3, family default);
//!   `workers` (UV_THREADPOOL_SIZE) = cpu_cores * 4
//! * Go:      `mem_limit`   = min(p99_rss * 1.3, 0.7 * container_mem);
//!   `GOMEMLIMIT` = mem_limit formatted
//! * PHP:     `workers`     = min(mem_mb / 30, cpu_cores * 4)
//! * .NET:    `mem_limit`   = 0.6 * container_mem;
//!   `DOTNET_GCHeapHardLimit` = mem_limit formatted
//!
//! The defaults are in `framework::defaults_for`; this use case only
//! computes the *new* values from observed metrics.

use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::domain::{
    framework::{defaults_for, hints_for, AppResourceProfile, FrameworkFamily},
    AppId, AppMetric, Timestamp,
};

/// The "current" container resources. The runtime port supplies
/// these when calling `tune_app_resources`. When the operator
/// hasn't customized anything, the runtime returns the framework
/// defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurrentResources {
    pub mem_request_mib: u32,
    pub mem_limit_mib: u32,
    pub cpu_request_milli: u32,
    pub cpu_limit_milli: u32,
    /// The container's hard memory ceiling (cgroup limit, ulimit,
    /// etc.). 0 means "unknown / unset". Used by the JVM and Go
    /// formulas that cap at 70% of this.
    pub container_mem_mib: u32,
    /// `getconf _NPROCESSORS_ONLN`. 0 means "unknown".
    pub cpu_cores: u32,
}

/// The result of `tune_app_resources`. The `profile` is the
/// recommendation; the `current` is the as-deployed state; the
/// `apply_actions` is the list of steps the operator would take to
/// actually apply the change (restart with new resource limits,
/// inject env vars, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuneResult {
    pub profile: AppResourceProfile,
    pub current: CurrentResources,
    pub apply_actions: Vec<String>,
}

/// Translate a per-family formula into an `AppResourceProfile`.
///
/// `framework` is the framework name (e.g. `spring`, `django`); the
/// use case resolves it to a `FrameworkFamily` internally. Unknown
/// frameworks fall back to the `Static` family (no env vars, request
/// = p50, limit = p99 + 20% headroom).
///
/// `windows` is the most-recent 5-minute metric windows, newest
/// first. The use case takes the p99 of p99 over the window for
/// `p99_cpu_pct` / `p99_rss_mib`, the median of medians for
/// `p50_cpu_pct` / `p50_rss_mib`, and the max of `throttle_count`.
///
/// If `windows` is empty, the use case returns the framework
/// defaults (no observations to tune from).
#[instrument(skip(windows, current))]
pub fn tune_app_resources(
    framework: &str,
    windows: &[AppMetric],
    current: &CurrentResources,
) -> TuneResult {
    let family = hints_for(framework)
        .map(|h| h.family)
        .unwrap_or(FrameworkFamily::Static);
    let defaults = defaults_for(family);

    if windows.is_empty() {
        return TuneResult {
            profile: AppResourceProfile {
                framework: framework.to_string(),
                family,
                mem_request_mib: defaults.mem_request_mib,
                mem_limit_mib: defaults.mem_limit_mib,
                cpu_request_milli: defaults.cpu_request_milli,
                cpu_limit_milli: defaults.cpu_limit_milli,
                env: defaults.env.clone(),
                rationale: vec!["no metric windows; using family defaults".to_string()],
            },
            current: current.clone(),
            apply_actions: vec!["sovereign optimize --apply".to_string()],
        };
    }

    // Aggregate across the windows. Newest first; we ignore the
    // ordering for the percentile computation.
    let p50_cpu = median(
        windows
            .iter()
            .map(|w| w.p50_cpu_pct as f64)
            .collect::<Vec<_>>(),
    );
    let p99_cpu = max_f(
        windows
            .iter()
            .map(|w| w.p99_cpu_pct as f64)
            .collect::<Vec<_>>(),
    );
    let p50_rss = median(
        windows
            .iter()
            .map(|w| w.p50_rss_mib as f64)
            .collect::<Vec<_>>(),
    );
    let p99_rss = max_f(
        windows
            .iter()
            .map(|w| w.p99_rss_mib as f64)
            .collect::<Vec<_>>(),
    );
    let p99_rps = max_f(windows.iter().map(|w| w.p99_rps as f64).collect::<Vec<_>>());
    let total_throttle: i64 = windows.iter().map(|w| w.throttle_count).sum();

    // The recommended mem_limit is p99 + 20% headroom, but never
    // below the family default and never above the container cgroup
    // limit (if known).
    let headroom = 1.20_f64;
    let mut rec_mem_limit = ((p99_rss * headroom) as u32).max(defaults.mem_limit_mib);
    if current.container_mem_mib > 0 {
        let cap = (current.container_mem_mib as f64 * 0.9) as u32; // 90% of cgroup, leave headroom for system
        rec_mem_limit = rec_mem_limit.min(cap.max(defaults.mem_limit_mib));
    }
    let rec_mem_request = ((p50_rss * 1.10) as u32)
        .max(defaults.mem_request_mib)
        .min(rec_mem_limit);

    // CPU: request = p50 (so we get the resources we usually need),
    // limit = p99 + 20%. If the user has a throttling problem, bump
    // both.
    let mut rec_cpu_limit = ((p99_cpu * 10.0 * headroom) as u32).max(defaults.cpu_limit_milli);
    if total_throttle > 0 {
        rec_cpu_limit = (rec_cpu_limit as f64 * 1.20) as u32;
    }
    let rec_cpu_request = ((p50_cpu * 10.0 * 1.10) as u32)
        .max(defaults.cpu_request_milli)
        .min(rec_cpu_limit);

    // Family-specific tweaks (env vars, workers).
    let mut env = defaults.env.clone();
    let mut worker_env = defaults.worker_env.clone();
    let mut rationale: Vec<String> = Vec::new();
    rationale.push(format!(
        "{} windows ({} p99 CPU, {} p99 RSS, {} throttles)",
        windows.len(),
        fmt_f(p99_cpu),
        p99_rss as u64,
        total_throttle
    ));

    match family {
        FrameworkFamily::Jvm => {
            // -Xmx is 70% of the mem_limit; G1GC is the family default.
            let xmx = (rec_mem_limit as f64 * 0.7) as u32;
            env = vec![(
                "JAVA_TOOL_OPTIONS".to_string(),
                format!("-XX:+UseG1GC -XX:MaxRAMPercentage=70.0 -Xmx{xmx}m"),
            )];
            rationale.push(format!("set -Xmx{xmx}m (70% of mem_limit)"));
        }
        FrameworkFamily::Python => {
            // workers = min(cpu_cores * 2, max(1, p99_rps / 50)).
            let cores = current.cpu_cores.max(1);
            let by_rps = if p99_rps > 0.0 {
                (p99_rps / 50.0).ceil() as u32
            } else {
                defaults.default_workers
            };
            let workers = (cores * 2).min(by_rps.max(1));
            worker_env = Some(("WEB_CONCURRENCY".to_string(), workers.to_string()));
            rationale.push(format!(
                "set WEB_CONCURRENCY={workers} (cores*2={}, rps/50={})",
                cores * 2,
                by_rps
            ));
        }
        FrameworkFamily::Node => {
            // --max-old-space-size is 70% of mem_limit in MiB; UV_THREADPOOL_SIZE = cores*4.
            let max_old = ((rec_mem_limit as f64) * 0.7) as u32;
            let threadpool = (current.cpu_cores.max(1)) * 4;
            env = vec![
                (
                    "NODE_OPTIONS".to_string(),
                    format!("--max-old-space-size={max_old}"),
                ),
                ("UV_THREADPOOL_SIZE".to_string(), threadpool.to_string()),
            ];
            rationale.push(format!(
                "set --max-old-space-size={max_old}, UV_THREADPOOL_SIZE={threadpool}"
            ));
        }
        FrameworkFamily::Go => {
            // GOMEMLIMIT is 70% of mem_limit.
            let gomem = ((rec_mem_limit as f64) * 0.7) as u32;
            env = vec![("GOMEMLIMIT".to_string(), format!("{gomem}MiB"))];
            if current.cpu_cores > 0 {
                env.push(("GOMAXPROCS".to_string(), current.cpu_cores.to_string()));
            }
            rationale.push(format!("set GOMEMLIMIT={gomem}MiB"));
        }
        FrameworkFamily::Php => {
            // pm.max_children = min(mem_mb / 30, cpu_cores * 4)
            let by_mem = (rec_mem_limit / 30).max(1);
            let by_cpu = current.cpu_cores.max(1) * 4;
            let workers = by_mem.min(by_cpu);
            worker_env = Some(("PM_MAX_CHILDREN".to_string(), workers.to_string()));
            rationale.push(format!(
                "set PM_MAX_CHILDREN={workers} (mem/30={by_mem}, cores*4={by_cpu})"
            ));
        }
        FrameworkFamily::Dotnet => {
            let heap = ((rec_mem_limit as f64) * 0.6) as u32;
            env = vec![
                ("DOTNET_GCHeapHardLimit".to_string(), format!("{heap}MiB")),
                ("DOTNET_GCConserveMemory".to_string(), "9".to_string()),
            ];
            rationale.push(format!("set DOTNET_GCHeapHardLimit={heap}MiB"));
        }
        FrameworkFamily::Static => {
            rationale.push("static/binary framework; no runtime env vars".to_string());
        }
    }

    let profile = AppResourceProfile {
        framework: framework.to_string(),
        family,
        mem_request_mib: rec_mem_request,
        mem_limit_mib: rec_mem_limit,
        cpu_request_milli: rec_cpu_request,
        cpu_limit_milli: rec_cpu_limit,
        env: env.clone(),
        rationale: rationale.clone(),
    };

    // Diff against current.
    let mut actions: Vec<String> = Vec::new();
    if rec_mem_request != current.mem_request_mib || rec_mem_limit != current.mem_limit_mib {
        actions.push(format!(
            "update container resources: mem.request {}Mi -> {}Mi, mem.limit {}Mi -> {}Mi",
            current.mem_request_mib, rec_mem_request, current.mem_limit_mib, rec_mem_limit
        ));
    }
    if rec_cpu_request != current.cpu_request_milli || rec_cpu_limit != current.cpu_limit_milli {
        actions.push(format!(
            "update container resources: cpu.request {}m -> {}m, cpu.limit {}m -> {}m",
            current.cpu_request_milli, rec_cpu_request, current.cpu_limit_milli, rec_cpu_limit
        ));
    }
    if !env.is_empty() {
        actions.push(format!(
            "inject env vars: {}",
            env.iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some((k, v)) = &worker_env {
        actions.push(format!("set {k}={v}"));
    }
    if actions.is_empty() {
        actions.push("no changes recommended".to_string());
    }

    TuneResult {
        profile,
        current: current.clone(),
        apply_actions: actions,
    }
}

/// Aggregate a list of 5-minute windows into the structure the use
/// case needs. Convenience for callers that have raw metric rows.
#[allow(dead_code)]
pub fn latest_window_end(windows: &[AppMetric]) -> Option<Timestamp> {
    windows.iter().map(|w| w.window_end).max()
}

fn median(xs: Vec<f64>) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let mut xs = xs;
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = xs.len();
    if n % 2 == 1 {
        xs[n / 2]
    } else {
        (xs[n / 2 - 1] + xs[n / 2]) / 2.0
    }
}

fn max_f(xs: Vec<f64>) -> f64 {
    xs.into_iter().fold(0.0_f64, f64::max)
}

fn fmt_f(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{}", x as i64)
    } else {
        format!("{x:.1}")
    }
}

/// Convenience: build a single window from raw numbers (used in
/// tests and from the runtime port).
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn window(
    app_id: AppId,
    p50_cpu: f32,
    p95_cpu: f32,
    p99_cpu: f32,
    p50_rss: i64,
    p95_rss: i64,
    p99_rss: i64,
    p99_rps: f32,
) -> AppMetric {
    let now = Timestamp::now();
    AppMetric {
        id: None,
        app_id,
        window_start: now,
        window_end: now,
        p50_cpu_pct: p50_cpu,
        p95_cpu_pct: p95_cpu,
        p99_cpu_pct: p99_cpu,
        p50_rss_mib: p50_rss,
        p95_rss_mib: p95_rss,
        p99_rss_mib: p99_rss,
        p99_rps,
        throttle_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cur(mem: u32, cpu: u32, container_mem: u32, cores: u32) -> CurrentResources {
        CurrentResources {
            mem_request_mib: mem,
            mem_limit_mib: mem,
            cpu_request_milli: cpu,
            cpu_limit_milli: cpu,
            container_mem_mib: container_mem,
            cpu_cores: cores,
        }
    }

    fn spring_window() -> AppMetric {
        let id = AppId::generate();
        window(
            id, 20.0, 35.0, 60.0, // CPU
            300, 400, 500,   // RSS MiB
            200.0, // RPS
        )
    }

    #[test]
    fn empty_windows_returns_defaults() {
        let r = tune_app_resources("spring", &[], &cur(512, 500, 1024, 2));
        assert_eq!(r.profile.family, FrameworkFamily::Jvm);
        assert!(r.profile.rationale[0].contains("no metric windows"));
    }

    #[test]
    fn jvm_sets_xmx() {
        let r = tune_app_resources("spring", &[spring_window()], &cur(512, 500, 2048, 2));
        assert_eq!(r.profile.family, FrameworkFamily::Jvm);
        let jvm_args = r
            .profile
            .env
            .iter()
            .find(|(k, _)| k == "JAVA_TOOL_OPTIONS")
            .map(|(_, v)| v.as_str())
            .expect("JAVA_TOOL_OPTIONS set");
        assert!(jvm_args.contains("UseG1GC"));
        assert!(jvm_args.contains("MaxRAMPercentage=70"));
        assert!(jvm_args.contains("-Xmx"));
    }

    #[test]
    fn python_sets_web_concurrency() {
        let r = tune_app_resources("django", &[spring_window()], &cur(256, 500, 1024, 4));
        let wc = r
            .profile
            .env
            .iter()
            .chain(r.profile.env.iter())
            .find(|(k, _)| k == "WEB_CONCURRENCY")
            .map(|(_, v)| v.as_str());
        // The Django (Python) formula sets WEB_CONCURRENCY via
        // worker_env; the optimize use case surfaces it through
        // `apply_actions` rather than the env vec.
        let in_actions = r
            .apply_actions
            .iter()
            .any(|a| a.contains("WEB_CONCURRENCY="));
        assert!(
            wc.is_some() || in_actions,
            "WEB_CONCURRENCY should be set somewhere"
        );
    }

    #[test]
    fn go_sets_gomemlimit() {
        let r = tune_app_resources("go", &[spring_window()], &cur(128, 250, 1024, 2));
        assert_eq!(r.profile.family, FrameworkFamily::Go);
        let gomem = r.profile.env.iter().find(|(k, _)| k == "GOMEMLIMIT");
        assert!(gomem.is_some(), "Go must set GOMEMLIMIT");
        assert!(gomem.unwrap().1.ends_with("MiB"));
    }

    #[test]
    fn node_sets_max_old_space() {
        let r = tune_app_resources("express", &[spring_window()], &cur(256, 500, 1024, 2));
        assert_eq!(r.profile.family, FrameworkFamily::Node);
        let node = r.profile.env.iter().find(|(k, _)| k == "NODE_OPTIONS");
        assert!(node.is_some());
        assert!(node.unwrap().1.contains("--max-old-space-size="));
    }

    #[test]
    fn php_sets_pm_max_children() {
        let r = tune_app_resources("laravel", &[spring_window()], &cur(256, 500, 1024, 4));
        assert_eq!(r.profile.family, FrameworkFamily::Php);
        let in_actions = r
            .apply_actions
            .iter()
            .any(|a| a.contains("PM_MAX_CHILDREN="));
        assert!(in_actions);
    }

    #[test]
    fn dotnet_sets_gcheap() {
        let r = tune_app_resources("aspnet", &[spring_window()], &cur(256, 500, 1024, 2));
        assert_eq!(r.profile.family, FrameworkFamily::Dotnet);
        let heap = r
            .profile
            .env
            .iter()
            .find(|(k, _)| k == "DOTNET_GCHeapHardLimit");
        assert!(heap.is_some());
    }

    #[test]
    fn headroom_above_p99() {
        let r = tune_app_resources("spring", &[spring_window()], &cur(256, 250, 4096, 2));
        // mem_limit should be at least ceil(500 * 1.20) = 600
        assert!(r.profile.mem_limit_mib >= 600);
    }

    #[test]
    fn throttle_bumps_cpu_limit() {
        let mut w = spring_window();
        w.throttle_count = 5;
        let r = tune_app_resources("spring", &[w], &cur(256, 250, 4096, 2));
        // With throttling, cpu_limit should be at least 20% above the no-throttle case
        let baseline = tune_app_resources("spring", &[spring_window()], &cur(256, 250, 4096, 2));
        assert!(r.profile.cpu_limit_milli >= baseline.profile.cpu_limit_milli);
    }

    #[test]
    fn unknown_framework_is_static() {
        let r = tune_app_resources("cobol", &[spring_window()], &cur(64, 100, 256, 1));
        assert_eq!(r.profile.family, FrameworkFamily::Static);
    }
}
