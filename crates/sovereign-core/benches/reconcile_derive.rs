//! Route derivation benchmark (P13.3 / T14).
//!
//! Builds real app/deployment inventory in SQLite and measures route
//! derivation at 1 and 1,000 active routes. Fixture creation is excluded.

use std::sync::Arc;
use std::time::Instant;

use sovereign_core::domain::{
    AppEnv, AppId, Deployment, DeploymentEvent, DeploymentStatus, NewApp, NewDeployment, Strategy,
};
use sovereign_core::ports::StoragePort;
use sovereign_core::use_cases::reconcile::derive_desired_routes;
use sovereign_storage_sqlite::SqliteState;

async fn create_app(storage: &dyn StoragePort, name: &str) -> AppId {
    storage.create_app(
        NewApp {
            name: name.into(),
            owner: "user:benchmark".into(),
            env: AppEnv::Dev,
            config_yaml: format!("kind: app\nname: {name}\n"),
            ..Default::default()
        },
        "user:benchmark",
    ).await.expect("create app").id
}

async fn create_healthy_deployment(storage: &dyn StoragePort, app_id: AppId, host_port: u16) -> Deployment {
    let mut deployment = storage.begin_deployment(
        NewDeployment {
            app_id,
            image_ref: "nginx:alpine".into(),
            strategy: Strategy::Recreate,
            triggered_by: "system".into(),
            risk_score: None,
            job_id: None,
        },
        "system",
    ).await.expect("begin deployment");

    for next in [
        DeploymentStatus::Building,
        DeploymentStatus::Pushing,
        DeploymentStatus::Starting,
        DeploymentStatus::Healthy,
    ] {
        deployment = storage.transition_deployment(
            deployment.id,
            DeploymentEvent { to: next, error: None, failure: None, actor: "system".into() },
            "system",
        ).await.expect("advance deployment");
    }

    storage.set_deployment_host_port(deployment.id, host_port, "system")
        .await.expect("set host port")
}

async fn build_inventory(size: usize) -> Arc<SqliteState> {
    assert!(size <= 50_000, "benchmark size exceeds safe fixture bound");
    let name = format!("reconcile-bench-{}-{size}", std::process::id());
    let store = Arc::new(SqliteState::open_in_memory_named(&name).await.expect("open SQLite"));
    for index in 0..size {
        let app_id = create_app(store.as_ref(), &format!("bench-app-{index:04}")).await;
        let port = 8_000 + index as u16;
        create_healthy_deployment(store.as_ref(), app_id, port).await;
    }
    store
}

async fn measure(size: usize, repetitions: usize) -> u128 {
    let store = build_inventory(size).await;
    let _ = derive_desired_routes(store.as_ref()).await.expect("warm-up derive");
    let started = Instant::now();
    for _ in 0..repetitions {
        let routes = derive_desired_routes(store.as_ref()).await.expect("derive routes");
        assert_eq!(routes.len(), size, "derived route count differs from fixture size");
    }
    started.elapsed().as_nanos() / repetitions as u128
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let one_ns = measure(1, 20).await;
    let thousand_ns = measure(1_000, 5).await;
    const ONE_BUDGET_NS: u128 = 10_000_000;
    const THOUSAND_BUDGET_NS: u128 = 500_000_000;

    println!("reconcile_derive_1: avg={one_ns} ns budget={ONE_BUDGET_NS} ns");
    println!("reconcile_derive_1000: avg={thousand_ns} ns budget={THOUSAND_BUDGET_NS} ns");
    println!("BENCH_RESULT reconcile_derive_1={one_ns}");
    println!("BENCH_RESULT reconcile_derive_1000={thousand_ns}");

    if one_ns > ONE_BUDGET_NS || thousand_ns > THOUSAND_BUDGET_NS {
        eprintln!("FAIL: route derivation exceeded an absolute latency budget");
        std::process::exit(1);
    }
}
