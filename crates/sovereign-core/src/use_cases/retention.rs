//! Retention sweep over bounded-growth operational tables (W4).

use crate::domain::{RetentionReport, Timestamp};
use crate::error::AppError;
use crate::ports::StoragePort;

/// Default horizon for operational rows. Audit evidence is excluded
/// from this policy entirely.
pub const DEFAULT_RETENTION_DAYS: i64 = 30;

/// Delete operational rows older than `older_than`.
pub async fn prune_once(
    storage: &dyn StoragePort,
    older_than: Timestamp,
) -> Result<RetentionReport, AppError> {
    storage.prune_operational(older_than).await
}

/// Cutoff timestamp for the default retention horizon.
pub fn default_cutoff(now: Timestamp) -> Timestamp {
    now - Timestamp(DEFAULT_RETENTION_DAYS * 24 * 3600)
}
