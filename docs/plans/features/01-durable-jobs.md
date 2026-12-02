# 01 — Durable jobs: prove the engine, then make a deploy a job

**Features:** F6 (durable jobs), the execution substrate for every other document.
**Test families:** T7 (engine), T6 (deploy-as-job).
**Gate:** G1.
**Depends on:** nothing. This is the spine.

---

## 1. Current state (verified)

The engine is **written and wired**. What is missing is *proof* and a *handler*.

| Thing | State | Evidence |
|---|---|---|
| `Engine`, `JobHandler`, `JobContext`, `EngineStatus` | complete, 1628 lines | `crates/sovereign-core/src/use_cases/orchestrator.rs` |
| `engine.run(cancel)` spawned by the daemon | **yes** | `crates/sovereign/src/commands_daemon.rs:341-345` |
| Schedules installed at startup | **yes** | `commands_daemon.rs:328` → `Orchestrator::install_schedules` `daemon_jobs.rs:384` |
| `job`, `schedule`, `event_inbox`, `event_outbox` tables | **yes** | `crates/sovereign-storage-sqlite/migrations/0029_orchestrator.sql` |
| Fencing-token claim transaction | **yes**, one statement | `storage-sqlite/src/jobs.rs:1377-1404` |
| Per-scope serialization | **yes**, partial unique index | `0029:112` `uq_job_live_scope` |
| `sovereign job` CLI (7 sub-commands) | **yes**, with `--dry-run` gate | `commands_job.rs`, `cli.rs:475`, `commands.rs:113-123` |
| `JobSummary` dashboard DTO | **yes** | `sovereign-proto/src/lib.rs:165`, `daemon.rs:1004` |
| Handlers registered | 4 — `routes.reconcile` (only if a proxy is configured), `certs.renew`, `retention.prune`, `health.probe` (only if the runtime is reachable) | `daemon_jobs.rs:315-374` |
| **A handler for `deploy`** | **MISSING.** The constant exists (`domain/job.rs:261`); the kind is neither registered nor scheduled. A submitted deploy job is claimed, then settled `permanent` with *"no handler registered for kind deploy"* (`orchestrator.rs:990-1004`) | — |
| **Any engine-driven test** | **MISSING.** `Engine::tick` is called from exactly one place — inside `run` (`orchestrator.rs:666`). No test constructs an `Engine` | — |
| Terminal job-row retention | **yes** | `storage-sqlite/src/retention.rs:78-86` |

Storage-level tests exist and are good — `crates/sovereign-storage-sqlite/tests/orchestrator.rs`
(39 tests) covers the claim, fence, CAS and schedule primitives. They test the
*adapter*. Nothing tests the *engine* that drives it.

### Why this matters

The engine loop owns the invariants the whole product rests on: leases,
fencing, catch-up, stall detection, drain. A bug there is not a bug in a
feature — it is a bug in every feature. Today the only thing standing between
that loop and a silent regression is that nobody has written a test.

---

## 2. Phase 01.0 — Land the untracked engine

**Change.** Commit what already exists, before anything is built on it. This is
not "write code"; it is "make the baseline reviewable".

**Files**

- `new (untracked → committed):` `crates/sovereign-core/src/use_cases/orchestrator.rs`
- `new (untracked → committed):` `crates/sovereign-core/src/ports/jobs.rs`
- `new (untracked → committed):` `crates/sovereign-core/src/domain/job.rs`
- `new (untracked → committed):` `crates/sovereign-core/src/use_cases/{reconcile,retention,recover}.rs`
- `new (untracked → committed):` `crates/sovereign-core/src/domain/{certificate,hosting,login_throttle,retention}.rs`
- `new (untracked → committed):` `crates/sovereign-core/src/ports/{certificates,proxy_state}.rs`
- `new (untracked → committed):` `crates/sovereign-storage-sqlite/migrations/0029_orchestrator.sql`
- `new (untracked → committed):` `crates/sovereign-storage-sqlite/src/jobs.rs`
- `new (untracked → committed):` `crates/sovereign-storage-sqlite/tests/orchestrator.rs`
- `new (untracked → committed):` `crates/sovereign/src/{daemon_jobs.rs,commands_job.rs}`
- `new (untracked → committed):` `crates/sovereign-core/tests/deploy_lease.rs`

The working tree carries **109 modified and 76 untracked** files in total
(`docs/plans/features/README.md` §0). This sub-phase commits only the orchestrator
and the traffic/reconcile files its wiring depends on, in dependency order, so
that the 01.1 test suite has a stable parent commit to diff against.

**Exit criteria.** `git status` shows the orchestrator and traffic files clean;
`cargo test -p sovereign-storage-sqlite --test orchestrator` is green at that
commit.

---

## 3. Phase 01.1 — T7: the engine scenario suite

**Change.** A suite that drives the **real `Engine`** over the **real SQLite
adapter**, deterministically, with no network and no Docker.

**Key design constraint.** `Engine::tick(now: Timestamp)` is public
(`orchestrator.rs:613`). That is what makes the suite deterministic — the tests
advance a clock and call `tick` directly instead of sleeping. Any test that
needs `tokio::time::sleep` to pass is testing the clock, not the engine.

