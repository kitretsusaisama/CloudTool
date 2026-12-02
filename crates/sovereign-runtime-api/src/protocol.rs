use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{HostCapabilities, UserNamespaceMapping};

/// Current major version of the broker wire protocol.
pub const PROTOCOL_MAJOR: u16 = 1;
/// Current minor version of the broker wire protocol.
pub const PROTOCOL_MINOR: u16 = 0;
/// Maximum accepted JSON payload size, excluding the four-byte frame prefix.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum time a broker request may remain outstanding.
pub const MAX_REQUEST_TTL_MS: u64 = 30_000;

/// Version of the runtime broker wire protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolVersion {
    /// Major version; incompatible changes increment this value.
    pub major: u16,
    /// Minor version; additive compatible changes increment this value.
    pub minor: u16,
}

impl ProtocolVersion {
    /// Version implemented by this crate.
    pub const CURRENT: Self = Self {
        major: PROTOCOL_MAJOR,
        minor: PROTOCOL_MINOR,
    };

    /// Whether a peer version can safely use this implementation.
    ///
    /// A server accepts older minor versions of the same major. It rejects a
    /// newer minor because this implementation cannot know whether the peer
    /// relies on new request semantics.
    pub const fn accepts(self, peer: Self) -> bool {
        self.major == peer.major && peer.minor <= self.minor
    }
}

/// Request envelope sent over the local broker socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRequest {
    /// Wire protocol version used by the caller.
    pub protocol: ProtocolVersion,
    /// Unique id used for correlation and deduplication at higher layers.
    pub request_id: Uuid,
    /// Optional absolute Unix deadline in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_unix_ms: Option<u64>,
    /// Typed operation requested from the broker.
    pub body: RequestBody,
}

impl RuntimeRequest {
    /// Construct a request using the current wire protocol.
    pub fn new(body: RequestBody) -> Self {
        Self {
            protocol: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            deadline_unix_ms: None,
            body,
        }
    }

    /// Validate protocol and deadline before dispatching any operation.
    pub fn validate(&self, now_unix_ms: u64) -> Result<(), ProtocolError> {
        if !ProtocolVersion::CURRENT.accepts(self.protocol) {
            return Err(ProtocolError::UnsupportedVersion {
                received_major: self.protocol.major,
                received_minor: self.protocol.minor,
                supported_major: PROTOCOL_MAJOR,
                supported_minor: PROTOCOL_MINOR,
            });
        }
        if self.request_id.is_nil() {
            return Err(ProtocolError::NilRequestId);
        }
        if let Some(deadline) = self.deadline_unix_ms {
            if deadline <= now_unix_ms {
                return Err(ProtocolError::DeadlineExpired);
            }
            if deadline.saturating_sub(now_unix_ms) > MAX_REQUEST_TTL_MS {
                return Err(ProtocolError::DeadlineTooFar);
            }
        }
        Ok(())
    }
}

/// Supported broker requests. No arbitrary command, path or syscall request
/// exists in protocol v1; workload execution is deliberately not exposed yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum RequestBody {
    /// Check broker liveness and protocol compatibility.
    Ping,
    /// Return broker build and protocol metadata.
    GetBrokerInfo,
    /// Return a read-only Linux host capability report.
    GetHostCapabilities,
    /// Validate a proposed UID/GID map without applying it.
    ValidateUserNamespaceMap {
        /// Mapping to validate.
        mapping: UserNamespaceMapping,
    },
}

/// Response envelope sent by the broker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeResponse {
    /// Protocol version used by the broker.
    pub protocol: ProtocolVersion,
    /// Correlation id copied from the request.
    pub request_id: Uuid,
    /// Typed success or error result.
    pub outcome: ResponseOutcome,
}

impl RuntimeResponse {
    /// Construct a successful response.
    pub fn success(request_id: Uuid, body: ResponseBody) -> Self {
        Self {
            protocol: ProtocolVersion::CURRENT,
            request_id,
            outcome: ResponseOutcome::Success { body },
        }
    }

    /// Construct an error response.
    pub fn failure(request_id: Uuid, error: RuntimeApiError) -> Self {
        Self {
            protocol: ProtocolVersion::CURRENT,
            request_id,
            outcome: ResponseOutcome::Failure { error },
        }
    }
}

