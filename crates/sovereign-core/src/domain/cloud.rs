//! Domain types for cloud provider credentials and capabilities.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Timestamp;

/// A stored, encrypted cloud provider credential (Phase 12.1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct CloudCredential {
    pub id: Uuid,
    pub provider: String,
    pub account: String,
    pub ciphertext: Vec<u8>,
    pub fingerprint: String,
    pub created_at: Timestamp,
    pub rotated_at: Option<Timestamp>,
    pub created_by: String,
}

