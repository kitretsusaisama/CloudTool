// Domain types for inbound webhook events and deduplication.

use serde::{Deserialize, Serialize};
use crate::domain::{JobId, Timestamp};

/// Representation of an inbox row in `event_inbox`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxEvent {
    pub source: String,
    pub external_id: String,
    pub payload_hash: String,
    pub job_id: Option<JobId>,
    pub seen_at: Timestamp,
}

/// Result of inserting an inbound event into the inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertEventOutcome {
    /// Freshly inserted event.
    New,
    /// Duplicate delivery already recorded.
    Duplicate {
        first_seen_at: Timestamp,
        payload_hash: String,
        job_id: Option<JobId>,
    },
}

