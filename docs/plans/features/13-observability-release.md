# 13 — Observability, performance and release: make "is it healthy?" answerable

**Features:** F15 (observability), F16 (performance), F17 (release readiness).
**Test families:** T14 (benchmarks with committed baselines), T15 (soak).
**Gate:** G2 for 13.1–13.3; G3 for 13.4.
**Depends on:** doc 01 (engine status), doc 05 (outbox depth), doc 11 (fleet
status).

> **Implementation status (2026-11-23):** P13 source work is implemented, but
> the phase is **not production-qualified**. P13.1 readiness/liveness and the
> systemd watchdog are present. P13.2 adds store-backed operational metrics
> with bounded label values and source-level cardinality checks. P13.3 adds
> real-process/engine/reconciliation benchmark harnesses, absolute budgets,
> drift checking, and an explicit baseline-recording tool; measured baselines
> remain unrecorded. P13.4 adds a fail-closed disposable-host soak runner, a
> repository-owned real-job scenario driver (duplicate deploy, approval-gated
> cancellation, and retention prune), an opt-in self-hosted workflow, version
> protocol metadata, protocol-range compatibility checks, and a release
> evidence template. No soak has run in this environment.
> Rust formatting, compilation, workspace tests, Clippy, live systemd fault
> injection, benchmark execution, and a 24-hour soak remain acceptance gates.
> The release/soak cadence also requires a **weekly DR round-trip drill** using
> `scripts/dr-drill.sh` on disposable source and target hosts. Record encrypted
> bundle bytes, export and import wall time, schema/data epoch, source/target
> binary hashes, app health result, and evidence path in
> `docs/release-evidence.md`. A static verifier does not satisfy this drill.
>
> The **Current state (verified)** table below is the initial audit snapshot
> that motivated this plan; it is historical baseline evidence, not the status
> of the current implementation.

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| `GET /health` | **always 200** — `{"status":"ok", version, uptime}`; unauthenticated | `daemon.rs:1058-1068`; route `:150` |
| `GET /readyz` | **absent** | no route in `daemon.rs:100-155` |
| Engine readiness | **implemented but never exposed**: `EngineStatus::is_ready(now, tolerance)`, `Engine::status()` | `orchestrator.rs:457-508`, `:568` |
| `DaemonState` | carries `jobs`, `notification_tx`, `oidc` — **not** the engine status | `daemon.rs:29-43` |
| systemd readiness | `sd_notify("READY=1")` sent; installed unit is `Type=simple`, which ignores it; static unit is `Type=notify` | `daemon.rs:1169`, `:1274-1300`; `scripts/sovereign.service` |
| systemd watchdog | **none** — no `WatchdogSec=`, no `WATCHDOG=1` ping | repo-wide grep |
| `GET /metrics` | Prometheus text, bearer-protected, 503 without a recorder | `daemon.rs:1112-1137` |
| HTTP metrics | `http_request_duration_seconds{path,method,status}` | `daemon.rs:193-202` |
| Daemon metrics | `sovereign_daemon_up{version}`; `sovereign_api_auth_failures_total{reason}`; `sovereign_login_*`; `sovereign_api_tokens_pruned_total` | `daemon.rs:258-845`, `:1160` |
| Engine metrics | `sovereign_job_retries_total{class}`, `sovereign_job_runtime_seconds` | `orchestrator.rs:1051`, `:1170` |
| State-transition bench | real budget gate: plain `main`, exits non-zero above 1 µs | `benches/state_transitions.rs`; `ci.yml:82-87` |
| `sovereign bench boot` | measures `env!("CARGO_PKG_VERSION")` in a loop — **not a process, not the CLI** | `commands_bench.rs:33-46` |
| `bench deploy` / `bench webhook` | print "not yet implemented" | `commands_bench.rs:24-31` |
| Coverage / size gates | storage adapter ≥ 80 % lines; musl binary ≤ 25 MB | `ci.yml:91-110`, `:171-176` |
| Soak test | **none.** `fuzz.yml` exists; no long-run workflow | `.github/workflows/` |
| `sovereign version` | `sovereign {semver}`; JSON variant has only `version` | `commands.rs:306-316` |
| README claims OIDC "Not started" | **false** — `daemon_oidc.rs` ships Google + GitHub | `README.md:130` (V12) |

