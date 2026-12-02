# Release Evidence Record — Template

This is an evidence template, not a claim that a release or soak has passed.
The source-package work executed local P12–P19 source-level verifiers and the P12 SQLite exercise; those results are recorded below and do not qualify a Rust build or release.
Create a separately reviewed copy for every release candidate and attach the
raw CI benchmark artifact and soak evidence bundle. Do not replace `NOT RUN`
with `PASS` unless the corresponding command and environment record exist.

## Release Metadata

- **Release version:** `NOT SET`
- **Control-plane protocol:** `NOT SET`
- **Minimum compatible protocol:** `NOT SET`
- **Git commit (40 hex):** `NOT RECORDED`
- **Target triple:** `NOT RECORDED`
- **Binary SHA-256:** `NOT RECORDED`
- **Build workflow/run URL:** `NOT RECORDED`
- **Operator / reviewer:** `NOT RECORDED`

## 1. Build and Test Qualification

| Gate | Result | Evidence |
|---|---|---|
| `cargo fmt --all -- --check` | NOT RUN | — |
| `cargo check --workspace --all-targets --locked` | NOT RUN | — |
| `cargo test --workspace --locked` | NOT RUN | — |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | NOT RUN | — |
| P12 static verifier | PASS (55 checks) | `scripts/verify-runtime-p12-static.py` |
| P12 SQLite exercises | PASS (5 exercises) | `scripts/verify-runtime-p12-sqlite.py` |
| P13 source static verifier | PASS (57 metric macro call sites; 12 required families; 7 benchmark gates; built-in soak-driver checks) | `scripts/verify-runtime-p13-static.py` |
| P18 DR source static verifier | PASS (80 source-contract checks; does not compile Rust) | `scripts/verify-runtime-p18-static.py` |
| P19 robustness source static verifier | PASS (73 source-contract checks; does not compile Rust or execute crash recovery) | `scripts/verify-runtime-p19-static.py` |
| P18 bundle format unit tests / Rust compile | NOT RUN — Rust toolchain unavailable | `cargo test -p sovereign-dr` |
| P18 two-host recovery drill | NOT RUN — disposable cloud hosts not provisioned | `scripts/dr-drill.sh` |
| GitHub Actions CI execution | NOT RUN | — |
| Rust Nginx/runtime compilation and tests | NOT RUN | Rust toolchain unavailable in this environment |
| P19 Rust unit/integration tests, formatting and Clippy | NOT RUN — Cargo/Rustc/Rustfmt unavailable | Includes pre-migration, admission, container-recovery and fault-injection tests |
| P19 live HTTP saturation and disk-pressure qualification | NOT RUN — no live daemon/runtime host | Requires route-class saturation, body-limit, disk-watermark and readiness/settlement observations |
| P19 full daemon process-kill recovery matrix | NOT IMPLEMENTED / NOT RUN | The child-abort isolation test exists; planned MockRuntime/effect journal and daemon restart matrix remain open |

## P18 Disaster Recovery Drill Record

- **Encrypted bundle bytes:** NOT RECORDED
- **Source export duration:** NOT RUN
- **Target import duration:** NOT RUN
- **Source/target binary SHA-256:** NOT RECORDED
- **Source schema / data epoch:** NOT RECORDED
- **Target schema / data epoch:** NOT RECORDED
- **Master identity re-wrap and secret decrypt:** NOT RUN
- **Restored app health URL / HTTP result:** NOT RUN
- **Imported jobs verified not auto-resumed:** NOT RUN
- **Disposable source destruction confirmed:** NOT RUN
- **Evidence directory / artifact URL:** NOT RECORDED

A source-level P18 verifier is not a substitute for this live two-host record.
Release sign-off requires a successful drill on disposable infrastructure.

## 2. Performance Measurements

Populate `benchmarks/baselines.json` only by running
`scripts/bench-record.sh --confirm` on a stable, documented benchmark host.
The benchmark command must pass its absolute budget before it can be recorded.

| Benchmark | Absolute budget (ns) | Recorded (ns) | Commit | Result |
|---|---:|---:|---|---|
| `state_transitions` | 1,000 | NOT MEASURED | — | NOT RUN |
| `cli_cold_start` (p99) | 10,000,000 | NOT MEASURED | — | NOT RUN |
| `engine_idle_tick` | 5,000,000 | NOT MEASURED | — | NOT RUN |
| `engine_dispatch_100` | 150,000,000 | NOT MEASURED | — | NOT RUN |
| `engine_dispatch_1000` | 1,500,000,000 | NOT MEASURED | — | NOT RUN |
| `reconcile_derive_1` | 10,000,000 | NOT MEASURED | — | NOT RUN |
| `reconcile_derive_1000` | 500,000,000 | NOT MEASURED | — | NOT RUN |

