// Structured failure reporting for deployments and previews (Phase 14.1).
//
// A deploy failure is a report, not a free-text string. It names the exact step,
// a stable machine-readable code, the retry classification, an operator-safe
// message, an actionable next-step hint, and optional truncated upstream details.

use serde::{Deserialize, Serialize};

use super::job::ErrorClass;

/// Closed vocabulary of failure codes for deployment and preview steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    ConfigInvalid,
    ImagePullFailed,
    BuildFailed,
    PortUnavailable,
    ContainerStartFailed,
    HealthTimeout,
    HealthStatus,
    RoutePushFailed,
    CredentialRejected,
    UpstreamUnreachable,
    #[serde(rename = "preview.stuck")]
    PreviewStuck,
    Unknown,
}

impl FailureCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConfigInvalid => "config_invalid",
            Self::ImagePullFailed => "image_pull_failed",
            Self::BuildFailed => "build_failed",
            Self::PortUnavailable => "port_unavailable",
            Self::ContainerStartFailed => "container_start_failed",
            Self::HealthTimeout => "health_timeout",
            Self::HealthStatus => "health_status",
            Self::RoutePushFailed => "route_push_failed",
            Self::CredentialRejected => "credential_rejected",
            Self::UpstreamUnreachable => "upstream_unreachable",
            Self::PreviewStuck => "preview.stuck",
            Self::Unknown => "unknown",
        }
    }
}

/// The discrete deployment step where the failure occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployStep {
    Resolved,
    Built,
    Started,
    Healthy,
    Promoted,
    Shadow,
    Secrets,
    Deployed,
    Routed,
}

impl DeployStep {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Built => "built",
            Self::Started => "started",
            Self::Healthy => "healthy",
            Self::Promoted => "promoted",
            Self::Shadow => "shadow",
            Self::Secrets => "secrets",
            Self::Deployed => "deployed",
            Self::Routed => "routed",
        }
    }
}

/// A structured report explaining why a deployment or preview failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureReport {
    /// The step where execution halted.
    pub step: DeployStep,
    /// Closed-set machine-readable code.
    pub code: FailureCode,
    /// Failure class guiding retry policy.
    pub class: ErrorClass,
    /// Human/operator-safe summary of what was observed.
    pub message: String,
    /// One actionable next step for the operator.
    pub hint: Option<String>,
    /// Provider/upstream error detail, truncated and secret-redacted.
    pub upstream: Option<String>,
}

fn bounded_text(value: String, max_chars: usize) -> String {
    let mut chars = value.chars();
    let bounded = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() { format!("{bounded}…") } else { bounded }
}

impl FailureReport {
    pub fn new(
        step: DeployStep,
        code: FailureCode,
        class: ErrorClass,
        message: impl Into<String>,
    ) -> Self {
        Self {
            step,
            code,
            class,
            message: bounded_text(message.into(), 1024),
            hint: None,
            upstream: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(bounded_text(hint.into(), 512));
        self
    }

    pub fn with_upstream(mut self, upstream: impl Into<String>) -> Self {
        self.upstream = Some(bounded_text(upstream.into(), 2048));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_stuck_has_the_plan_defined_wire_code_and_steps() {
        let report = FailureReport::new(
            DeployStep::Shadow,
            FailureCode::PreviewStuck,
            ErrorClass::NeedsOperator,
            "preview exceeded its recovery deadline",
        );
        let encoded = serde_json::to_value(&report).unwrap();
        assert_eq!(encoded["code"], "preview.stuck");
        assert_eq!(encoded["step"], "shadow");
        assert_eq!(FailureCode::PreviewStuck.as_str(), "preview.stuck");
        assert_eq!(DeployStep::Secrets.as_str(), "secrets");
        assert_eq!(DeployStep::Deployed.as_str(), "deployed");
        assert_eq!(DeployStep::Routed.as_str(), "routed");
    }

    #[test]
    fn failure_report_round_trip_json() {
        let report = FailureReport::new(
            DeployStep::Healthy,
            FailureCode::HealthTimeout,
            ErrorClass::Retryable,
            "health check timed out after 30s",
        )
        .with_hint("verify that your app listens on 0.0.0.0 and port 8080")
        .with_upstream("connection refused to http://127.0.0.1:8080/healthz");

        let json = serde_json::to_string_pretty(&report).expect("serialize failure report");
        let parsed: FailureReport = serde_json::from_str(&json).expect("deserialize failure report");

        assert_eq!(parsed.step, DeployStep::Healthy);
        assert_eq!(parsed.code, FailureCode::HealthTimeout);
        assert_eq!(parsed.class, ErrorClass::Retryable);
        assert_eq!(parsed.message, "health check timed out after 30s");
        assert_eq!(
            parsed.hint.as_deref(),
            Some("verify that your app listens on 0.0.0.0 and port 8080")
        );
        assert_eq!(
            parsed.upstream.as_deref(),
            Some("connection refused to http://127.0.0.1:8080/healthz")
        );
    }

    #[test]
    fn failure_report_bounds_operator_and_upstream_text() {
        let report = FailureReport::new(
            DeployStep::Started,
            FailureCode::Unknown,
            ErrorClass::Retryable,
            "m".repeat(1100),
        )
        .with_hint("h".repeat(600))
        .with_upstream("u".repeat(2200));
        assert!(report.message.chars().count() <= 1025);
        assert!(report.hint.as_ref().unwrap().chars().count() <= 513);
        assert!(report.upstream.as_ref().unwrap().chars().count() <= 2049);
        assert!(report.message.ends_with('…'));
        assert!(report.upstream.as_ref().unwrap().ends_with('…'));
    }

    #[test]
    fn failure_code_as_str() {
        assert_eq!(FailureCode::ConfigInvalid.as_str(), "config_invalid");
        assert_eq!(FailureCode::ImagePullFailed.as_str(), "image_pull_failed");
        assert_eq!(FailureCode::PortUnavailable.as_str(), "port_unavailable");
        assert_eq!(FailureCode::ContainerStartFailed.as_str(), "container_start_failed");
        assert_eq!(FailureCode::HealthTimeout.as_str(), "health_timeout");
        assert_eq!(FailureCode::HealthStatus.as_str(), "health_status");
        assert_eq!(FailureCode::RoutePushFailed.as_str(), "route_push_failed");
        assert_eq!(FailureCode::CredentialRejected.as_str(), "credential_rejected");
        assert_eq!(FailureCode::UpstreamUnreachable.as_str(), "upstream_unreachable");
        assert_eq!(FailureCode::PreviewStuck.as_str(), "preview.stuck");
        assert_eq!(FailureCode::Unknown.as_str(), "unknown");
    }
}

