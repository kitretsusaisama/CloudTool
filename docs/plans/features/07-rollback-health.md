# 07 — Rollback and health semantics

**Features:** F5 (rollback), F7 (startup / readiness / liveness).
**Test family:** T6 + the existing `auto_rollback_integration` and `rollback_health_path` suites.
**Gate:** G2.
**Depends on:** doc 01 (the job engine).

**Operator decision D6:** rollback becomes a **durable job**, gains **native
coverage**, and becomes **idempotent**.

---

## 1. Current state (verified)

Manual rollback works. Three things about it are wrong, and one thing is absent.

| Thing | State | Evidence |
|---|---|---|
| `start_rollback` | works — RBAC `Action::AppRollback`, app-access check, deploy-lease acquisition, metric `sovereign_app_rollbacks_total{reason=auto\|manual}` | `use_cases/rollback.rs:87-141,125-138` |
| Execution model | **direct call from the CLI**, inline in the process | `commands_rollback.rs:135` |
| Idempotency | **none.** Every run stops and removes the current container, creates a new one, and inserts a **new** rollback-marker `deployment` row | `rollback.rs:314-326` |
| Rollback target | `target_deployment_id` column on `deployment` | `0003_rollback_target.sql:13-15`; set at `rollback.rs:354-357` |
| **V7** `triggered_by` | current row `user:{actor}`; marker row `user:{actor}:rollback`. The auto path passes `actor = "system:auto-rollback"` → **`user:system:auto-rollback:rollback`** — a `user:` prefix on a system action | `rollback.rs:303,321` |
| Automatic rollback | works, **Docker only** — threshold 3, probe interval 30 s, probe timeout 5 s, one rollback per prober lifetime, gives up if the replacement also fails at `threshold × 2` | `auto_rollback.rs:60-70,95-97,121-234,229,257-263` |
| **Native apps have no prober at all** | the prober resolves `container_name(app_id, deployment.id)` and calls `RuntimePort::healthcheck`; native deploy goes through `SystemdNativePort` and is not in this path | `auto_rollback.rs:153`; `ports/runtime.rs:213-226`; `native_runtime.rs:29`; `commands_deploy.rs:112-124` |
| **`DEFAULT_HEALTH_TIMEOUT`** | defined in `deploy.rs` (30 s) and effectively ignored | doc 01 §01.2.2b |
| Startup vs readiness vs liveness | **one concept** — `RuntimePort::healthcheck` answers all three | `ports/runtime.rs` |

### Why "not idempotent" is worse than it sounds

A rollback that runs twice creates a second container and a second marker row.
If the first rollback succeeded but the daemon died before the caller saw it, a
retry produces two containers for one app and two "rolled back" records. There
is no way to tell, from the tables, which one is live.

---

## 2. Phase 07.1 — Health semantics split

Do this **before** rollback becomes a job: an automatic rollback is only as good
as the predicate that triggers it.

**Change.** Three questions, three answers.

| Question | Predicate | Used by |
|---|---|---|
| *did it start?* | **startup probe** — may take up to `DEFAULT_HEALTH_TIMEOUT`; failing it means the deploy failed | the deploy job's `healthy` step (doc 01) |
| *is it serving?* | **readiness** — a bounded probe on every reconcile tick; failing it does not kill the container | the prober's failure counter → auto-rollback |
| *is it up?* | **liveness** — the process/container is running; no HTTP involved | the runtime adapter's own restart policy |

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/health.rs` — three explicit
  predicates: `startup_probe`, `readiness`, `liveness`. Today the file has one.
  Each returns a typed `ProbeOutcome { Passed, Failed { reason }, Skipped { reason } }`
  — `Skipped` exists because "the app declares no health path" is not a failure.
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — split
  `RuntimePort::healthcheck` into:
  - `healthcheck(&self, target, path, timeout)` → **readiness** (the existing
    signature, so existing callers keep working);
  - `describe_service(&self, target) -> ServiceState` — new: running?, started
    at?, restart count, and the health path the unit/container declares.
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — the startup probe
  uses `DEFAULT_HEALTH_TIMEOUT`; the post-deploy `Healthy` transition requires
  *startup passed*, not *readiness passed*.
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — implement
  `describe_service` from the container inspect (`State`, `RestartCount`,
  labels).
- `modify:` `crates/sovereign-systemd/src/native.rs` — implement
  `describe_service` from `systemctl show` (`ActiveState`, `ExecMainStartTimestamp`,
  `NRestarts`). This is the piece that makes a native app probeable at all.
- `modify:` `crates/sovereign/src/native_runtime.rs` — forward it through the
  `SystemdNativePort` shim (`ports/runtime.rs:213-226`).
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `health.probe` uses the new
  readiness predicate; the supervisor's per-app prober uses `describe_service`
  to choose its target kind.

**Exit criteria.** A container that is up but failing readiness is **not** rolled
back (only readiness failure counts, and only at the threshold); a unit that is
`inactive` is reported by `describe_service` without a `healthcheck` being
attempted against a dead port.

---

## 3. Phase 07.2 — Rollback becomes a job

**Change.** `sovereign rollback` submits a `rollback` job. The job row is the
evidence: it carries the target, the reason, and who asked.

**Files**

- `modify:` `crates/sovereign-core/src/domain/job.rs` — `job_kind::ROLLBACK = "rollback"`.
  Params (doc 01 §5): `{ app_id, target_deployment_id, reason, triggered_by }`.
  `max_attempts = 1` for the same reason as a deploy.
- `modify:` `crates/sovereign-core/src/use_cases/rollback.rs` — split
  `start_rollback` into:
  - `plan_rollback(state, req) -> RollbackPlan` — resolves the target, checks
    RBAC and app access, **acquires the deploy lease**, and returns the plan.
    No side effects on the runtime.
  - `execute_rollback(state, plan, ctx) -> Result<()>` — the checkpointed steps,
    taking a `JobContext` so each step can `save_progress`.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `RollbackHandler`:
  - `run`: `planned` → `stopped` → `started` → `healthy` → `recorded`
  - `inspect`: asks the runtime what is actually running for the app and compares
    against the plan's target image. **Not** `run`.
- `modify:` `crates/sovereign/src/commands_rollback.rs` — submit the job;
  `--wait` delegates to job-wait (`commands_rollback.rs:89`'s hard-wired
  `DockerRuntime::connect_from_env()` moves into the daemon composition root,
  which is where the runtime already is).
- `modify:` `crates/sovereign-core/src/use_cases/auto_rollback.rs:472-477` —
  `trigger_auto_rollback` **submits a `rollback` job** instead of calling
  `start_rollback` directly. The prober stops at the decision; the engine does
  the work.

**Why the lease moves into `plan_rollback`.** The deploy lease
(`acquire_deploy_lease`, migration `0024`) is what serializes a deploy against a
rollback for the same app. A job already serializes on `target_scope`
(`uq_job_live_scope`), but that is a *job* invariant; the lease is the *domain*
invariant and guards the CLI path too. Both are kept; the lease is acquired in
the plan step, released on every exit path including a fenced-out abort.

**Exit criteria.** `sovereign rollback <app>` returns a job id; killing the
daemon mid-rollback and restarting resumes from the checkpoint; the
`deployment` table shows **one** marker row for one rollback.

---

## 4. Phase 07.3 — Idempotency

**Change.** Running a rollback twice is harmless, because the second run observes
that it already happened.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/rollback.rs`
  - `plan_rollback` first asks: is the app already running the **target**
    deployment? If yes, return `RollbackPlan::AlreadyDone` and let the handler
    settle `succeeded` with `{"noop": true}`. No container is touched.
  - The marker row is created with a **deterministic idempotency key** — the
    rollback job id — and the insert is `ON CONFLICT DO NOTHING`. Two runs of
    the same job cannot create two markers.
  - The `current → RolledBack` transition is conditional on the current
    deployment still being current. If it is not (something else moved it), the
    plan is refused with a clear `RollbackTargetMoved` error rather than
    rewriting history.
