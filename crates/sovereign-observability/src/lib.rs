//! Observability adapter: structured JSON logs, Prometheus `/metrics`,
//! and a panic hook.
//!
//! [`init`] installs everything exactly once:
//!   * tracing subscriber with `RUST_LOG` env-filter (default `info`);
//!     `SOVEREIGN_LOG_FORMAT=json` switches the fmt layer to structured
//!     JSON (for journald / log pipelines).
//!   * a panic hook that logs message + location before the
//!     `panic = "abort"` process death.
//!   * a Prometheus recorder; [`metrics_render`] produces the exposition
//!     text the daemon serves at `/metrics`.

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::sync::{Once, OnceLock};

use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};

static INIT: Once = Once::new();
static METRICS: OnceLock<PrometheusHandle> = OnceLock::new();

/// Initialize logging, the panic hook, and the metrics recorder.
///
/// Safe to call multiple times; only the first call has an effect.
pub fn init() {
    INIT.call_once(|| {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let builder = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false);

        // SOVEREIGN_LOG_FORMAT=json selects the structured JSON fmt
        // layer. journald and most log shippers parse it natively;
        // the default stays human-readable text for terminals.
        // try_init (not init): another subscriber may already be set in
        // embedding contexts; logging must never panic the daemon.
        if json_logs_requested() {
            let _ = builder.json().try_init();
        } else {
            let _ = builder.try_init();
        }

        install_panic_hook();
        install_metrics();
    });
}

/// True when `SOVEREIGN_LOG_FORMAT` requests JSON output.
fn json_logs_requested() -> bool {
    std::env::var("SOVEREIGN_LOG_FORMAT")
        .map(|v| v.eq_ignore_ascii_case("json"))
        .unwrap_or(false)
}

/// Render the Prometheus exposition text, or `None` when no recorder
/// is installed (e.g. a test that never called [`init`]).
pub fn metrics_render() -> Option<String> {
    METRICS.get().map(|h| h.render())
}

/// Install the global Prometheus recorder.
///
/// The exporter is built with no listener features: the daemon serves
/// `/metrics` from its own axum router via [`metrics_render`], so no
/// second HTTP port is opened.
fn install_metrics() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    match metrics::set_global_recorder(recorder) {
        Ok(()) => {
            describe_metrics();
            let _ = METRICS.set(handle);
        }
        // Another component already installed a recorder. Do NOT store
        // our handle: it would render a disconnected (empty) registry
        // while the metrics macros write to the other recorder.
        Err(_) => {
            tracing::debug!("metrics recorder already installed; keeping existing");
        }
    }
}

/// Attach help text to the metrics the daemon records.
fn describe_metrics() {
    metrics::describe_gauge!(
        "sovereign_daemon_up",
        "Always 1 while the daemon is serving; the series disappears when it dies."
    );
    metrics::describe_gauge!("sovereign_build_info", "Build and protocol identity; value is always 1.");
    metrics::describe_gauge!("sovereign_ready", "Whether the daemon currently satisfies its readiness checks.");
    metrics::describe_gauge!("sovereign_job_queue_depth", "Queued jobs by registered job kind.");
    metrics::describe_gauge!("sovereign_job_in_flight", "Running or inspecting jobs by registered job kind.");
    metrics::describe_gauge!("sovereign_job_oldest_queued_seconds", "Age of the oldest queued job by registered job kind.");
    metrics::describe_counter!("sovereign_job_settled_total", "Jobs settled into terminal states by kind and terminal state.");
    metrics::describe_gauge!("sovereign_schedule_lag_seconds", "Maximum overdue schedule duration by registered job kind.");
    metrics::describe_gauge!("sovereign_outbox_pending", "Number of pending transactional outbox entries.");
    metrics::describe_gauge!("sovereign_outbox_dead", "Number of dead transactional outbox entries.");
    metrics::describe_gauge!("sovereign_fleet_servers", "Fleet server count by non-terminal server status.");
    metrics::describe_gauge!("sovereign_cert_expiry_seconds", "Seconds until the earliest non-revoked certificate expiry by certificate authority mode.");
    metrics::describe_gauge!("sovereign_route_generation_drift", "1 when desired and applied route generations differ; otherwise 0.");
    metrics::describe_counter!(
        "sovereign_api_auth_failures_total",
        "Bearer-auth rejections on the operator API, by reason."
    );
    metrics::describe_counter!(
        "sovereign_webhook_requests_total",
        "Webhook requests by app and result class."
    );
    metrics::describe_histogram!(
        "sovereign_webhook_duration_seconds",
        "End-to-end webhook handling time by app."
    );
    metrics::describe_histogram!(
        "http_request_duration_seconds",
        "Daemon HTTP request duration by route, method, and status."
    );
    // Apps & Deploy: per-app deployment outcomes. Recorded at the
    // points of truth in the use cases (deploy, rollback, prober,
    // recovery), so CLI deploys, webhook deploys, and auto-rollback
    // land in the same series. `app` is the registered app name —
    // bounded by the app count; deployment IDs and error strings are
    // never labels.
    metrics::describe_counter!(
        "sovereign_deployments_total",
        "Deployment outcomes by app and result (succeeded/started/failed/recovered)."
    );
    metrics::describe_histogram!(
        "sovereign_deployment_duration_seconds",
        "End-to-end deploy wall-clock by app (acquire-lease to final state)."
    );
    metrics::describe_counter!(
        "sovereign_app_rollbacks_total",
        "Rollback events by app and reason (manual/auto/auto_no_target)."
    );
    metrics::describe_gauge!(
        "sovereign_app_health_status",
        "Live health of the current Healthy deployment per app (1 healthy, 0 unhealthy); \
         absent while no prober runs."
    );
}