### What is actually wrong

1. **The probe lies.** The one endpoint a load balancer or systemd is told to
   trust returns 200 regardless of whether the engine is stalled on storage
   errors, whether the database is readable, or whether the disk is full. The
   engine already computes the answer (`is_ready`) and nobody reads it.
2. **The installed unit cannot use the readiness the daemon sends.** `Type=simple`
   makes `READY=1` a no-op, and nothing pings a watchdog, so a daemon that is up
   but wedged (a deadlock in the engine, a stuck storage pool) is "running" to
   systemd forever.
3. **The benchmark measures the compiler.** `bench boot` times `env!` reads in
   the same process; the number it prints is not the cold-start it claims to
   protect.
4. **One document lies about a shipped feature.** V12 is small but it is the
   kind of error that makes every other status row suspect.

---

## 2. Phase 13.1 — Liveness and readiness are different questions

**Change.** `/health` stays "the process is answering". A new `/readyz` answers
"the process can still do its job", with reasons, and the installed unit learns
to use both.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/orchestrator.rs` — add
  `EngineStatus::readiness(now, tolerance) -> Readiness { ready, reasons }`
  built on the existing `is_ready`; reasons are a closed enum
  (`stalled`, `no_tick`, `tick_overdue`, `storage`, `disk`), never free text
  with internal detail.
- `modify:` `crates/sovereign/src/commands_daemon.rs` — pass
  `orchestrator.engine.status()` into `daemon::run`.
- `modify:` `crates/sovereign/src/daemon.rs`
  - `DaemonState` gains `engine_status: Option<Arc<EngineStatus>>` (`None` in
    tests that do not build an engine);
  - `GET /readyz` (unauthenticated, like `/health`): runs, in order, the tick
    check, a `storage.schema_version()` read, and a free-space check; 200 with
    `{"ready":true}` or 503 with `{"ready":false,"reasons":[…]}`.
  - free space: `nix::sys::statvfs` on the **parent of `db_path`** (the `nix`
    `fs` feature is already a workspace dependency — `Cargo.toml:79`; adding
    `nix.workspace = true` to `crates/sovereign/Cargo.toml` is part of this
    commit), floor `SOVEREIGN_READY_MIN_FREE_MB` (default 512). Non-Unix
    returns ready for this check and says so in a debug log — the production
    target is Linux.
  - `/health` keeps its response shape; its doc comment stops claiming it
    reflects health.
- `modify:` `crates/sovereign/src/daemon.rs` — `systemd_unit`: `Type=notify`,
  `NotifyAccess=main`, `WatchdogSec=30`, and a task that sends `WATCHDOG=1`
  every 10 s **only while readiness is true** (a ready process that stops
  pinging is exactly the wedge the watchdog exists to catch).
- `modify:` `crates/sovereign/src/scripts/sovereign.service` — add
  `WatchdogSec=30`.
- `modify:` `crates/sovereign/src/daemon.rs` tests — `health_is_liveness_only`,
  `readyz_reflects_a_stalled_engine`, `readyz_reports_a_storage_error`,
  `readyz_is_unauthenticated`.
- `modify:` `crates/sovereign/openapi.json` — `/readyz` path + schema (the drift
  test at `daemon.rs:2399` enforces this).

**Exit criteria.** With the storage handle closed underneath it, `/readyz`
returns 503 `reasons:["storage"]` while `/health` still returns 200; stopping
the engine's tick flips `/readyz` without touching liveness; a systemd host
shows the unit as `active (running)` and a watchdog reset when the daemon is
`SIGSTOP`ped for 40 s.

---

## 3. Phase 13.2 — Metrics with a closed label set

**Change.** The exposition describes the system's obligations, not only its
process. Every label has a bounded domain.

**Files**

- `modify:` `crates/sovereign/src/daemon.rs` and
  `crates/sovereign-core/src/use_cases/orchestrator.rs` — emit, on each tick or
  scrape:

| Metric | Type | Labels (closed) |
|---|---|---|
| `sovereign_build_info` | gauge 1 | `version`, `protocol` |
| `sovereign_ready` | gauge | — |
| `sovereign_job_queue_depth` | gauge | `kind` (registered kinds only) |
| `sovereign_job_in_flight` | gauge | `kind` |
| `sovereign_job_oldest_queued_seconds` | gauge | `kind` |
| `sovereign_job_settled_total` | counter | `kind`, `state` (terminal states only) |
| `sovereign_schedule_lag_seconds` | gauge | `kind` |
| `sovereign_outbox_pending` / `sovereign_outbox_dead` | gauge | — |
| `sovereign_fleet_servers` | gauge | `status` (the five non-terminal values) |
| `sovereign_cert_expiry_seconds` | gauge (min across inventory) | `mode` (`caddy`, `internal`) |
| `sovereign_route_generation_drift` | gauge | `engine` (`caddy`, `nginx`) |

- `modify:` `crates/sovereign/src/daemon.rs` — `sovereign_daemon_up` loses its
  `version` label (it moves to `sovereign_build_info`; a scrape should not gain
  a series on every release). Existing dashboards are updated in the same
  commit.
- `new:` `crates/sovereign-core/src/use_cases/metrics.rs` — the label helpers
  and a `Cardinality` test-only assertion that every registry key is one of the
  strings above. The rule: **no job ids, app ids, hostnames or error messages
  in a label.** App *names* are allowed only where the inventory bounds them,
  and this phase does not need them.

**Exit criteria.** A test enumerates every `metrics::` call site in the
workspace and fails on a label key not in the allow-list; `/metrics` parses
under Prometheus' text parser; a stalled engine is visible as
`sovereign_ready 0` and queue depth aging, without reading logs.

---

## 4. Phase 13.3 — Benchmarks that measure the product (T14)

**Change.** The benchmark harness spawns the real binary and drives the real
engine, and every baseline is a committed file a reviewer can diff.

**Files**

- `new:` `crates/sovereign/benches/cli_cold_start.rs` — `harness = false`;
  spawns `current_exe`'s sibling `sovereign version` (or `target/{debug,release}/sovereign`)
  N times, reports p50/p99, exits non-zero above the budget (50 ms debug-floor,
  10 ms release as the real target; one budget constant, documented).
- `new:` `crates/sovereign-core/benches/engine_tick.rs` — `harness = false`;
  runs `Engine::tick` against the in-memory SQLite adapter with 0, 100 and
  1,000 queued jobs; budget for the idle tick and per-job dispatch.
- `new:` `crates/sovereign-core/benches/reconcile_derive.rs` — derive 1 and
  1,000 routes from a fixture inventory; the reconciler's tick is on the
  daemon's hot path.
- `new:` `benchmarks/baselines.json` — `{"name": {"budget_ns": …, "recorded_ns":
  …, "commit": …}}`; updated only by the `bench-record` script in the same PR
  that changes the code, so a regression is a reviewable diff.
- `modify:` `.github/workflows/ci.yml` — one step runs all three benches; a
  measured value above `budget_ns` fails; above `recorded_ns × 1.25` also fails
  (drift, even when inside budget).
- `modify:` `crates/sovereign/src/commands_bench.rs` — `bench boot` delegates
  to the real-process measurement; `bench deploy`/`bench webhook` are deleted
  rather than left as "not yet implemented" (the plan does not commit to them).

**Exit criteria.** `cargo bench -p sovereign --bench cli_cold_start` exits
non-zero when the binary is artificially slowed by 2×; the CI step fails on a
25 % drift; `benchmarks/baselines.json` has one entry per bench.

---

## 5. Phase 13.4 — Soak, version surface, and evidence (T15)

**Change.** The release claim is backed by a long run, and the version string
carries the protocol the fleet depends on.

**Files**

- `new:` `scripts/soak.sh` — 24 h (configurable) against a disposable host:
  one `soak-` dev Docker app behind Caddy, the daemon under systemd; every
  hour: kill `-9` and restart; every 15 min: submit a duplicate-idempotency
  deploy, a cancel, and a retention prune; every 6 h: restart Docker. Checks
  the app's Caddy-routed health URL in addition to daemon readiness. Collects:
  `/readyz` transitions, `sovereign_job_*` samples, journal warnings, row
  counts, and the audit tail. Exits non-zero on: a job stuck `running` past
  its lease with no reclaim, `readyz` false for > 2 min, or a migration on a
  populated DB.
- `new:` `crates/sovereign/src/bin/sovereign-soak-driver.rs` — opens the
  existing SQLite database without migrations and exercises duplicate deploy,
  approval-gated cancellation, and real retention through the durable job port.
- `new:` `.github/workflows/soak.yml` — builds the repository-owned driver,
  then supports `workflow_dispatch` + weekly schedule on a self-hosted runner;
  uploads the evidence bundle as an artifact.
- `modify:` `crates/sovereign/src/commands.rs` — `sovereign version --json`
  returns `{version, protocol, target_triple, features: {git, build, fleet}}`;
  text output adds the protocol.
- `modify:` `crates/sovereign-update` — the release manifest carries `protocol`
  and `min_protocol`; `update check` warns and `update apply` refuses a binary
  whose protocol major differs from the running one (ties doc 06's channel
  policy to doc 11's compatibility rule).
- `modify:` `README.md` (V12 + status truth) —
  - delete "OIDC/SSO" from **Not started**; move it to the shipped rows with
    its actual scope (Google + GitHub, no SCIM);
  - the status table gains the states this plan produced (`auto-pull`,
    `fleet`, `cloud`), each pointing at its doc;
  - remove the duplicated doctor bullet at `README.md:126-136` (it appears
    twice).
- `modify:` `crates/sovereign/llms.txt` — the same corrections, since it is
  the machine-readable copy.
- `new:` `docs/release-evidence.md` — the template the soak run fills: commit,
  binary hash, bench table, soak duration, every `/readyz` transition with a
  timestamp, and the open `needs_operator` jobs at the end. The file is a
  *record*, not a plan; it is committed per release.

**Exit criteria.** A 24 h soak completes with zero stuck jobs and zero
unexplained readiness flips; `sovereign version --json` parses and includes a
protocol; README's status table has no claim contradicted by the tree (the
existing docs-vs-CLI test, `daemon.rs:2399`, is extended to cover the status
rows this plan adds).

---

## 6. Test families

### T14 — benchmarks

| Test | Asserts |
|---|---|
| `cli_cold_start_has_a_budget` | over-budget exits non-zero |
| `engine_idle_tick_is_within_budget` | 0-job tick under its budget |
| `engine_dispatch_scales_linearly` | 1,000-job tick under budget; no quadratic blowup |
| `baselines_are_complete` | every bench name in the JSON, with a commit |

### T15 — soak

| Signal | Passes when |
|---|---|
| readiness | false only when the injected fault is active; recovers within 60 s |
| jobs | no `running` row older than `lease + grace`; every `-9` leaves a reclaimable row |
| duplicates | hourly duplicate deploys produce one job (idempotency) |
| audit | append-only: count only grows; retention never removes an audit row (I8) |
| migrations | schema version stable across restarts; no table rebuild |

The soak is a script + artifact, not a unit test; its assertions are the
script's exit conditions.

---

## 7. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 13.1 | `/readyz`, watchdog, unit fix | the probes every later measurement reads |
| 13.2 | metric set + allow-list test | dashboards and soak read the same names |
| 13.3 | benchmark harness + baselines | G2's performance evidence |
| 13.4 | soak, version protocol, README truth | G3's release evidence |
