//! Audit query latency gate for F24. Seeds 100,000 append-only events and
//! measures timestamp/kind filtered queries at limits 100 and 1,000.

use std::time::Instant;

use sovereign_core::domain::{AuditKind, AuditQuery, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use sqlx::Executor;

const DEFAULT_ROWS: i64 = 100_000;
const PR_P95_LIMIT_100_MS: f64 = 10.0;
const PR_P95_LIMIT_1000_MS: f64 = 50.0;
const NIGHTLY_P95_LIMIT_MS: f64 = 20.0;

fn configured_rows() -> Result<i64, Box<dyn std::error::Error>> {
    let raw = std::env::var("P20_AUDIT_ROWS").unwrap_or_else(|_| DEFAULT_ROWS.to_string());
    let rows: i64 = raw.parse()?;
    if !(100_000..=1_000_000).contains(&rows) || rows % 4 != 0 {
        return Err("P20_AUDIT_ROWS must be a multiple of four from 100000 to 1000000".into());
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
    let nightly = rows_to_seed > DEFAULT_ROWS;
    let limit_100_budget = if nightly { NIGHTLY_P95_LIMIT_MS } else { PR_P95_LIMIT_100_MS };
    let limit_1000_budget = if nightly { NIGHTLY_P95_LIMIT_MS } else { PR_P95_LIMIT_1000_MS };
    let state = SqliteState::open_in_memory_named("p20-audit-bench").await?;
    let pool = state.pool();
    let mut tx = pool.begin().await?;
    for index in 0..rows_to_seed {
        // All rows are in a bounded timestamp window; one in four has the
        // measured kind, so the query exercises the time index + kind filter.
        let kind = if index % 4 == 0 { "deploy" } else { "system" };
        let ts = 1_730_000_000_i64 + index / 100;
        sqlx::query(
            "INSERT INTO audit_event (ts, actor, kind, target, payload, policy_decision) \
             VALUES (?, 'system:p20-bench', ?, 'app:p20-bench', '{}', NULL)",
        )
        .bind(ts)
        .bind(kind)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let query_for = |limit| AuditQuery {
        since: Some(Timestamp(1_730_000_000)),
        until: Some(Timestamp(1_731_000_000)),
        actor: None,
        kind: Some(AuditKind::Deploy),
        target: None,
        limit,
    };

    let mut limit_100 = Vec::with_capacity(40);
    let mut limit_1000 = Vec::with_capacity(40);
    for _ in 0..40 {
        let started = Instant::now();
        let rows = state.query_audit(query_for(100)).await?;
        limit_100.push(started.elapsed().as_secs_f64() * 1_000.0);
        if rows.len() != 100 {
            return Err(format!("limit=100 query returned {} rows", rows.len()).into());
        }

        let started = Instant::now();
        let rows = state.query_audit(query_for(1_000)).await?;
        limit_1000.push(started.elapsed().as_secs_f64() * 1_000.0);
        if rows.len() != 1_000 {
            return Err(format!("limit=1000 query returned {} rows", rows.len()).into());
        }
    }

    limit_100.sort_by(f64::total_cmp);
    limit_1000.sort_by(f64::total_cmp);
    let p95_100 = limit_100[((limit_100.len() as f64 * 0.95).ceil() as usize).saturating_sub(1)];
    let p95_1000 = limit_1000[((limit_1000.len() as f64 * 0.95).ceil() as usize).saturating_sub(1)];
    println!("P20 audit query benchmark");
    println!("  rows seeded           : {rows_to_seed}");
    println!("  limit=100 p95         : {p95_100:.3} ms (budget {limit_100_budget:.1} ms)");
    println!("  limit=1000 p95        : {p95_1000:.3} ms (budget {limit_1000_budget:.1} ms)");
    println!("BENCH_RESULT audit_query_100_p95_ms={p95_100:.3}");
    println!("BENCH_RESULT audit_query_1000_p95_ms={p95_1000:.3}");

    if p95_100 >= limit_100_budget || p95_1000 >= limit_1000_budget {
        return Err("audit query p95 exceeded its CI budget".into());
    }
    println!("PASS");
    Ok(())
}