- `modify:` `crates/sovereign/src/commands_rollback.rs` — a second
  `sovereign rollback <app>` with the same target is a **no-op with a message**,
  not a second container.

**Exit criteria.** Two sequential rollbacks to the same target produce one
container and one marker; a rollback whose target equals the running deployment
is a no-op; a concurrent deploy and rollback serialize on the lease and the
loser gets a typed error.

---

## 5. Phase 07.4 — Native coverage

**Change.** A native (systemd) app gets the same prober and the same rollback
story as a container app.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/auto_rollback.rs:121-234` — the
  prober resolves its target through a small `ProbeTarget` enum built from
  `deploy_mode`/`runtime kind` rather than calling `container_name` directly:
  `ProbeTarget::Container { id, port }` | `ProbeTarget::Unit { name, port }`.
- `modify:` `crates/sovereign-core/src/use_cases/rollback.rs:216-252` — the
  runtime calls become a strategy: `stop/remove/create/start_container` for a
  container, `stop/enable/start` for a unit, with the unit file rendered from the
  **target deployment's** recorded image/env rather than the current one.
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — the rollback strategy
  is the existing `SystemdNativePort` surface (`:213-226`); add
  `render_unit_from_deployment` so a rollback does not need the original
  `app.yaml`.
- `modify:` `crates/sovereign-systemd/src/native.rs` — the unit renderer takes the
  deployment's recorded parameters, not the app's current ones. Without this, a
  rollback after an `app.yaml` edit re-renders the *new* config and is not
  actually a rollback.

**Exit criteria.** A native app whose readiness fails three times is rolled back
to the previous unit; the app's `deployment` history shows the auto marker with
`triggered_by = auto`.

---

## 6. Phase 07.5 — **V7**: attribute the action correctly

**Change.** `triggered_by` becomes a closed vocabulary, not a formatted string.

**Files**

- `modify:` `crates/sovereign-core/src/domain/deployment.rs:129-130` — a typed
  `TriggeredBy` with a `Display`:
  `cli:{username}` · `auto:health` · `auto:update` · `chatops:{username}` ·
  `webhook` · `api:{token_label}` · `system:{component}`.
- `modify:` `crates/sovereign-core/src/use_cases/rollback.rs:303,321` — write
  the typed value. The auto path becomes `auto:health`, not
  `user:system:auto-rollback:rollback`.
- `modify:` `crates/sovereign-storage-sqlite/src/deployment.rs` — validate the
  prefix on write; an unknown prefix is a `CHECK`-style error at the adapter, not
  a silent string.
- `modify:` `crates/sovereign/src/commands_deployment.rs` — `deployment history`
  renders the vocabulary with a stable column width.
- `modify:` `crates/sovereign-core/src/use_cases/rollback.rs` — the rollback
  **reason** is recorded on the job's params and copied into the marker row's
  audit payload: `rollback target=<id> reason=<…> by=<…>`.

**Exit criteria.** No deployment row anywhere in the test corpus carries a
`user:system:` prefix; `deployment history` distinguishes an operator rollback
from an automatic one without parsing prose.

---

## 7. What this document deliberately does not do

- Canary or percentage rollout (README §11).
- Rolling (`rolling`/`recreate`) strategies — they stay rejected with a clear
  error.
- A cross-app coordinated rollback. One app, one rollback.
- Rollback of a **database** migration. A forward-only schema plus an app
  rollback can leave the app older than the schema; the doc states that, and
  `doctor` reports the skew rather than pretending it does not exist.
