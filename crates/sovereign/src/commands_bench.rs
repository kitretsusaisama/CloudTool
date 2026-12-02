//! `sovereign bench` — real-process performance checks.
//!
//! This command measures a fresh process executing `sovereign version`, not
//! an in-process env! read. The standalone cargo bench adds the CI budget gate.

use std::time::Instant;

use crate::cli::BenchCmd;
use crate::commands::Dispatch;
use crate::output::{Envelope, Output};
use tracing::instrument;

const BOOT_BUDGET_NS: u128 = 50_000_000;

#[instrument(skip(out))]
pub async fn run(cmd: &BenchCmd, out: &Output) -> Dispatch {
    match cmd {
        BenchCmd::Boot { iterations } => boot(*iterations, out).await,
    }
}

fn percentile(sorted: &[u128], quantile: f64) -> u128 {
    let rank = ((sorted.len() as f64 * quantile).ceil() as usize).max(1);
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

async fn boot(iterations: u32, out: &Output) -> Dispatch {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            let _ = out.err(&format!("cannot determine current executable: {error}"));
            return Dispatch::Err(crate::exit::AppExit::Generic);
        }
    };

    let count = iterations.clamp(30, 200) as usize;
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let started = Instant::now();
        let status = std::process::Command::new(&exe)
            .arg("version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let status = match status {
            Ok(status) if status.success() => status,
            Ok(status) => {
                let _ = out.err(&format!("benchmark child exited unsuccessfully: {status}"));
                return Dispatch::Err(crate::exit::AppExit::Generic);
            }
            Err(error) => {
                let _ = out.err(&format!("cannot spawn benchmark child: {error}"));
                return Dispatch::Err(crate::exit::AppExit::Generic);
            }
        };
        let _ = status;
        samples.push(started.elapsed().as_nanos());
    }

    samples.sort_unstable();
    let p50 = percentile(&samples, 0.50);
    let p95 = percentile(&samples, 0.95);
    let budget = BOOT_BUDGET_NS;
    let payload = Envelope::ok(serde_json::json!({
        "iterations": count,
        "p50_ns": p50,
        "p95_ns": p95,
        "budget_ns": budget,
        "binary": exe,
        "note": "fresh-process startup for `sovereign version`; target p95 < 50 ms",
    }));

    if p95 >= budget {
        let _ = out.err(&format!(
            "CLI cold-start p95 {p95} ns did not meet the strict {budget} ns budget"
        ));
        let _ = out.success(&payload);
        return Dispatch::Err(crate::exit::AppExit::Generic);
    }

    let _ = out.success(&payload);
    Dispatch::Ok
}
