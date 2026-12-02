//! Per-route-class admission control with bounded wait and RFC 9457 rejection.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::body::Body;
use axum::response::Response;
use futures::StreamExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use sovereign_core::error::AppError;

#[derive(Debug, Clone)]
pub struct AdmissionConfig {
    pub operator: usize,
    pub webhook: usize,
    pub mcp: usize,
    pub auth_agent: usize,
    pub streams: usize,
    pub wait_ms: u64,
    pub webhook_body_bytes: usize,
    pub api_body_bytes: usize,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            operator: 64,
            webhook: 16,
            mcp: 16,
            auth_agent: 16,
            streams: 8,
            wait_ms: 250,
            webhook_body_bytes: 5 * 1024 * 1024,
            api_body_bytes: 4 * 1024 * 1024,
        }
    }
}

impl AdmissionConfig {
    pub fn from_env() -> Result<Self, AppError> {
        fn number(name: &str, default: usize, min: usize, max: usize) -> Result<usize, AppError> {
            let raw = match std::env::var(name) {
                Ok(raw) => raw,
                Err(std::env::VarError::NotPresent) => return Ok(default),
                Err(error) => return Err(AppError::Validation(format!("cannot read {name}: {error}"))),
            };
            let value = raw.parse::<usize>().map_err(|_| {
                AppError::Validation(format!("{name} must be an integer, got `{raw}`"))
            })?;
            if !(min..=max).contains(&value) {
                return Err(AppError::Validation(format!("{name} must be in {min}..={max}, got {value}")));
            }
            Ok(value)
        }

        let defaults = Self::default();
        Ok(Self {
            operator: number("SOVEREIGN_ADMISSION_OPERATOR", defaults.operator, 1, 65_536)?,
            webhook: number("SOVEREIGN_ADMISSION_WEBHOOK", defaults.webhook, 1, 65_536)?,
            mcp: number("SOVEREIGN_ADMISSION_MCP", defaults.mcp, 1, 65_536)?,
            auth_agent: number("SOVEREIGN_ADMISSION_AUTH_AGENT", defaults.auth_agent, 1, 65_536)?,
            streams: number("SOVEREIGN_ADMISSION_STREAMS", defaults.streams, 1, 65_536)?,
            wait_ms: number("SOVEREIGN_ADMISSION_WAIT_MS", defaults.wait_ms as usize, 0, 60_000)? as u64,
            webhook_body_bytes: number("SOVEREIGN_WEBHOOK_BODY_BYTES", defaults.webhook_body_bytes, 1, 16 * 1024 * 1024)?,
            api_body_bytes: number("SOVEREIGN_API_BODY_BYTES", defaults.api_body_bytes, 1, 16 * 1024 * 1024)?,
        })
    }
}

#[derive(Clone)]
pub struct AdmissionController {
    operator: Arc<Semaphore>,
    webhook: Arc<Semaphore>,
    mcp: Arc<Semaphore>,
    auth_agent: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    wait: Duration,
}

impl AdmissionController {
    pub fn new(config: &AdmissionConfig) -> Self {
        Self {
            operator: Arc::new(Semaphore::new(config.operator)),
            webhook: Arc::new(Semaphore::new(config.webhook)),
            mcp: Arc::new(Semaphore::new(config.mcp)),
            auth_agent: Arc::new(Semaphore::new(config.auth_agent)),
            streams: Arc::new(Semaphore::new(config.streams)),
            wait: Duration::from_millis(config.wait_ms),
        }
    }

    fn get(&self, class: &'static str) -> Option<Arc<Semaphore>> {
        match class {
            "operator" => Some(self.operator.clone()),
            "webhook" => Some(self.webhook.clone()),
            "mcp" => Some(self.mcp.clone()),
            "auth_agent" => Some(self.auth_agent.clone()),
            "streams" => Some(self.streams.clone()),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct AdmissionState {
    pub controller: AdmissionController,
    pub class: &'static str,
}

async fn acquire(state: &AdmissionState) -> Result<OwnedSemaphorePermit, &'static str> {
    let semaphore = state.controller.get(state.class).ok_or("closed")?;
    match semaphore.clone().try_acquire_owned() {
        Ok(permit) => Ok(permit),
        Err(_) => match tokio::time::timeout(state.controller.wait, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err("closed"),
            Err(_) => Err("saturated"),
        },
    }
}

fn hold_permit_for_response(response: Response, permit: OwnedSemaphorePermit) -> Response {
    // Keep the permit with the body stream. SSE routes can live for minutes;
    // releasing when headers are sent would make the stream cap ineffective.
    let (parts, body) = response.into_parts();
    let held_stream = body.into_data_stream().map(move |chunk| {
        let _permit_lifetime = &permit;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(held_stream))
}

pub async fn admit(
    State(state): State<AdmissionState>,
    request: Request,
    next: Next,
) -> Response {
    let permit = match acquire(&state).await {
        Ok(permit) => permit,
        Err(reason) => {
            metrics::counter!(
                "sovereign_admission_rejected_total",
                "class" => state.class,
                "reason" => reason
            ).increment(1);
            let request_id = request
                .extensions()
                .get::<crate::request_id::RequestId>()
                .map(crate::request_id::RequestId::as_str)
                .unwrap_or("unknown");
            return crate::problem::problem_response(
                &AppError::Overloaded {
                    capacity: state.class,
                    retry_after_secs: 1,
                },
                request_id,
            );
        }
    };
    // A response may be a long-lived SSE stream. Keep the admission permit
    // alive with the body stream, not merely until response headers exist.
    hold_permit_for_response(next.run(request).await, permit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_route_contract() {
        let config = AdmissionConfig::default();
        assert_eq!((config.operator, config.webhook, config.mcp, config.auth_agent, config.streams), (64, 16, 16, 16, 8));
        assert_eq!(config.wait_ms, 250);
        assert_eq!(config.webhook_body_bytes, 5 * 1024 * 1024);
        assert_eq!(config.api_body_bytes, 4 * 1024 * 1024);
    }

    #[tokio::test]
    async fn stream_permit_is_held_until_the_body_is_consumed() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let response = Response::new(Body::from("stream payload"));
        let response = hold_permit_for_response(response, permit);
        assert_eq!(semaphore.available_permits(), 0);
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], b"stream payload");
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn acquire_rejects_after_bounded_wait() {
        let mut config = AdmissionConfig::default();
        config.operator = 1;
        config.wait_ms = 0;
        let controller = AdmissionController::new(&config);
        let permit = controller.get("operator").unwrap().acquire_owned().await.unwrap();
        let state = AdmissionState { controller, class: "operator" };
        assert_eq!(acquire(&state).await.unwrap_err(), "saturated");
        drop(permit);
    }

    #[tokio::test]
    async fn class_limits_are_independent() {
        let mut config = AdmissionConfig::default();
        config.operator = 1;
        config.webhook = 1;
        config.wait_ms = 0;
        let controller = AdmissionController::new(&config);
        let operator = controller.get("operator").unwrap();
        let webhook = controller.get("webhook").unwrap();
        let _operator_permit = operator.clone().try_acquire_owned().unwrap();
        let _webhook_permit = webhook.clone().try_acquire_owned().unwrap();
        assert!(operator.clone().try_acquire_owned().is_err());
        assert!(webhook.clone().try_acquire_owned().is_err());
        assert_eq!(operator.available_permits(), 0);
        assert_eq!(webhook.available_permits(), 0);
    }
}
