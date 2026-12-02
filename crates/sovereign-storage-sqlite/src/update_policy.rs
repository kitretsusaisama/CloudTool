//! `UpdatePolicyPort` on SQLite — the host's update policy
//! (migration 0033).
//!
//! Same singleton shape as `proxy_state` (0027): one row, `id = 1`,
//! with `CHECK (id = 1)` in the schema so "two rows somehow" is a
//! constraint violation rather than an arbitrary `LIMIT 1` read.
//!
//! A read is a single `SELECT` against the primary key and a write is
//! a single `UPSERT` on it, so a raced writer cannot split
//! check-and-update: SQLite serialises the two upserts and the second
//! simply overwrites the first.

use async_trait::async_trait;
use sqlx::Row;

use sovereign_core::ports::update::{
    ApplyPolicy, HostUpdatePolicy, UpdateChannel, UpdateError, UpdatePolicyPort,
};

use crate::SqliteState;

#[async_trait]
impl UpdatePolicyPort for SqliteState {
    /// The host's policy, or the documented defaults when it has never
    /// set one.
    ///
    /// "No row yet" is a valid state, not a fault: a fresh install
    /// follows `stable` with `on_request` and a daily check, and an
    /// operator who has not run `update policy set` should not have
    /// every update command fail with "no policy configured".
    async fn policy(&self) -> Result<HostUpdatePolicy, UpdateError> {
        let row = sqlx::query(
            "SELECT channel, pinned_version, apply_policy, check_interval_secs, \
                    updated_at, updated_by \
             FROM host_update_policy WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| UpdateError::PolicyStore(format!("read host_update_policy: {e}")))?;

        let Some(row) = row else {
            return Ok(HostUpdatePolicy::default());
        };

        // A row that cannot be interpreted is a hard error, never a
        // silent fall back to the defaults: a host quietly following
        // `stable` when the row says `rc` is exactly the class of
        // "everything looks fine" failure this feature exists to stop.
        let channel = UpdateChannel::parse(&row.get::<String, _>("channel"))?;
        let apply_policy = ApplyPolicy::parse(&row.get::<String, _>("apply_policy"))?;

        Ok(HostUpdatePolicy {
            channel,
            pinned_version: row.get::<Option<String>, _>("pinned_version"),
            apply_policy,
            check_interval_secs: row.get::<i64, _>("check_interval_secs").max(0) as u64,
            updated_at: row.get::<i64, _>("updated_at"),
            updated_by: row.get::<String, _>("updated_by"),
        })
    }

    /// Replace the policy. Creates the singleton row on first write.
    async fn set_policy(&self, policy: &HostUpdatePolicy) -> Result<(), UpdateError> {
        sqlx::query(
            "INSERT INTO host_update_policy \
                (id, channel, pinned_version, apply_policy, check_interval_secs, updated_at, updated_by) \
             VALUES (1, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
                channel = excluded.channel, \
                pinned_version = excluded.pinned_version, \
                apply_policy = excluded.apply_policy, \
                check_interval_secs = excluded.check_interval_secs, \
                updated_at = excluded.updated_at, \
                updated_by = excluded.updated_by",
        )
        .bind(policy.channel.as_str())
        .bind(&policy.pinned_version)
        .bind(policy.apply_policy.as_str())
        .bind(policy.check_interval_secs as i64)
        .bind(policy.updated_at)
        .bind(&policy.updated_by)
        .execute(&self.pool)
        .await
        .map_err(|e| UpdateError::PolicyStore(format!("write host_update_policy: {e}")))?;
        Ok(())
    }
}
