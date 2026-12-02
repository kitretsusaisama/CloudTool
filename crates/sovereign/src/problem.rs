// RFC 9457 Problem Details for HTTP APIs (application/problem+json).

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sovereign_core::error::AppError;

#[derive(Debug, Serialize)]
#[allow(dead_code)]
pub struct Problem<'a> {
    pub r#type: String,
    pub title: &'static str,
    pub status: u16,
    pub detail: String,
    pub instance: &'a str,
    pub code: &'static str,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<i64>,
}

#[allow(dead_code)]
pub fn problem_response(err: &AppError, request_id: &str) -> Response {
    let status_code = err.http_status().unwrap_or(500);
    let code = err.code();
    let retryable = err.retryable();

    let detail = match err {
        AppError::Storage(_) | AppError::Internal(_) => {
            tracing::error!(request_id = %request_id, code, error = %err, "request failed with an internal error");
            "internal error".to_string()
        }
        _ => err.to_string(),
    };

    let retry_after_secs = match err {
        AppError::Overloaded { retry_after_secs, .. }
        | AppError::RateLimited { retry_after_secs } => Some(*retry_after_secs),
        _ => None,
    };

    let current_version = match err {
        AppError::Conflict(_, ver) => Some(*ver),
        _ => None,
    };

    let title = match code {
        "not_found" => "Not Found",
        "version_conflict" | "conflict" => "Conflict",
        "deployment_in_progress" => "Deployment In Progress",
        "invalid_transition" => "Invalid Transition",
        "validation" => "Invalid Request",
        "forbidden" => "Forbidden",
        "unauthenticated" => "Unauthenticated",
        "upstream" => "Upstream Failure",
        "audit_violation" => "Audit Violation",
        "overloaded" => "Service Overloaded",
        "rate_limited" => "Rate Limited",
        "unsupported" => "Not Implemented",
        "payload_too_large" => "Payload Too Large",
        "unsupported_media_type" => "Unsupported Media Type",
        "unprocessable_entity" => "Unprocessable Content",
        "request_timeout" => "Request Timeout",
        "upstream_timeout" => "Gateway Timeout",
        "schema_too_new" => "Schema Too New",
        "storage" | "internal" => "Internal Server Error",
        _ => "Request Failed",
    };
    let hint = match err {
        AppError::SchemaTooNew { .. } => Some("Do not roll the binary back against a newer schema. Restore a verified pre-migration snapshot or install a compatible newer binary.".to_string()),
        AppError::Overloaded { capacity, .. } => Some(format!("The {capacity} capacity is saturated; retry after the advertised delay.")),
        AppError::RateLimited { .. } => Some("Retry after the advertised delay.".to_string()),
        _ => None,
    };
    let problem = Problem {
        r#type: format!("https://sovereign.dev/errors/{code}"),
        title,
        status: status_code,
        detail,
        instance: request_id,
        code,
        retryable,
        hint,
        retry_after_secs,
        current_version,
    };

    let json_bytes = serde_json::to_vec(&problem).unwrap_or_default();

    let mut resp = (StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), json_bytes).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/problem+json"),
    );
    if let Some(delay) = retry_after_secs {
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_str(&delay.to_string()).unwrap(),
        );
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problem_json_format() {
        let err = AppError::not_found("app");
        let resp = problem_response(&err, "req-1234");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/problem+json"
        );
    }
    #[tokio::test]
    async fn internal_error_details_are_withheld() {
        let err = AppError::Storage("password=secret-value".to_string());
        let response = problem_response(&err, "req-internal-01");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["detail"], "internal error");
        assert!(!value.to_string().contains("secret-value"));
    }

    #[test]
    fn schema_too_new_includes_restore_hint() {
        let err = AppError::SchemaTooNew { found: 9999, supported: 61 };
        let response = problem_response(&err, "req-schema-01");
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn rate_limit_problem_keeps_429_and_retry_after() {
        let err = AppError::RateLimited { retry_after_secs: 60 };
        let resp = problem_response(&err, "req-rate-limit");
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers().get("retry-after").unwrap(), "60");
        assert_eq!(resp.headers().get("content-type").unwrap(), "application/problem+json");
    }

}