**Files**

- `new:` `crates/sovereign-storage-sqlite/tests/engine_scenarios.rs` — the suite
- `modify:` `crates/sovereign-storage-sqlite/Cargo.toml` — nothing new; the crate
  already depends on both `sovereign-core` and `sqlx`

> **Why this crate, not `sovereign-core/tests/`.** A test in `sovereign-core/tests/`
> would need a dev-dependency on `sovereign-storage-sqlite`, which reverse-depends
> on `sovereign-core`. Cargo permits dev-dependency cycles, but they make
> `cargo test -p sovereign-core` build the entire storage stack. The storage
> crate's `tests/` directory already hosts the integration tests for everything
> that needs a real database, and it already has the in-memory helper
> (`SqliteState::open_in_memory_named`). Putting the suite here is the same
> test, minus a Cargo graph cycle.

**The suite.** One test per failure it prevents. Names are the specification.

| Test | Asserts |
|---|---|
| `a_lease_expires_and_another_worker_takes_over` | after expiry the job is reclaimable and the new owner's `fencing_token` is strictly greater |
| `a_stale_worker_cannot_write_progress` | `save_progress` with the old fence returns `Fenced::Stale`, the stored checkpoint is untouched, and the settlement is refused |
| `a_duplicate_submit_returns_the_same_job` | the same `idempotency_key` yields one row and one settlement, not two |
| `a_cancel_is_honored_at_a_step_boundary` | a running job with `cancel_requested` settles `cancelled`, never `failed`, and the handler is not called again |
| `an_ambiguous_outcome_becomes_inspecting` | an unknown outcome never becomes `succeeded` without an observation; `inspect` is what resolves it |
| `a_storage_error_stalls_the_engine` | N consecutive storage errors flip `EngineStatus::is_stalled` and stop **new** claims while the loop keeps ticking |
| `a_missed_schedule_does_not_produce_a_storm` | a week-long outage yields at most one job per schedule slot policy (`catchup = skip`, and `once` yields exactly one) |
| `two_workers_never_run_one_scope_at_once` | two engines over one database never hold the same `target_scope` concurrently (the `uq_job_live_scope` index, exercised through the engine) |

**Test double.** A `RecordingHandler` implementing `JobHandler` that writes an
ordered `Vec<(kind, attempt, fence)>` into an `Arc<Mutex<…>>`, plus a
`FailingHandler` that can be told to return a specific `JobFailure` class on a
specific attempt. Both live in the test file — they are not production types.

**Also covered** (cheap, and currently untested): `TickReport` counters move
correctly for a claimed / settled / refused / reclaimed job; `Engine::drain`
stops claiming but lets a running job finish.

**Exit criteria.** All eight scenarios green against the in-memory adapter.
`cargo test -p sovereign-storage-sqlite --test engine_scenarios` is added to the
CI test step. The existing 39 tests in `tests/orchestrator.rs` are untouched.

---

## 4. Phase 01.2 — `deploy` becomes a job kind

**Change.** `sovereign deploy` submits a `deploy` job and returns. The engine
runs it. The `deployment` row stays the **domain record**; the `job` row is the
**execution record**.

This is the single largest behaviour change in the plan.

### 01.2.1 — the parameter contract

**Files**

- `modify:` `crates/sovereign-core/src/domain/job.rs` — add `job_kind::DEPLOY`
  params documentation and a typed accessor. The contract, stored under
  `NewJob::PARAMS_KEY` (`domain/job.rs:436`) inside `checkpoint_json`:

```json
{ "app_id": "<uuid>", "image_ref": "<ref>", "strategy": "bluegreen",
  "commit": "<sha|null>", "repo": "<url|null>", "source": "cli|webhook|poll|chatops" }
```

- `modify:` `crates/sovereign-core/src/domain/job.rs` — `MAX_ATTEMPTS` for a
  deploy is **1** at the job level. Retries are a *step* concern: a deploy that
  fails after the blue-green swap has already happened must not be reissued
  (see 01.2.3).

### 01.2.2 — split the deploy use case into steps

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — extract the
  existing linear body of `start_deploy` into a `DeploySteps` value with named
  boundaries. The existing behaviour is unchanged; the seams are new.

Boundaries, and the checkpoint written at each:

| Step | Checkpoint key | Value |
|---|---|---|
| resolve parameters, acquire the deployment lease | `resolved` | `{app_id, image_ref, strategy}` |
| pull/build the image | `built` | `{image_digest}` |
| start the new container / native unit | `started` | `{container_id \| unit_name}` |
| health probe budget elapses | `healthy` | `{host_port}` |
| post-healthy: route add, deploy record `Healthy` | `promoted` | `{deployment_id}` |

**Sub-phases**

- **01.2.2a** — `resolved` → `built`, with the image pull going through the
  existing `RuntimePort`. No behaviour change yet.
