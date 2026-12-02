//! `ProxyStatePort` on SQLite — the reconciler's checkpoint row
//! (migration 0027).
//!
//! All three operations are single-statement writes against a
//! one-row table; the generation guards (intent never moves
//! backwards, credit only for checkpointed intent) run in the same
//! statement's `WHERE` clause so a raced reconciler cannot split
//! check-and-update.

use async_trait::async_trait;
use sqlx::Row;

use sovereign_core::error::AppError;
use sovereign_core::ports::proxy::DesiredRoute;
use sovereign_core::ports::proxy_state::{ProxyStatePort, RouteState};

use crate::SqliteState;

struct RouteStateRow {
    generation: i64,
    desired_json: String,
    applied_generation: i64,
}

impl SqliteState {
    async fn load(&self) -> Result<Option<RouteStateRow>, AppError> {
        let row = sqlx::query(
            "SELECT generation, desired_json, applied_generation \
             FROM proxy_route_state WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("load_route_state: {e}")))?;
        Ok(row.map(|r| RouteStateRow {
            generation: r.get("generation"),
            desired_json: r.get("desired_json"),
            applied_generation: r.get("applied_generation"),
        }))
    }
}

fn decode_desired(json: &str) -> Result<Vec<DesiredRoute>, AppError> {
    serde_json::from_str(json)
        .map_err(|e| AppError::Storage(format!("proxy_route_state.desired_json is corrupt: {e}")))
}

#[async_trait]
impl ProxyStatePort for SqliteState {
    async fn load_route_state(&self) -> Result<Option<RouteState>, AppError> {
        let Some(row) = self.load().await? else {
            return Ok(None);
        };
        Ok(Some(RouteState {
            generation: row.generation,
            applied_generation: row.applied_generation,
            desired: decode_desired(&row.desired_json)?,
        }))
    }

    async fn save_desired_routes(
        &self,
        generation: i64,
        routes: &[DesiredRoute],
    ) -> Result<(), AppError> {
        let json = serde_json::to_string(routes)
            .map_err(|e| AppError::internal(format!("encode desired routes: {e}")))?;
        let now = chrono::Utc::now().timestamp();

        let stored = self.load().await?;
        match stored {
            None => {
                if generation < 1 {
                    return Err(AppError::validation(format!(
                        "route generation {generation} is not positive; the first \
                         checkpoint must open generation 1"
                    )));
                }
                sqlx::query(
                    "INSERT INTO proxy_route_state \
                     (id, generation, desired_json, applied_generation, updated_at) \
                     VALUES (1, ?, ?, 0, ?)",
                )
                .bind(generation)
                .bind(&json)
                .bind(now)
                .execute(&self.pool)
                .await
                .map_err(|e| AppError::Storage(format!("save_desired_routes (insert): {e}")))?;
            }
            Some(row) => {
                if generation < row.generation {
                    return Err(AppError::validation(format!(
                        "route generation moved backwards: stored is {}, \
                         refusing to checkpoint {generation}",
                        row.generation
                    )));
                }
                sqlx::query(
                    "UPDATE proxy_route_state \
                     SET generation = ?, desired_json = ?, updated_at = ? \
                     WHERE id = 1 AND generation <= ?",
                )
                .bind(generation)
                .bind(&json)
                .bind(now)
                .bind(generation)
                .execute(&self.pool)
                .await
                .map_err(|e| AppError::Storage(format!("save_desired_routes (update): {e}")))?;
            }
        }
        Ok(())
    }

    async fn mark_routes_applied(&self, generation: i64) -> Result<(), AppError> {
        let now = chrono::Utc::now().timestamp();
        let result = sqlx::query(
            "UPDATE proxy_route_state \
             SET applied_generation = ?, updated_at = ? \
             WHERE id = 1 AND generation >= ? AND applied_generation < ?",
        )
        .bind(generation)
        .bind(now)
        .bind(generation)
        .bind(generation)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("mark_routes_applied: {e}")))?;

        if result.rows_affected() == 1 {
            return Ok(());
        }
        // Either idempotent success (already applied >= generation)
        // or an actual violation. Distinguish them by reading — the
        // row exists by contract if any of this ran.
        let row = self.load().await?;
        match row {
            Some(r) if r.applied_generation >= generation && generation <= r.generation => {
                Ok(()) // already credited; never move it backwards
            }
            Some(r) if generation > r.generation => Err(AppError::validation(format!(
                "cannot mark generation {generation} applied: the checkpointed \
                 intent is only generation {}",
                r.generation
            ))),
            Some(r) => Err(AppError::validation(format!(
                "cannot mark generation {generation} applied: applied_generation \
                 is {}",
                r.applied_generation
            ))),
            None => Err(AppError::validation(
                "cannot mark a route generation applied before any desired \
                 state was checkpointed",
            )),
        }
    }
}
