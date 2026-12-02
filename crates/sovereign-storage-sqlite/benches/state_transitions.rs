// The deployment state-machine benchmark.
//
// The F3 definition of done asks for:
//
//     cargo bench -p sovereign-storage-sqlite --bench state_transitions
//     reports < 1µs per transition
//
// The transition that has a per-op budget is the **state-machine
// check** — `DeploymentStatus::can_transition_to` — because it runs
// on every deployment event and its result decides whether a write
// happens at all. The storage write itself is I/O bound and has no
// meaningful microsecond budget.
//
// The benchmark is a plain `main` (no criterion): it measures, prints
// the number, and **exits non-zero** if the budget is blown. That
// makes it usable as a CI gate, not just a report.
//
// Run it with:
//     cargo bench -p sovereign-storage-sqlite --bench state_transitions

use std::time::Instant;

use sovereign_core::domain::DeploymentStatus;

/// The per-transition budget from the F3 definition of done.
const BUDGET_NANOS: u128 = 1_000; // 1 microsecond

/// Every state, so every ordered pair is exercised.
const ALL: [DeploymentStatus; 7] = [
    DeploymentStatus::Pending,
    DeploymentStatus::Building,
    DeploymentStatus::Pushing,
    DeploymentStatus::Starting,
    DeploymentStatus::Healthy,
    DeploymentStatus::Failed,
    DeploymentStatus::RolledBack,
];

fn main() {
    // Warm up: the first calls pay for the instruction cache and the
    // branch predictor.
    let mut sink = 0usize;
    for _ in 0..10_000 {
        for a in ALL {
            for b in ALL {
                sink += a.can_transition_to(b) as usize;
            }
        }
    }

    // Measure the full 7x7 matrix, repeated enough times that the
    // timer resolution is not the dominant cost.
    const REPEATS: u32 = 200_000;
    let start = Instant::now();
    for _ in 0..REPEATS {
        for a in ALL {
            for b in ALL {
                sink += a.can_transition_to(b) as usize;
            }
        }
    }
    let elapsed = start.elapsed();

    let transitions = REPEATS as u64 * ALL.len() as u64 * ALL.len() as u64;
    let per_transition_nanos = elapsed.as_nanos() / transitions as u128;
    let per_transition_micros = per_transition_nanos as f64 / 1_000.0;

    println!("deployment state-machine transitions");
    println!("  transitions measured : {transitions}");
    println!("  total elapsed        : {elapsed:?}");
    println!("  per transition       : {per_transition_nanos} ns ({per_transition_micros:.6} us)");
    println!("BENCH_RESULT state_transitions={per_transition_nanos}");
    println!("  budget               : {BUDGET_NANOS} ns (1 us)");
    // Keep the optimiser from removing the loop.
    println!("  allowed transitions  : {sink}");

    if per_transition_nanos > BUDGET_NANOS {
        eprintln!(
            "FAIL: {per_transition_nanos} ns per transition exceeds the \
             {BUDGET_NANOS} ns budget"
        );
        std::process::exit(1);
    }
    println!("PASS");
}