- **01.2.2b** — `started` → `healthy`, using `DEFAULT_HEALTH_TIMEOUT`
  (`use_cases/deploy.rs`) as the **startup probe** budget. See doc 07 §2 for the
  startup/readiness/liveness split this depends on.
- **01.2.2c** — `promoted`: the blue-green swap becomes a checkpointed step, not
  a single call. A crash between "new container is healthy" and "routes point at
  it" is now a *known* state, and resumption re-derives routes rather than
  starting a second deploy.
- **01.2.2d** — failure classification:
  - a refused port, a missing image, a malformed `app.yaml` → `permanent`
  - a Docker/registry blip before the swap → `retryable`
  - **a lost connection mid-swap → `ambiguous`**, resolved by `inspect`, never
    by a blind reissue. The swap may have landed.

### 01.2.3 — the handler and its `inspect`

**Files**

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — add `DeployHandler`
  implementing `JobHandler`. `run` advances one checkpoint step and returns.
  `inspect` **must not** be `run` (unlike the four convergent handlers): it
  reads the runtime for the container/unit named in the last checkpoint and
  decides `succeeded` / `needs_operator`. Re-running a deploy is not an
  observation.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — register `job_kind::DEPLOY`
  in `Orchestrator::build` **unconditionally** (not gated on `prober`), and add
  no schedule (deploys are submitted, never periodic).
- `modify:` `crates/sovereign/src/commands_deploy.rs` — submit
  `NewJob { kind: job_kind::DEPLOY, target_scope: Job::app_scope(app.id),
  idempotency_key: "deploy:<app>:<image_ref_or_commit>", params }` and print the
  job id. `--wait` delegates to the existing job-wait path instead of holding a
  foreground task.

**Migration.** None. `job.checkpoint_json` already carries params and progress
(`0029:68-69`).

**Exit criteria.**
- `sovereign deploy <app>` prints a job id in well under a second and the deploy
  completes asynchronously.
- Killing the daemon between `started` and `healthy` and restarting it resumes
  from the checkpoint — it does **not** start a second deploy, and the
  `deployment` table shows one row, not two.
- The 11 `route_reconcile_integration` tests and the 7
  `auto_rollback_integration` tests still pass unchanged (this is the G1
  "behaviour unchanged" clause).

### 01.2.4 — `--wait` parity

**Files**

- `modify:` `crates/sovereign/src/commands_deploy.rs` — `--wait` calls
  `JobPort` wait semantics. Exit code reflects the job's terminal state:
  `succeeded` → 0, `needs_operator` → `AppExit::Partial` (3), anything else → 1.
- `modify:` `crates/sovereign/src/exit.rs` — confirm `Partial = 3` is documented
  correctly (the update path at `commands_update.rs:35` currently claims 2).

---

## 5. Phase 01.3 — job parameters for the other submitters

**Change.** Every later document submits jobs. Each gets its parameter contract
here, once, so the shapes do not drift.

**Files**

- `modify:` `crates/sovereign-core/src/domain/job.rs` — document the contract for
  each new kind as it is added:

| Kind | Added by | Params |
|---|---|---|
| `deploy` | this doc | `app_id, image_ref, strategy, commit, repo, source` |
| `rollback` | 07 | `app_id, target_deployment_id, reason, triggered_by` |
| `build` | 04 | `app_id, repo, commit, dockerfile, build_args_digest` |
| `delivery` | 05 | `batch_limit` |
| `self_update` | 06 | `target_version, channel` |
| `update.check` | 06 | `channel` |
| `git.poll` | 02 | `app_id, source_id` |
| `backup.create` | 10 | `target, set_id` |
| `backup.restore` | 10 | `set_id, epoch` |
| `automation` | 05 | `policy` |

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — each kind registered in the
  document that owns it. A kind that is scheduled but unregistered is a bug: the
  claim still increments `attempt` and settles `permanent`
  (`orchestrator.rs:990-1004`).

**Exit criteria.** `sovereign job list` shows every kind above once its owning
document lands; no kind appears in `schedule` without a registered handler —
add a startup assertion in `Orchestrator::build` that the scheduled kinds are a
subset of `registered_kinds()`.

---

## 6. Phase 01.4 — the deferred-surface flag

**Change.** `sovereign deploy --as-job` becomes the default; a
`--foreground` escape hatch is **not** kept. One execute path only.

**Files**

- `modify:` `crates/sovereign/src/commands_deploy.rs` — remove the inline
  execute path once 01.2 is proven by T6.
- `modify:` `crates/sovereign/src/commands.rs` — `--dry-run` for `deploy` now
  describes "submit a deploy job for <app> at <ref>" and performs no submission.
- `modify:` `crates/sovereign/llms.txt` — the deploy section gains the job
  handoff and the `sovereign job wait` follow-up.

**Exit criteria.** Grep shows no remaining caller of the old inline deploy body
outside the handler. `sovereign deploy --dry-run` submits nothing (asserted).

---

## 7. What this document deliberately does not do

- Health semantics beyond "the startup probe budget is honoured". That is doc 07.
- Automatic rollback. Doc 07.
- Route verification. Doc 09.
- Any change to the four convergent handlers. They are correct and tested.
