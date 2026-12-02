//! Metrics definitions, closed label sets, and cardinality enforcement.
//!
//! §13.2 / F15: Every metric emitted by Sovereign must have a closed, bounded
//! label domain. Invariant: **no job ids, app ids, hostnames, or error messages in a label.**
//! App names are allowed only where inventory bounds them.

/// Allowed label keys across all Sovereign metrics.
pub const ALLOWED_LABEL_KEYS: &[&str] = &[
    "app",
    "class",
    "engine",
    "kind",
    "method",
    "mode",
    "outcome",
    "path",
    "phase",
    "protocol",
    "provider",
    "reason",
    "result",
    "state",
    "status",
    "tool",
    "version",
];

/// Disallowed label keys that would lead to high cardinality or cardinality explosions.
pub const FORBIDDEN_LABEL_KEYS: &[&str] = &[
    "job_id",
    "job",
    "app_id",
    "hostname",
    "host",
    "error",
    "err",
    "message",
    "ip",
];

/// Known metric names emitted by the system.
pub const KNOWN_METRICS: &[&str] = &[
    "sovereign_build_info",
    "sovereign_ready",
    "sovereign_daemon_up",
    "sovereign_job_queue_depth",
    "sovereign_job_in_flight",
    "sovereign_job_oldest_queued_seconds",
    "sovereign_job_settled_total",
    "sovereign_schedule_lag_seconds",
    "sovereign_outbox_pending",
    "sovereign_outbox_dead",
    "sovereign_fleet_servers",
    "sovereign_cert_expiry_seconds",
    "sovereign_route_generation_drift",
    "sovereign_lease_reclaims_total",
    "sovereign_job_retries_total",
    "sovereign_job_runtime_seconds",
    "sovereign_engine_stalled",
    "sovereign_engine_disk_low",
    "sovereign_admission_rejected_total",
    "sovereign_api_auth_failures_total",
    "sovereign_login_rate_limited_total",
    "sovereign_login_failures_total",
    "sovereign_login_success_total",
    "sovereign_api_tokens_pruned_total",
    "sovereign_oidc_start_total",
    "sovereign_oidc_rate_limited_total",
    "sovereign_oidc_login_failure_total",
    "sovereign_oidc_login_success_total",
    "sovereign_deployments_total",
    "sovereign_deployment_duration_seconds",
    "sovereign_deploy_step_duration_seconds",
    "sovereign_process_rss_bytes",
    "sovereign_db_size_bytes",
    "sovereign_app_rollbacks_total",
    "sovereign_app_health_status",
    "sovereign_webhook_requests_total",
    "sovereign_webhook_duration_seconds",
    "sovereign_mcp_tool_calls_total",
    "http_request_duration_seconds",
];

/// Metrics emitted only by tests to verify recorder installation and rendering.
#[cfg(test)]
const TEST_ONLY_METRICS: &[&str] = &[
    "sovereign_metrics_probe_total",
    "sovereign_test_metric_total",
];

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;
    use std::fs;
    use std::path::Path;

    const REQUIRED_P13_METRICS: &[&str] = &[
        "sovereign_build_info",
        "sovereign_ready",
        "sovereign_job_queue_depth",
        "sovereign_job_in_flight",
        "sovereign_job_oldest_queued_seconds",
        "sovereign_job_settled_total",
        "sovereign_schedule_lag_seconds",
        "sovereign_outbox_pending",
        "sovereign_outbox_dead",
        "sovereign_fleet_servers",
        "sovereign_cert_expiry_seconds",
        "sovereign_route_generation_drift",
    ];

    fn matching_close(source: &str, open: usize) -> Option<usize> {
        let bytes = source.as_bytes();
        let mut depth = 1usize;
        let mut index = open + 1;
        let mut in_string = false;
        let mut escaped = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else if byte == b'"' {
                in_string = true;
            } else if byte == b'(' {
                depth += 1;
            } else if byte == b')' {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            index += 1;
        }
        None
    }

    fn inspect_source(
        path: &Path,
        source: &str,
        macro_re: &Regex,
        name_re: &Regex,
        label_re: &Regex,
        errors: &mut Vec<String>,
        names: &mut std::collections::BTreeSet<String>,
    ) {
        for invocation in macro_re.find_iter(source) {
            let open = invocation.end() - 1;
            let Some(close) = matching_close(source, open) else {
                errors.push(format!("{}: unterminated metric macro", path.display()));
                continue;
            };
            let body = &source[open + 1..close];
            let Some(name) = name_re.captures(body).and_then(|capture| capture.get(1)) else {
                errors.push(format!("{}: metric name must be a string literal", path.display()));
                continue;
            };
            let metric_name = name.as_str();
            names.insert(metric_name.to_string());

            for label in label_re.captures_iter(body) {
                let key = label.get(1).expect("capture group").as_str();
                if !ALLOWED_LABEL_KEYS.contains(&key) {
                    errors.push(format!("{}: label key {:?} is not allowlisted", path.display(), key));
                }
                if FORBIDDEN_LABEL_KEYS.contains(&key) {
                    errors.push(format!("{}: label key {:?} is forbidden", path.display(), key));
                }
            }
        }
    }

    fn check_dir(
        dir: &Path,
        macro_re: &Regex,
        name_re: &Regex,
        label_re: &Regex,
        errors: &mut Vec<String>,
        names: &mut std::collections::BTreeSet<String>,
    ) {
        if !dir.exists() {
            return;
        }
        for entry in fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().unwrap().to_string_lossy();
                if name != "target" && name != ".git" {
                    check_dir(&path, macro_re, name_re, label_re, errors, names);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let content = fs::read_to_string(&path).unwrap_or_default();
                inspect_source(&path, &content, macro_re, name_re, label_re, errors, names);
            }
        }
    }

    #[test]
    fn metric_label_cardinality_is_bounded_and_allowlisted() {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let workspace_root = Path::new(&manifest_dir).parent().unwrap().parent().unwrap();
        let macro_re = Regex::new(r"metrics::(?:counter|gauge|histogram)!\s*\(").unwrap();
        let name_re = Regex::new(r#"^\s*"([^"]+)""#).unwrap();
        let label_re = Regex::new(r#""([^"]+)"\s*=>"#).unwrap();
        let mut errors = Vec::new();
        let mut names = std::collections::BTreeSet::new();
        check_dir(&workspace_root.join("crates"), &macro_re, &name_re, &label_re, &mut errors, &mut names);

        for name in &names {
            if !KNOWN_METRICS.contains(&name.as_str())
                && !TEST_ONLY_METRICS.contains(&name.as_str())
            {
                errors.push(format!("metric {name:?} is absent from the closed metric registry"));
            }
        }
        for required in REQUIRED_P13_METRICS {
            if !names.contains(*required) {
                errors.push(format!("required operational metric {required:?} has no call site"));
            }
        }
        assert!(
            errors.is_empty(),
            "Found metric names or labels outside the closed registry:\n{}",
            errors.join("\n")
        );
    }
}
