//! Real-process CLI cold-start benchmark (P13.3 / T14).
//!
//! Runs the sibling `sovereign version` executable, reports p50/p99, and
//! fails closed if the binary cannot be found or any invocation fails.
//! Budgets follow the phase plan: 50 ms debug floor, 10 ms release target.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Instant;

const RUNS: usize = 100;
const DEBUG_BUDGET_NS: u128 = 50_000_000;
const RELEASE_BUDGET_NS: u128 = 10_000_000;

fn find_binary() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let name = if cfg!(windows) { "sovereign.exe" } else { "sovereign" };
    let deps = current.parent()?;
    let candidates = [deps.join(name), deps.parent()?.join(name)];
    candidates.into_iter().find(|candidate| candidate.is_file())
}

fn percentile(sorted: &[u128], percentile: f64) -> u128 {
    let rank = ((sorted.len() as f64 * percentile).ceil() as usize).max(1);
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

fn main() {
    let Some(bin) = find_binary() else {
        eprintln!("FAIL: sovereign executable not found beside benchmark; build the binary first");
        std::process::exit(2);
    };

    let mut samples = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let started = Instant::now();
        let status = std::process::Command::new(&bin)
            .arg("version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap_or_else(|error| {
                eprintln!("FAIL: cannot spawn {}: {error}", bin.display());
                std::process::exit(2);
            });
        if !status.success() {
            eprintln!("FAIL: {} version exited with {status}", bin.display());
            std::process::exit(2);
        }
        samples.push(started.elapsed().as_nanos());
    }

    samples.sort_unstable();
    let p50 = percentile(&samples, 0.50);
    let p99 = percentile(&samples, 0.99);
    let budget = if cfg!(debug_assertions) {
        DEBUG_BUDGET_NS
    } else {
        RELEASE_BUDGET_NS
    };

    println!("cli_cold_start: p50={p50} ns p99={p99} ns budget={budget} ns runs={RUNS}");
    println!("BENCH_RESULT cli_cold_start={p99}");
    println!("BENCH_DETAIL cli_cold_start_p50={p50}");
    println!("BENCH_DETAIL cli_cold_start_p99={p99}");
    if p99 > budget {
        eprintln!("FAIL: cli cold-start p99 {p99} ns exceeded budget {budget} ns");
        std::process::exit(1);
    }
}
