// Durable login-throttle state (B8). The ledger itself is a storage
// concern; this type is what the login path gets back when it asks
// "how many failures has this IP / this account accumulated?".

use serde::{Deserialize, Serialize};

use super::timestamp::Timestamp;

/// Failed-login counts for one login attempt's keys.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginThrottleState {
    /// Failures from this client IP inside the window.
    pub ip_failures: u32,
    /// Failures for this account email inside the window.
    pub account_failures: u32,
    /// Timestamp of the most recent failure for the account, if any.
    pub last_account_failure: Option<Timestamp>,
}
