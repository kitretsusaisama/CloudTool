// The persistent, per-user rate limiter for mutating chatops commands.
//
// The spec (docs/phase-0.6.md §S5, item 5) asks for:
//
//   "a `chatops_rate_limit` table holds `(user_id, mutating_count,
//!    window_start)`. If `now - window_start < 1h` AND
//!    `mutating_count >= 10`, the bot replies 'slow down; try again
//!    in <X>m'."
//
// The in-memory limiter this replaces was keyed by **chat id**, so a
// user with two bound phones had two budgets, and a restart cleared
// every counter. The limit is a privilege boundary (it is what stops
// a compromised phone from draining the fleet), so it is keyed by the
// **user** and it is persisted.

use std::time::{Duration, Instant};

use sqlx::{Pool, Sqlite};

use crate::commands::ChatopsError;

/// The default limit: 10 mutating commands per user per hour.
pub const MUTABLE_RATE_LIMIT: u32 = 10;

/// The window the counter applies over.
pub const WINDOW: Duration = Duration::from_secs(3600);

/// The outcome of a rate-limit check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Allowed. The counter has been incremented.
    Allowed { remaining: u32 },
    /// Refused. `retry_in` is how long until the window resets.
    Refused { retry_in: Duration },
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allowed { .. })
    }
}

/// A per-user rate limiter backed by the `chatops_rate_limit` table.
pub struct SqliteUserRateLimiter {
    pool: Pool<Sqlite>,
    max_per_hour: u32,
    /// The window start per user, mirrored in memory so the "retry
    /// in N minutes" message does not need a second query.
    window_start: std::sync::Mutex<std::collections::HashMap<String, Instant>>,
}

impl SqliteUserRateLimiter {
    pub fn new(pool: Pool<Sqlite>, max_per_hour: u32) -> Self {
        Self {
            pool,
            max_per_hour,
            window_start: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Create the table if it does not exist.
    pub async fn migrate(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS chatops_rate_limit (\
                user_id       TEXT PRIMARY KEY,\
                mutating_count INTEGER NOT NULL,\
                window_start   INTEGER NOT NULL\
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record a mutating command for `user_id`.
    ///
    /// The window is a fixed one-hour bucket that starts at the first
    /// command of the window, so the limit is "10 per hour" and the
    /// user gets a countdown rather than a sliding window they
    /// cannot reason about.
    pub async fn record(&self, user_id: &str) -> Result<Decision, ChatopsError> {
        if self.max_per_hour == 0 {
            return Ok(Decision::Allowed {
                remaining: u32::MAX,
            });
        }
        let now = Instant::now();
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let row: Option<(i64, i64)> = sqlx::query_as(
            "SELECT mutating_count, window_start FROM chatops_rate_limit WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        let (count, window_start) = match row {
            Some((count, window_start)) => {
                // The window has expired: start a new one.
                if now_secs - window_start >= WINDOW.as_secs() as i64 {
                    (0i64, now_secs)
                } else {
                    (count, window_start)
                }
            }
            None => (0i64, now_secs),
        };

        if count >= self.max_per_hour as i64 {
            let elapsed = now_secs - window_start;
            let retry_in = Duration::from_secs((WINDOW.as_secs() as i64 - elapsed).max(1) as u64);
            return Ok(Decision::Refused { retry_in });
        }

        let new_count = count + 1;
        sqlx::query(
            "INSERT INTO chatops_rate_limit (user_id, mutating_count, window_start) \
             VALUES (?, ?, ?) \
             ON CONFLICT(user_id) DO UPDATE SET mutating_count = excluded.mutating_count, \
             window_start = excluded.window_start",
        )
        .bind(user_id)
        .bind(new_count)
        .bind(window_start)
        .execute(&self.pool)
        .await
        .map_err(|e| ChatopsError::Storage(e.to_string()))?;

        let mut starts = self.window_start.lock().unwrap();
        starts.insert(user_id.to_string(), now);

        Ok(Decision::Allowed {
            remaining: self.max_per_hour.saturating_sub(new_count as u32),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn limiter(tag: &str) -> SqliteUserRateLimiter {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("rate-limit-{}-{}-{n}", tag, std::process::id());
        let pool = sqlx::SqlitePool::connect(&format!("file:{name}?mode=memory&cache=shared"))
            .await
            .expect("pool");
        let l = SqliteUserRateLimiter::new(pool, 3);
        l.migrate().await.expect("migrate");
        l
    }

    /// The limit is per **user**, not per chat: the same user with
    /// two bound phones has one budget.
    #[tokio::test]
    async fn the_limit_is_per_user() {
        let l = limiter("per-user").await;
        for _ in 0..3 {
            assert!(l.record("alice").await.expect("record").is_allowed());
        }
        // A different user has their own budget.
        assert!(
            l.record("bob").await.expect("record").is_allowed(),
            "a second user must not be blocked by the first user's count"
        );
        // The first user is now out.
        assert!(
            !l.record("alice").await.expect("record").is_allowed(),
            "the user must be blocked after the limit"
        );
    }

    /// The refusal says how long to wait.
    #[tokio::test]
    async fn a_refusal_says_how_long_to_wait() {
        let l = limiter("retry").await;
        for _ in 0..3 {
            let _ = l.record("alice").await.expect("record");
        }
        match l.record("alice").await.expect("record") {
            Decision::Refused { retry_in } => {
                assert!(
                    retry_in.as_secs() > 0 && retry_in <= WINDOW,
                    "the retry hint must be within the window: {retry_in:?}"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// The counter is persisted, so a restart does not clear it.
    #[tokio::test]
    async fn the_counter_survives_a_restart() {
        let l = limiter("persist").await;
        for _ in 0..3 {
            let _ = l.record("alice").await.expect("record");
        }
        // A new limiter over the same database — as if the daemon
        // restarted.
        let restarted = SqliteUserRateLimiter::new(l.pool.clone(), 3);
        assert!(
            !restarted
                .record("alice")
                .await
                .expect("record")
                .is_allowed(),
            "a restart must not clear the rate limit"
        );
    }

    /// A limit of 0 means unlimited.
    #[tokio::test]
    async fn zero_means_unlimited() {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("rate-limit-unlimited-{}-{n}", std::process::id());
        let pool = sqlx::SqlitePool::connect(&format!("file:{name}?mode=memory&cache=shared"))
            .await
            .expect("pool");
        let l = SqliteUserRateLimiter::new(pool, 0);
        l.migrate().await.expect("migrate");
        for _ in 0..50 {
            assert!(l.record("alice").await.expect("record").is_allowed());
        }
    }
}
