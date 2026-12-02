//! Engine tick benchmark (P13.3 / T14).
//!
//! Measures the real `Engine::tick` claim/dispatch path at 0, 100 and 1,000
//! queued jobs using the in-memory SQLite adapter. Setup time is excluded.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use sovereign_core::domain::{NewJob, Timestamp};
use sovereign_core::ports::JobPort;
use sovereign_core::use_cases::orchestrator::{Engine, EngineConfig, JobContext, JobFailure, JobHandler};
use sovereign_storage_sqlite::SqliteState;

struct BenchHandler;

#[async_trait]
impl JobHandler for BenchHandler {
    async fn run(&self, _ctx: &JobContext) -> Result<Option<serde_json::Value>, JobFailure> {
        Ok(None)
    }
}

async fn one_sample(job_count: usize, sample: usize) -> u128 {
    let name = format!("engine-tick-bench-{}-{job_count}-{sample}", std::process::id());
    let store = Arc::new(SqliteState::open_in_memory_named(&name).await.expect("open in-memory SQLite"));
    let jobs = store.clone() as Arc<dyn JobPort>;

    for index in 0..job_count {
        jobs.submit_job(NewJob {
            kind: "bench.noop".to_string(),
            target_scope: None,
            target_server: None,
            idempotency_key: Some(format!("bench-{job_count}-{sample}-{index}")),
            max_attempts: 1,
            not_before: None,
            deadline: None,
            params: Some(serde_json::json!({ "index": index })),
            requires_approval: false,
            audit_correlation_id: None,
            created_by: "bench".to_string(),
        }).await.expect("seed benchmark job");
    }

    let engine = Engine::with_config(
        jobs.clone(),
        EngineConfig {
            max_concurrent: job_count.max(1),
            ..Default::default()
        },
    ).register("bench.noop", Arc::new(BenchHandler));

    let started = Instant::now();
    let report = engine.tick(Timestamp::now()).await;
    let elapsed = started.elapsed().as_nanos();
    assert_eq!(report.failures, 0, "benchmark tick reported storage/handler failures");
    assert_eq!(report.claimed as usize, job_count, "not all jobs were claimed in one tick");
    elapsed
}

async fn average(job_count: usize, runs: usize) -> u128 {
    let mut samples = Vec::with_capacity(runs);
    for sample in 0..runs {
        samples.push(one_sample(job_count, sample).await);
    }
    samples.iter().sum::<u128>() / samples.len() as u128
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let idle_ns = average(0, 10).await;
    let dispatch_100_ns = average(100, 5).await;
    let dispatch_1000_ns = average(1_000, 3).await;

    const IDLE_BUDGET_NS: u128 = 5_000_000;
    const DISPATCH_100_BUDGET_NS: u128 = 150_000_000;
    const DISPATCH_1000_BUDGET_NS: u128 = 1_500_000_000;

    println!("engine_idle_tick: avg={idle_ns} ns budget={IDLE_BUDGET_NS} ns");
    println!("engine_dispatch_100: avg={dispatch_100_ns} ns budget={DISPATCH_100_BUDGET_NS} ns");
    println!("engine_dispatch_1000: avg={dispatch_1000_ns} ns budget={DISPATCH_1000_BUDGET_NS} ns");
    println!("BENCH_RESULT engine_idle_tick={idle_ns}");
    println!("BENCH_RESULT engine_dispatch_100={dispatch_100_ns}");
    println!("BENCH_RESULT engine_dispatch_1000={dispatch_1000_ns}");

    // Allow fixed storage/coordination overhead while preventing a 10x input
    // increase from turning into a quadratic (>15x) tick-time increase.
    let linear_ceiling = dispatch_100_ns.saturating_mul(15).saturating_add(5_000_000);
    if idle_ns > IDLE_BUDGET_NS
        || dispatch_100_ns > DISPATCH_100_BUDGET_NS
        || dispatch_1000_ns > DISPATCH_1000_BUDGET_NS
        || dispatch_1000_ns > linear_ceiling
    {
        eprintln!("FAIL: engine tick exceeded an absolute or linear-scaling budget (1000-job linear ceiling {linear_ceiling} ns)");
        std::process::exit(1);
    }
}
