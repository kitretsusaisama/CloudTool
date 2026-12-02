//! Unprivileged local client for the Sovereign runtime broker.

#![deny(missing_docs)]

use sovereign_runtime_api::{
    RequestBody, ResponseOutcome, RuntimeRequest, RuntimeResponse, RuntimeApiError,
    MAX_FRAME_BYTES, MAX_REQUEST_TTL_MS, ProtocolVersion,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;

/// Default local socket used by the root-owned runtime broker.
pub const DEFAULT_BROKER_SOCKET: &str = "/run/sovereign/runtime.sock";

/// Client configuration for one broker socket.
#[derive(Debug, Clone)]
pub struct RuntimeBrokerClient {
    socket: PathBuf,
    timeout: Duration,
}

impl RuntimeBrokerClient {
    /// Create a client for the default broker socket.
    pub fn new() -> Self {
        Self::with_socket(DEFAULT_BROKER_SOCKET)
    }

    /// Create a client for an explicit Unix socket path.
    pub fn with_socket(path: impl AsRef<Path>) -> Self {
        Self { socket: path.as_ref().to_path_buf(), timeout: Duration::from_secs(5) }
    }

    /// Set the end-to-end request timeout, clamped to a safe positive duration.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(100)).min(Duration::from_secs(30));
        self
    }

    /// Send one typed request and verify response version and correlation id.
    pub async fn request(&self, body: RequestBody) -> Result<RuntimeResponse, RuntimeClientError> {
        #[cfg(not(unix))]
        {
            let _ = body;
            return Err(RuntimeClientError::UnsupportedPlatform);
        }
        #[cfg(unix)]
        {
        let mut request = RuntimeRequest::new(body);
        let request_id = request.request_id;
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
            .as_millis().min(u64::MAX as u128) as u64;
        let ttl_ms = self.timeout.as_millis().min(MAX_REQUEST_TTL_MS as u128) as u64;
        request.deadline_unix_ms = Some(now_ms.saturating_add(ttl_ms));
        let bytes = serde_json::to_vec(&request).map_err(RuntimeClientError::Encode)?;
        if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
            return Err(RuntimeClientError::FrameTooLarge(bytes.len()));
        }

        let operation = async {
            let mut stream = UnixStream::connect(&self.socket).await.map_err(RuntimeClientError::Connect)?;
            stream.write_u32(bytes.len() as u32).await.map_err(RuntimeClientError::Io)?;
            stream.write_all(&bytes).await.map_err(RuntimeClientError::Io)?;
            stream.flush().await.map_err(RuntimeClientError::Io)?;

            let length = stream.read_u32().await.map_err(RuntimeClientError::Io)? as usize;
            if length == 0 || length > MAX_FRAME_BYTES {
                return Err(RuntimeClientError::FrameTooLarge(length));
            }
            let mut response_bytes = vec![0u8; length];
            stream.read_exact(&mut response_bytes).await.map_err(RuntimeClientError::Io)?;
            let response: RuntimeResponse = serde_json::from_slice(&response_bytes).map_err(RuntimeClientError::Decode)?;
            if response.request_id != request_id {
                return Err(RuntimeClientError::CorrelationMismatch);
            }
            if !ProtocolVersion::CURRENT.accepts(response.protocol) {
                return Err(RuntimeClientError::IncompatibleResponse(response.protocol));
            }
            if let ResponseOutcome::Failure { error } = &response.outcome {
                return Err(RuntimeClientError::Remote(error.clone()));
            }
            Ok(response)
        };

        tokio::time::timeout(self.timeout, operation).await.map_err(|_| RuntimeClientError::Timeout)?
        }
    }

    /// Request broker liveness.
    pub async fn ping(&self) -> Result<(), RuntimeClientError> {
        let response = self.request(RequestBody::Ping).await?;
        match response.outcome {
            ResponseOutcome::Success { body: sovereign_runtime_api::ResponseBody::Pong } => Ok(()),
            _ => Err(RuntimeClientError::UnexpectedResponse),
        }
    }
}

impl Default for RuntimeBrokerClient {
    fn default() -> Self { Self::new() }
}

/// Failure communicating with or validating a broker response.
#[derive(Debug, Error)]
pub enum RuntimeClientError {
    /// Cannot connect to the Unix socket.
    #[error("cannot connect to Sovereign runtime broker: {0}")]
    Connect(std::io::Error),
    /// Socket I/O failed.
    #[error("runtime broker socket I/O failed: {0}")]
    Io(std::io::Error),
    /// Request serialization failed.
    #[error("cannot encode runtime request: {0}")]
    Encode(serde_json::Error),
    /// Response deserialization failed.
    #[error("cannot decode runtime response: {0}")]
    Decode(serde_json::Error),
    /// Frame length is zero or exceeds the protocol cap.
    #[error("runtime broker frame length {0} is invalid")]
    FrameTooLarge(usize),
    /// Response request id differs from the sent request id.
    #[error("runtime broker response correlation id does not match request")]
    CorrelationMismatch,
    /// Broker responded with a protocol version the client cannot accept.
    #[error("runtime broker response protocol {0:?} is incompatible")]
    IncompatibleResponse(ProtocolVersion),
    /// Broker rejected or failed the request.
    #[error("runtime broker rejected request: {0:?}")]
    Remote(RuntimeApiError),
    /// The broker transport currently requires a Unix-domain socket.
    #[error("Sovereign runtime broker transport is not supported on this platform")]
    UnsupportedPlatform,
    /// End-to-end timeout elapsed.
    #[error("runtime broker request timed out")]
    Timeout,
    /// The broker returned a valid but unexpected response variant.
    #[error("runtime broker returned an unexpected response")]
    UnexpectedResponse,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_is_clamped() {
        let client = RuntimeBrokerClient::new().with_timeout(Duration::from_millis(1));
        assert_eq!(client.timeout, Duration::from_millis(100));
        let client = RuntimeBrokerClient::new().with_timeout(Duration::from_secs(60));
        assert_eq!(client.timeout, Duration::from_secs(30));
    }
}