/// Result returned by the broker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub enum ResponseOutcome {
    /// Request completed successfully.
    Success {
        /// Typed response body.
        body: ResponseBody,
    },
    /// Request was rejected or failed.
    Failure {
        /// Stable error information safe for machine consumption.
        error: RuntimeApiError,
    },
}

/// Typed broker response bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ResponseBody {
    /// Successful liveness response.
    Pong,
    /// Broker metadata.
    BrokerInfo(BrokerInfo),
    /// Host capability evidence.
    HostCapabilities(HostCapabilities),
    /// Result of validating a user namespace map.
    UserNamespaceMapValidation(UserNamespaceMapValidation),
}

/// Broker metadata returned by `GetBrokerInfo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerInfo {
    /// Product component name.
    pub name: String,
    /// Build version from Cargo package metadata.
    pub version: String,
    /// Wire protocol version.
    pub protocol: ProtocolVersion,
    /// Broker process identifier.
    pub process_id: u32,
}

/// Stable error code returned over the broker protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeErrorCode {
    /// Malformed or invalid request.
    InvalidRequest,
    /// Unsupported protocol version.
    UnsupportedProtocol,
    /// Caller is not authorized by the local peer-credential policy.
    Unauthorized,
    /// Requested kernel feature or operation is unavailable.
    Unavailable,
    /// Request was rejected by resource bounds.
    ResourceLimit,
    /// Internal broker failure; details are intentionally generic.
    Internal,
}

/// Machine-readable runtime API error.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeApiError {
    /// Stable error category.
    pub code: RuntimeErrorCode,
    /// Non-sensitive diagnostic message.
    pub message: String,
    /// Whether the caller may retry without changing the request.
    pub retryable: bool,
}

impl RuntimeApiError {
    /// Create a non-retryable error.
    pub fn new(code: RuntimeErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }
}

/// Error raised while validating a protocol envelope.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// The peer uses an incompatible protocol version.
    #[error("unsupported runtime protocol {received_major}.{received_minor}; supported {supported_major}.{supported_minor}")]
    UnsupportedVersion {
        /// Received major version.
        received_major: u16,
        /// Received minor version.
        received_minor: u16,
        /// Supported major version.
        supported_major: u16,
        /// Supported minor version.
        supported_minor: u16,
    },
    /// Nil request ids are not accepted.
    #[error("request id must not be nil")]
    NilRequestId,
    /// Request deadline elapsed before dispatch.
    #[error("request deadline has expired")]
    DeadlineExpired,
    /// Request deadline is outside the broker's accepted horizon.
    #[error("request deadline exceeds the maximum request lifetime")]
    DeadlineTooFar,
}

/// Validation results for a proposed namespace map.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserNamespaceMapValidation {
    /// True when all mapping invariants hold.
    pub valid: bool,
    /// Validation messages; empty when valid.
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_accepts_older_minor_only() {
        assert!(ProtocolVersion::CURRENT.accepts(ProtocolVersion { major: 1, minor: 0 }));
        assert!(!ProtocolVersion::CURRENT.accepts(ProtocolVersion { major: 1, minor: 1 }));
        assert!(!ProtocolVersion::CURRENT.accepts(ProtocolVersion { major: 2, minor: 0 }));
    }

    #[test]
    fn request_rejects_nil_id_and_expired_or_far_deadline() {
        let mut req = RuntimeRequest::new(RequestBody::Ping);
        req.request_id = Uuid::nil();
        assert_eq!(req.validate(100), Err(ProtocolError::NilRequestId));

        req.request_id = Uuid::new_v4();
        req.deadline_unix_ms = Some(99);
        assert_eq!(req.validate(100), Err(ProtocolError::DeadlineExpired));

        req.deadline_unix_ms = Some(100 + MAX_REQUEST_TTL_MS + 1);
        assert_eq!(req.validate(100), Err(ProtocolError::DeadlineTooFar));
    }

    #[test]
    fn request_envelope_round_trips_with_strict_tags() {
        let req = RuntimeRequest::new(RequestBody::Ping);
        let encoded = serde_json::to_vec(&req).unwrap();
        let decoded: RuntimeRequest = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.request_id, req.request_id);
        assert!(decoded.protocol.accepts(ProtocolVersion::CURRENT));
    }
}