CI enforces the absolute budget and, after a measured baseline is recorded,
rejects a result more than 25% above that baseline. A missing baseline is
explicitly reported as pending and is not represented as a passing drift gate.

## 3. Soak Execution Record

- **Dedicated disposable host:** NOT CONFIRMED
- **OS / kernel:** NOT RECORDED
- **Container runtime and version:** NOT RECORDED
- **systemd version:** NOT RECORDED
- **Daemon binary SHA-256:** NOT RECORDED
- **Database path / initial schema version:** NOT RECORDED
- **Start / end timestamps (UTC):** NOT RECORDED
- **Actual duration:** NOT RUN
- **Evidence directory / artifact URL:** NOT RECORDED
- **Scenario driver version / SHA-256:** NOT RECORDED
- **Caddy-routed app health URL / app name:** NOT RECORDED
- **Journal warning capture (`journal_warnings.log`):** NOT RUN

### Readiness transitions

| Timestamp (UTC) | State | HTTP status | Reason / injected fault | Recovery seconds |
|---|---|---:|---|---:|
| NOT RUN | — | — | — | — |

### Invariants

| Signal | Expected | Observed | Result |
|---|---|---|---|
| Readiness false duration | Never exceeds 120 seconds | NOT RUN | NOT RUN |
| Caddy-routed app health | 2xx; outages recover within 120 seconds | NOT RUN | NOT RUN |
| Jobs beyond lease + 120s grace | 0 | NOT RUN | NOT RUN |
| Duplicate idempotency submissions | Exactly one job identity | NOT RUN | NOT RUN |
| Disposable app deploy | Durable deploy succeeds | NOT RUN | NOT RUN |
| Cancellation scenario | Explicitly confirmed by scenario driver | NOT RUN | NOT RUN |
| Retention scenario | Explicitly confirmed by scenario driver | NOT RUN | NOT RUN |
| SQLite schema version | Unchanged during soak | NOT RUN | NOT RUN |
| Audit event row count | Monotonic non-decreasing | NOT RUN | NOT RUN |
| Daemon SIGKILL recovery | Ready within 120 seconds | NOT RUN | NOT RUN |
| Container-runtime restart recovery | Ready within 120 seconds | NOT RUN | NOT RUN |

### End-of-run inventory

- **Queued jobs:** NOT RECORDED
- **Running / inspecting jobs:** NOT RECORDED
- **`needs_operator` jobs:** NOT RECORDED
- **Dead outbox entries:** NOT RECORDED
- **Audit event count:** NOT RECORDED
- **Open incidents / operator interventions:** NOT RECORDED

## 4. P19 Robustness Qualification Record

- **P19 source verifier:** PASS — 73/73 checks. This validates source contracts and CI wiring only.
- **P12–P18 regression verifiers:** PASS — P12 static 55/55; P12 SQLite 5/5; P13 source verifier (57 metric call sites, 12 required metrics, 7 benchmark gates); P14 57/57; P15 67/67; P16 38/38; P17 55/55 (with separately documented P17 release gates still pending); P18 80/80.
- **Cargo/Rust toolchain:** NOT AVAILABLE. `cargo`, `rustc`, and `rustfmt` were not found in the implementation environment.
- **Container runtime:** NOT AVAILABLE. `docker` and `podman` were not found.
- **Fault-injection subprocess test:** Added and wired into CI, but NOT RUN locally.
- **Full P19 daemon crash/restart matrix:** NOT IMPLEMENTED / NOT RUN. The planned mock runtime/effect journal and ten-point process-kill matrix remain outstanding.
- **HTTP route saturation / disk-pressure test:** NOT RUN. Static admission and disk-guard checks pass, but live pressure behavior is unqualified.
- **Deploy container adoption unit tests:** Added, NOT RUN because Rust toolchain is unavailable.

A 73/73 static result is not Rust compilation, integration-test success, or G5 production acceptance.

## 5. Sign-off

- **Engineering owner:** NOT SIGNED
- **Operations owner:** NOT SIGNED
- **Security reviewer:** NOT SIGNED
- **Release decision:** NOT DECIDED

A release is not production-qualified while any mandatory section remains
`NOT RUN`, `NOT RECORDED`, or `NOT SIGNED`.
