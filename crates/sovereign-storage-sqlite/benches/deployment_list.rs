//! Nightly deployment-list latency gate at 100,000 historical rows.
//!
//! The benchmark exercises the same StoragePort method used by the CLI and
//! operator surfaces, rather than a hand-written approximation of its SQL.

use std::time::Instant;

use sovereign_core::domain::{AppId, DeploymentId};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use sqlx::Executor;

const DEFAULT_ROWS: i64 = 100_000;
const P95_LIMIT_MS: f64 = 10.0;
const PAGE_SIZE: u32 = 100;

fn configured_rows() -> Result<i64, Box<dyn std::error::Error>> {
    let raw = std::env::var("P20_DEPLOYMENT_ROWS").unwrap_or_else(|_| DEFAULT_ROWS.to_string());
    let rows: i64 = raw.parse()?;
    if !(100_000..=1_000_000).contains(&rows) {
        return Err("P20_DEPLOYMENT_ROWS must be between 100000 and 1000000".into());
    }
    Ok(rows)
}

fn percentile(values: &mut [f64], q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let index = ((values.len() as f64 * q).ceil() as usize)
        .saturating_sub(1)
        .min(values.len().saturating_sub(1));
    values[index]
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rows_to_seed = configured_rows()?;
    let state = SqliteState::open_in_memory_named("p20-deployment-list-bench").await?;
    let pool = state.pool();
    let app_id = AppId::from_bytes([0xA5; 16]);
    let now = 1_730_000_000_i64;

    sqlx::query(
        "INSERT INTO app (id, name, owner, env, config_yaml, status, created_at, updated_at) \
         VALUES (?, 'p20-deployment-list', 'system', 'prod', 'name: bench', 'active', ?, ?)",
    )
    .bind(app_id.as_uuid())
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    let mut tx = pool.begin().await?;
    for index in 0..rows_to_seed {
        let id = DeploymentId::from_bytes((index as u128 + 1).to_be_bytes());
        sqlx::query(
            "INSERT INTO deployment (id, app_id, image_ref, strategy, status, started_at, triggered_by) \
             VALUES (?, ?, 'registry.example/bench:v1', 'bluegreen', 'healthy', ?, 'system')",
        )
        .bind(id.as_uuid())
        .bind(app_id.as_uuid())
        .bind(now + index)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    // Warm the exact index/query path before measuring.
    let warm = state.list_deployments(app_id, PAGE_SIZE).await?;
    if warm.len() != PAGE_SIZE as usize {
        return Err(format!("warmup returned {} rows, expected {PAGE_SIZE}", warm.len()).into());
    }

    let mut samples = Vec::with_capacity(40);
    for _ in 0..40 {
        let started = Instant::now();
        let rows = state.list_deployments(app_id, PAGE_SIZE).await?;
        samples.push(started.elapsed().as_secs_f64() * 1_000.0);
        if rows.len() != PAGE_SIZE as usize {
            return Err(format!("deployment list returned {} rows, expected {PAGE_SIZE}", rows.len()).into());
        }
    }
    let p95 = percentile(&mut samples, 0.95);
    println!("P20 deployment list benchmark");
    println!("  rows seeded           : {rows_to_seed}");
    println!("  page size             : {PAGE_SIZE}");
    println!("  p95                   : {p95:.3} ms (budget {P95_LIMIT_MS:.1} ms)");
    if p95 >= P95_LIMIT_MS {
        return Err("deployment list p95 exceeded 10ms budget".into());
    }
    println!("PASS");
    Ok(())
}