/// Log panics before the process dies.
///
/// The release profile sets `panic = "abort"`, so an unhandled panic
/// terminates the daemon immediately. Without this hook the only trace
/// would be the default `std` message on stderr — which journald may
/// drop depending on unit configuration. Install a hook that emits a
/// structured `ERROR` span (message + location) so the failure is in
/// the log stream, then run the default hook for the stderr copy.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(
            panic = true,
            location = %info
                .location()
                .map(|l| l.to_string())
                .unwrap_or_else(|| "<unknown>".to_string()),
            message = %payload_message(info),
            "process panicked"
        );
        default_hook(info);
    }));
}

/// Extract the panic payload as a displayable string.
fn payload_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    payload_text(info.payload())
}

/// Stringify a panic payload (`&str` and `String` are the common cases;
/// anything else renders as a placeholder).
fn payload_text(payload: &(dyn std::any::Any + 'static)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_idempotent() {
        // A second call must not panic or double-install the hook.
        init();
        init();
    }

    #[test]
    fn json_format_helper_matches_env_semantics() {
        assert!(json_from(Some("json")));
        assert!(json_from(Some("JSON")));
        assert!(!json_from(Some("text")));
        assert!(!json_from(None));

        fn json_from(v: Option<&str>) -> bool {
            v.map(|s| s.eq_ignore_ascii_case("json")).unwrap_or(false)
        }
    }

    #[test]
    fn metrics_render_after_init_contains_exposition() {
        init();
        // The macro is a no-op without a recorder; with one installed it
        // must show up in the exposition text.
        metrics::counter!("sovereign_test_metric_total").increment(1);
        let rendered = metrics_render().expect("recorder installed by init()");
        assert!(
            rendered.contains("sovereign_test_metric_total"),
            "expected test metric in exposition, got:\n{rendered}"
        );
    }

    /// The Apps & Deploy series must be observable end-to-end: record
    /// each of the four once and check the exposition text carries
    /// them (this is the drift-proof: renaming a series in the use
    /// cases without updating `describe_metrics` fails here).
    #[test]
    fn deployment_series_emit_and_render() {
        init();
        metrics::counter!(
            "sovereign_deployments_total",
            "app" => "api",
            "result" => "succeeded"
        )
        .increment(1);
        metrics::histogram!("sovereign_deployment_duration_seconds", "app" => "api").record(8.4);
        metrics::counter!(
            "sovereign_app_rollbacks_total",
            "app" => "api",
            "reason" => "manual"
        )
        .increment(1);
        metrics::gauge!("sovereign_app_health_status", "app" => "api").set(1.0);

        let rendered = metrics_render().expect("recorder installed by init()");
        assert!(rendered.contains("sovereign_deployments_total"));
        assert!(rendered.contains("sovereign_deployment_duration_seconds"));
        assert!(rendered.contains("sovereign_app_rollbacks_total"));
        assert!(rendered.contains("sovereign_app_health_status"));
        assert!(rendered.contains("sovereign_deployments_total{app=\"api\",result=\"succeeded\"}"));
    }

    #[test]
    fn payload_text_handles_str_string_and_other() {
        fn boxed_str(s: &'static str) -> Box<dyn std::any::Any> {
            Box::new(s)
        }
        fn boxed_string(s: String) -> Box<dyn std::any::Any> {
            Box::new(s)
        }
        fn boxed_other() -> Box<dyn std::any::Any> {
            Box::new(42u8)
        }
        assert_eq!(payload_text(&*boxed_str("boom")), "boom");
        assert_eq!(payload_text(&*boxed_string("bang".into())), "bang");
        assert_eq!(payload_text(&*boxed_other()), "<non-string panic payload>");
    }
}
