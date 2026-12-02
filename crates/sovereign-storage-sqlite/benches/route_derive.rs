//! Route inventory/derivation performance gate for F24.
//! Seeds 1,000 active apps with two verified domains each, then measures the
//! one-query SQLite inventory plus the core route derivation path.

use std::time::Instant;

use sovereign_core::ports::StoragePort;
use sovereign_core::use_cases::reconcile::derive_desired_routes;
use sovereign_storage_sqlite::SqliteState;
use sqlx::Executor;
use uuid::Uuid;

const DEFAULT_APPS: usize = 1_000;
const DOMAINS_PER_APP: usize = 2;
const PR_BUDGET_P95_MS: f64 = 200.0;
const NIGHTLY_10K_BUDGET_P95_MS: f64 = 500.0;

fn configured_apps() -> Result<usize, Box<dyn std::error::Error>> {
    let raw = std::env::var("P20_ROUTE_BENCH_APPS").unwrap_or_else(|_| DEFAULT_APPS.to_string());
    let apps: usize = raw.parse()?;
    if !(1_000..=10_000).contains(&apps) {
        return Err("P20_ROUTE_BENCH_APPS must be between 1000 and 10000".into());
    }
    Ok(apps)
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
    let apps = configured_apps()?;
    let expected = apps * DOMAINS_PER_APP;
    let budget_p95_ms = if expected >= 10_000 {
        NIGHTLY_10K_BUDGET_P95_MS
    } else {
        PR_BUDGET_P95_MS
    };
    let state = SqliteState::open_in_memory_named("p20-route-bench").await?;
    let pool = state.pool();
    let mut tx = pool.begin().await?;

    for app_index in 0..apps {
        let app_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO app (id, name, owner, env, config_yaml, status, created_at, updated_at) \
             VALUES (?, ?, 'system', 'prod', '', 'active', 1730000000, 1730000000)",
        )
        .bind(app_id.as_bytes().as_slice())
        .bind(format!("p20-route-{app_index}"))
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO deployment (id, app_id, image_ref, strategy, status, started_at, triggered_by, host_port) \
             VALUES (?, ?, 'local/p20:bench', 'recreate', 'healthy', 1730000000, 'system', ?)",
        )
        .bind(Uuid::new_v4().as_bytes().as_slice())
        .bind(app_id.as_bytes().as_slice())
        .bind(30_000_i64 + (app_index % 10_000) as i64)
        .execute(&mut *tx)
        .await?;

        for domain_index in 0..DOMAINS_PER_APP {
            sqlx::query(
                "INSERT INTO domain (id, app_id, hostname, tls_status, created_at, verified_at) \
                 VALUES (?, ?, ?, 'valid', 1730000000, 1730000000)",
            )
            .bind(Uuid::new_v4().as_bytes().as_slice())
            .bind(app_id.as_bytes().as_slice())
            .bind(format!("app-{app_index}-{domain_index}.p20.invalid"))
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;

    // Warm the pool and query plan before collecting samples.
    let warm = state.route_inventory().await?;
    if warm.len() != expected {
        return Err(format!("expected {expected} inventory rows, got {}", warm.len()).into());
    }
    let warm_routes = derive_desired_routes(&state).await?;
    if warm_routes.len() != expected {
        return Err(format!("expected {expected} routes, got {}", warm_routes.len()).into());
    }

    let mut inventory_ms = Vec::with_capacity(40);
    let mut derive_ms = Vec::with_capacity(40);
    for _ in 0..40 {
        let started = Instant::now();
        let rows = state.route_inventory().await?;
        inventory_ms.push(started.elapsed().as_secs_f64() * 1_000.0);
        if rows.len() != expected {
            return Err(format!("inventory row count drifted: {}", rows.len()).into());
        }

        let started = Instant::now();
        let routes = derive_desired_routes(&state).await?;
        derive_ms.push(started.elapsed().as_secs_f64() * 1_000.0);
        if routes.len() != expected {
            return Err(format!("route count drifted: {}", routes.len()).into());
        }
    }

    let inventory_p95 = percentile(&mut inventory_ms, 0.95);
    let derive_p95 = percentile(&mut derive_ms, 0.95);
    println!("P20 route inventory benchmark");
    println!("  apps/domains          : {apps}/{expected}");
    println!("  inventory p95         : {inventory_p95:.3} ms");
    println!("  derive p95            : {derive_p95:.3} ms");
    println!("  p95 ceiling            : {budget_p95_ms:.1} ms");
    println!("BENCH_RESULT route_inventory_p95_ms={inventory_p95:.3}");
    println!("BENCH_RESULT route_derive_p95_ms={derive_p95:.3}");

    if inventory_p95 >= budget_p95_ms || derive_p95 >= budget_p95_ms {
        return Err("route inventory/derive p95 exceeded the PR ceiling".into());
    }
    println!("PASS");
    Ok(())
}
