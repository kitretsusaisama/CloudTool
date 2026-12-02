# Sovereign — feature-wise implementation plan (everything that remains)

> **SUPERSEDED (2026-10-31).** The maintained plan is the per-feature directory
> [`docs/plans/features/`](./features/README.md). This file was written from an
> earlier tree and contains six load-bearing claims that are now false — the
> orchestrator wiring, the job CLI, the dashboard DTO, the inbox/outbox
> migrations, cosign verification, and the backup-prune defect. The corrections
> are recorded with citations in
> [`features/README.md` §4](./features/README.md). Keep this file for its
> history and its still-useful narrative; do not schedule work from it.

Companion to `docs/plans/sovereign-production-master-plan.md` (the *master* plan:
the problem statement, the invariants, the slices, the gates). This document
answers a different question: **for each feature the product still owes, what
exactly is the next piece of work, in which file, with which test, and what
makes it "done"?**

It is organised *feature-wise* (not crate-wise), and inside each feature it is
organised *phase → sub-phase*, with the file-level change list for each
sub-phase. Feature ordering follows the master plan's slice order, because the
slices are a dependency spine, not a preference.

Nothing here is a design aspiration. Every "current state" line is a fact
about the tree as it stands; every "gap" line is something a reader can go and
check.

---

## 0. How to read this document

| Section | What it answers |
|---|---|
| §1 Status board | Where the work stands, per slice |
| §2 Feature index | Which feature lives in which phase |
| §3–§9 Phases | The work itself, sub-phase by sub-phase |
| §10 Ledgers | Migrations, CLI surface, test families, gates |

**Conventions used in the file lists**

- `new:` — a file that does not exist yet
- `modify:` — a file that exists and changes
- `delete:` — a file that goes away
- A `symbol` in backticks after a path is the entry point that changes.

**Ground rules that apply to every sub-phase** (from the master plan §16/§17
and the repo's own conventions — not negotiable per-feature):

1. **Forward-only migrations.** New tables/columns with defaults; no rebuilds.
2. **The state machine is the only writer.** A CLI or API that sets a `state`
   column by hand is a bug, not a shortcut.
3. **Every effect has a durable row first.** No `tokio::spawn` that performs an
   effect without a `job` row behind it (this is what makes "restart survives"
   true rather than aspirational).
4. **Secrets never touch disk in plaintext.** Every new persistence path for a
   secret-bearing value goes through the existing age/`SecretString` layer.
5. **No claim without evidence.** A feature is not "done" until the test
   family named in its exit criteria is green and committed.
6. **One thing per commit.** A phase sub-phase is a reviewable unit.

---

## 1. Status board

| Slice | Feature area | State | Notes |
|---|---|---|---|
| 0-A | Secrets/notify/ssh plaintext | **done** | W1/W2/W3 landed earlier |
| 0-B | Runtime isolation | **done** (W5 core) | Slice 2-A extends it |
| 0-C | AuthZ / tenancy / RBAC | **done** | T1 matrix green |
| 0-D | Supply chain | **done** | T3 cosign green |
| **1-A** | **Orchestrator engine (§8, T7)** | **in progress** | Engine + ports + migration + CLI written; T7 suite and the last wiring remain — see §3 |
| 1-B | Deploy-as-job, health semantics, `.sov` hardening | **not started** | §4 |
| 1-C | Auto-pull: git source, webhook inbox, delivery | **not started** | §5 |
| 2-A | Docker isolation, native unit limits | **not started** | §6.1 |
| 2-B | Traffic completion, cert arbitration | **not started** | §6.2 |
| 2-C | Backup/restore v1 | **not started** | §7 |
| 3-A | Fleet reality (agent jobs) | **not started** | §8.1 |
| 3-B | Automations, outbound delivery | **not started** | §8.2 |
| 3-C | Cloud providers behind CloudPort | **not started** | §8.3 |
| — | Observability, readiness, perf, release | **not started** | §9 |

---

## 2. Feature index

The features named in the product brief, and everything else that is owed,
mapped to the phase that delivers them.

| # | Feature | Phase | Master-plan ref |
|---|---|---|---|
| F1 | **Auto-pull** — a push to a git remote becomes a deploy without a human | §5 (C) | 1-C, §11 |
| F2 | **Webhook** — inbound source-control events, signed, deduped, durable | §5 (C) | 1-C, T8 |
| F3 | **Delivery** — outbound notification delivery with retry, cap, redaction | §8.2 | 3-B, T13 |
| F4 | **Version maintenance** — check / apply / rollback / channel policy | §9.3 | F10, §23 |
| F5 | **Rollback** — deploy rollback (manual + automatic), update rollback, native rollback | §4.4, §9.3 | F10, §10 |
| F6 | **Durable jobs** — every effect is a row; operator can steer it | §3 | §8, T7 |
| F7 | **Health semantics** — startup probe vs readiness vs liveness | §4.2 | §10, W8 |
| F8 | **Artifact hardening** — `.sov` extraction limits | §4.5 | 1-B |
| F9 | **Isolation** — Docker limits, networks, ports; native unit limits | §6.1 | 2-A, T9 |
| F10 | **Traffic completion** — domain verification, cert mode, route timeouts | §6.2 | 2-B, T10 |
| F11 | **Backup/restore** — snapshot set, restore with epoch guard | §7 | 2-C, T11 |
| F12 | **Fleet** — agent claims work, heartbeats, decommission | §8.1 | 3-A, T12 |
| F13 | **Automations** — scheduled policies (promote, prune, notify) | §8.2 | 3-B, T13 |
| F14 | **Cloud providers** — CloudPort, first Hetzner | §8.3 | 3-C |
| F15 | **Observability** — readiness split, metrics set, structured logs | §9.1 | §19 |
| F16 | **Performance** — benchmark harness with committed baselines | §9.2 | §19, T14 |
| F17 | **Release readiness** — soak, drift gates, evidence | §9.4 | T15, §26 |

---

## 3. Phase A — Orchestrator engine completion (Slice 1-A)

**Feature:** F6. **Why first:** every other feature that "does something" in
this product runs as a job. Nothing else can be built on top of an engine that
is still being written.

The engine (`crates/sovereign-core/src/use_cases/orchestrator.rs`), the port
(`crates/sovereign-core/src/ports/jobs.rs`), the storage adapter
(`crates/sovereign-storage-sqlite/src/jobs.rs`) and the migration
(`0029_orchestrator.sql`) are written. What remains is the *proof* and the
last of the wiring.

### A.1 — T7 engine scenario suite

**Change.** A black-box test file that drives the real SQLite adapter and the
real engine, not mocks, over the scenarios the master plan §9.3 names.

**Files**

- `new:` `crates/sovereign-core/tests/orchestrator_engine.rs` — the suite
- `modify:` `crates/sovereign-core/Cargo.toml` — dev-dependency on
  `sovereign-storage-sqlite` (in-memory DB) and `tokio` with `test-util`

**Scenarios (one test each, named for the failure it prevents)**

| Test | Asserts |
|---|---|
| `a_lease_expires_and_another_worker_takes_over` | after the lease expires the job is reclaimable and the new owner has a higher fencing token |
| `a_stale_worker_cannot_write_progress` | `save_checkpoint` with the old fence returns `Fenced::Stale` and the stored checkpoint is untouched |
| `a_duplicate_submit_returns_the_same_job` | the same idempotency key yields one row, not two |
| `a_cancel_is_honored_at_a_step_boundary` | a running job with `cancel_requested` settles as `cancelled`, not `failed` |
| `an_ambiguous_outcome_becomes_inspecting` | an unknown outcome never becomes `succeeded` without observation |
| `a_storage_error_stalls_the_engine` | N consecutive storage errors flip readiness false and stop *new* claims |
| `a_missed_schedule_does_not_produce_a_storm` | a week-long outage produces at most one job per schedule |
| `two_workers_never_run_one_scope_at_once` | per-scope serialization holds under concurrency |

**Exit criteria.** The file compiles, all tests green, and the suite runs
against the in-memory SQLite adapter — no network, no Docker.

### A.2 — Daemon composition-root wiring (final)

**Change.** The engine runs beside the prober and the reconciler under one
cancellation token; the daemon shuts it down cleanly.

**Files**

- `modify:` `crates/sovereign/src/commands_daemon.rs` — `DaemonParts`
  composition root (A3): `build_parts` returns
  `{ app_state, store, jobs, docker_reachable }`; the orchestrator is built
  from `BuiltinEngine`, its schedules installed, and `engine.run(cancel)`
  spawned
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — the four built-in handlers
  (`routes.reconcile`, `certs.renew`, `health.probe`, `retention.prune`) and
  their cadences
- `modify:` `crates/sovereign/src/daemon.rs` — `DaemonState.jobs` so the
  dashboard can read the same rows the engine writes
- `modify:` `crates/sovereign-storage-sqlite/src/retention.rs` — prune terminal
  `job` rows (the table would otherwise grow by the tick)

**Exit criteria.** `sovereign daemon start` logs the engine's registered
kinds; a SIGTERM drains the engine and the per-app probers; the retention
sweep removes terminal job rows older than the cutoff.

### A.3 — Job CLI surface

**Change.** `sovereign job {list,status,wait,cancel,approve,resume,close}`.

**Files**

- `new:` `crates/sovereign/src/commands_job.rs` — the handlers
- `modify:` `crates/sovereign/src/cli.rs` — `Cmd::Job` + `JobCmd`
- `modify:` `crates/sovereign/src/commands.rs` — dispatch arm + the
  `--dry-run` gate entries for the four mutating sub-commands
- `modify:` `crates/sovereign/src/commands_deployment.rs` — `format_timestamp`
  and `human_age` promoted to `pub(crate)` (shared, not copied a fourth time)
- `modify:` `crates/sovereign/llms.txt` — the `sovereign job` section

**Exit criteria.** `sovereign job list --state needs_operator` prints the
parked jobs; `sovereign job wait <id>` exits 0 **only** on `succeeded`;
`--dry-run` intercepts `cancel`/`approve`/`resume`/`close` and lets
`list`/`status`/`wait` through.

### A.4 — Dashboard DTO

**Change.** The dashboard carries the engine's work so the TUI and web UI show
what the daemon *has been asked to do*, not only what it last finished.

**Files**

- `modify:` `crates/sovereign-proto/src/lib.rs` — `JobSummary` +
  `DashboardResponse.jobs` (`#[serde(default)]`, so a pre-engine daemon still
  parses)
- `modify:` `crates/sovereign/src/daemon.rs` — populate `jobs`
- `modify:` `crates/sovereign/openapi.json` — `JobSummary` schema

**Exit criteria.** The dashboard round-trips through JSON; the summary carries
no fencing token, lease owner or checkpoint (a reader must not be able to
steal an attempt).

---

## 4. Phase B — Deploy-as-job, health semantics, artifact hardening (Slice 1-B)

**Features:** F6 (deeper), F5 (deploy rollback), F7, F8.

Today a deploy is: CLI → `deploy::start_deploy` → a background task that holds
a lease in memory. If the daemon dies mid-deploy, the row says `starting` and
nothing resumes it. **Phase B makes the deploy a job**, which is the whole
point of building an engine.

### B.1 — Deploy becomes a job

**Change.** `sovereign deploy` submits a `deploy` job and returns; the engine
runs it. The deployment row is still the domain record; the job row is the
execution record.

**Files**

- `modify:` `crates/sovereign/src/commands_deploy.rs` — submit a
  `NewJob { kind: job_kind::DEPLOY, target_scope: Job::app_scope(app.id),
  idempotency_key: "deploy:<app>:<sha>" }` and print the job id; `--wait`
  becomes `sovereign job wait <id>`
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — the deploy
  steps become a `JobHandler` that writes checkpoints per step
- `new:` `crates/sovereign/src/daemon_jobs.rs` — `DeployHandler` (or a
  dedicated `commands_deploy` → handler module)
- `modify:` `crates/sovereign-core/src/domain/job.rs` — `job_kind::DEPLOY`
  gains its parameter contract (`image_ref`, `strategy`, `app_id`)

**Sub-steps**

- **B.1.1** the handler runs one step and checkpoints (`built`, `started`,
  `healthy`)
- **B.1.2** `blue-green` swap becomes a checkpointed step, not a single call
- **B.1.3** failure classification: a refused port → `permanent`; a Docker
  blip → `retryable`; a lost connection mid-swap → `ambiguous` (never a blind
  reissue — the swap may have landed)
- **B.1.4** `--wait` keeps the old behaviour by delegating to the job wait

**Exit criteria.** The 11 reconciler tests and 7 prober tests (the G1
"[FACT baseline]") still pass unchanged; killing the daemon mid-deploy and
restarting it resumes the deploy from its checkpoint rather than starting a
second one.

### B.2 — Health semantics split

**Change.** Three different questions get three different answers: *is it up*
(liveness), *is it serving* (readiness), *did it start* (startup probe).

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/health.rs` — the three
  predicates (liveness / readiness / startup probe)
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` —
  `DEFAULT_HEALTH_TIMEOUT` (defined here today, 30 s) becomes the startup
  probe's budget instead of being ignored
- `modify:` `crates/sovereign-core/src/use_cases/auto_rollback.rs` —
  `ProberSupervisor::reconcile` covers native deployments too (via a
  `RuntimePort::describe_service` addition)
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — add
  `describe_service`
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — implement it
- `modify:` `crates/sovereign-systemd/src/native.rs` — implement it (the
  native unit's state, port and health path)
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `health.probe` uses the
  new predicate

**Exit criteria.** A native app has a prober (today it has none — the W8 gap);
a container that is up but failing its probe is *not* rolled back, and one
that fails its probe for N consecutive windows is.

### B.3 — Automatic rollback becomes a job

**Change.** The auto-rollback decision is recorded as a `rollback` job with
the deployment it targets, so "why was this app rolled back?" is answerable
from the row.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/auto_rollback.rs` — emit the
  rollback intent instead of calling the rollback use case directly
- `modify:` `crates/sovereign-core/src/use_cases/rollback.rs` — the rollback
  becomes idempotent and re-runnable (a job that runs twice is harmless)

**Exit criteria.** The automatic rollback path produces a `rollback` job row;
running it twice changes nothing the second time.

### B.4 — Rollback surface completeness

**Change.** Rollback becomes reachable from every path, and every rollback
records *why*.

**Files**

- `modify:` `crates/sovereign/src/commands_rollback.rs` — submit a `rollback`
  job; `--list` shows only healthy deployments, `--all` shows every row
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `RollbackHandler`
- `modify:` `crates/sovereign/src/commands_deploy.rs` — a batch deploy that
  partially fails exits `3` (`AppExit::Partial`) and lists which apps rolled
  back

**Exit criteria.** `sovereign rollback <app>` survives a daemon restart
mid-rollback; the deployment history shows the rollback as its own row with a
`triggered_by` of `auto` or `cli`.

### B.5 — `.sov` extraction hardening

**Change.** The archive extractor refuses the shapes a bomb takes.

**Files**

- `modify:` `crates/sovereign-pack/src/archive.rs` — reject hardlinks; cap
  entry count, per-entry size and total size; cap the compression ratio
- `new:` `fuzz/fuzz_targets/sov_extract.rs` — the fuzz target
- `modify:` `crates/sovereign/src/commands_deploy.rs` — the extraction path
  that actually unpacks enforces the caps (the path that was hardened in
  `97ab4f9`)

**Exit criteria.** The fuzz target runs for the soak window without a crash;
a crafted archive with a 1000:1 ratio is rejected with a clear error.

---

## 5. Phase C — Auto-pull: git source, webhook inbox, delivery (Slice 1-C)

**Features:** F1 (auto-pull), F2 (webhook).

This is the feature the brief calls "auto pull": **a push to a git remote
becomes a deploy, with no human in the loop.** Today the pieces exist but do
not compose:

| Piece | State today | Gap |
|---|---|---|
| `crates/sovereign-git` | clone/checkout/ls-remote via the system `git` binary | not wired into the binary at all |
| `crates/sovereign/src/webhook.rs` | HMAC-verified, rate-limited, dispatches by `deploy_mode` | the deploy it starts is a fire-and-forget `tokio::spawn` — a daemon restart loses it |
| `deploy_mode: build` | no executor: records a failed deployment | needs an image-build executor or an explicit "not supported" contract |
| `deploy_mode: pull` | deploys the app's *pinned* `image_ref` | no git source, no dedupe, no "newer commit" rule |

### C.1 — Git source model

**Change.** An app can declare where its code lives, and the daemon can fetch
it safely.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0030_git_source.sql` —
  a `git_source` table: `app_id`, `repo_url`, `ref`, `last_observed_commit`,
  `last_deployed_commit`, `auto_pull`, `created_at`, `updated_at`
- `modify:` `crates/sovereign-storage-sqlite/src/app.rs` — the CRUD for it
- `modify:` `crates/sovereign-core/src/ports/storage.rs` — the port methods
- `modify:` `crates/sovereign-git/src/lib.rs` — `clone`/`checkout`/`ls-remote`
  hardening: bounded clone depth, no credential in argv (env or
  `GIT_ASKPASS`), output size cap, timeout
- `new:` `crates/sovereign/src/commands_source.rs` — `sovereign source
  add|list|sync|remove`

**Exit criteria.** `sovereign source add <app> <repo>` stores the source;
`sovereign source sync <app>` fetches and reports the observed commit without
deploying anything.

### C.2 — Webhook inbox and dedupe

**Change.** Every inbound source-control event lands in an inbox row *first*,
so a duplicate delivery, a replayed signature, or a daemon restart cannot
deploy twice.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0031_webhook_inbox.sql` —
  `webhook_inbox`: `provider`, `delivery_id`, `app_id`, `payload_sha256`,
  `ref`, `commit`, `received_at`, `state`, `job_id`
- `modify:` `crates/sovereign/src/webhook.rs` — write the inbox row before
  dispatching; the dedupe key is `(provider, delivery_id)`, with
  `payload_sha256` as the fallback for providers that do not send one
- `modify:` `crates/sovereign-storage-sqlite/src/app.rs` — inbox storage

**Exit criteria.** The same GitHub delivery id sent twice produces one
deployment; the second is recorded as a duplicate in the inbox.

### C.3 — Auto-pull enqueue

**Change.** The webhook enqueues a *job*, not a deploy.

**Files**

- `modify:` `crates/sovereign/src/webhook.rs` — `dispatch_pull` submits a
  `deploy` job with `idempotency_key = "deploy:<app>:<commit>"` and drops the
  `tokio::spawn`
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — the `deploy` handler
  resolves the git source, checks out the commit, and builds/pulls
- `modify:` `crates/sovereign-core/src/domain/job.rs` — the deploy job's
  parameter contract gains `commit` and `repo`

**Sub-steps**

- **C.3.1** `pull` mode: the image is pinned by **digest**, resolved from the
  registry at deploy time (a tag can be repushed between the webhook and the
  deploy — that is the whole point of the digest)
- **C.3.2** an out-of-order event is skipped: the inbox row's commit is older
  than `last_deployed_commit`, so nothing is deployed (the master plan §9.3
  "duplicate/out-of-order webhook" row)
- **C.3.3** a force-push re-deploys (explicit opt-in, recorded in the job's
  params)
- **C.3.4** `build` mode: either an image-build executor lands, or the mode is
  retired with an explicit, documented "not supported" contract — the current
  behaviour (silently recording a failed deployment) is the worst of the three

**Exit criteria.** A GitHub push to a configured branch produces exactly one
`deploy` job; the job is durable; a duplicate delivery produces none; an
older commit produces none.

### C.4 — Poll-based auto-pull

**Change.** For remotes with no webhook (self-hosted Git, a bare repo over
SSH), the daemon polls.

**Files**

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — a `git.poll` kind, scheduled
  by the same schedule machinery (`schedule:<id>:<slot>` idempotency)
- `modify:` `crates/sovereign-git/src/lib.rs` — `ls-remote` with a timeout and
  a bounded response

**Exit criteria.** With a poll schedule installed, a new commit in the remote
produces one deploy job per commit, and a down remote produces a `retryable`
failure rather than a hot loop.

### C.5 — Webhook route group and auth

**Change.** The webhook handler gets its own route group with the tiering the
master plan §13.2 describes.

**Files**

- `modify:` `crates/sovereign/src/daemon.rs` — the route group
- `modify:` `crates/sovereign/openapi.json` — the routes

**Exit criteria.** The OpenAPI drift test (routes enumerated from the router)
stays green; the webhook's signature check is unchanged (HMAC, constant-time).

### C.6 — T8 integration tests

**Files**

- `new:` `crates/sovereign/tests/webhook_delivery.rs` (or a
  `sovereign-core/tests/` equivalent) — wiremock GitHub/Gitea payloads

**Cases.** duplicate delivery id; force-push; deleted ref; monorepo subpath;
out-of-order commit; replayed signature with a new delivery id.

---

## 6. Phase D — Isolation and traffic (Slices 2-A, 2-B)

### 6.1 — Docker and native isolation (2-A)

**Feature:** F9. **Test family:** T9.

**Files**

- `modify:` `crates/sovereign-core/src/domain/app.rs` — `app.yaml` config
  additions: `resources.{cpu,memory}`, `network`, `ports`, `userns`
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — `HostConfig`
  limits, network selection, `userns_mode`, port allowlist
- `modify:` `crates/sovereign-systemd/src/native.rs` — native unit resource
  directives (`MemoryMax=`, `CPUQuota=`)
- `new:` `crates/sovereign-core/src/domain/app_config.rs` (or a module inside
  `app.rs`) — the typed config, so both adapters read the same shape

**Exit criteria.** On a real Docker host: limits are enforced, two apps on
different networks cannot reach each other, and a port outside the allowlist
cannot be published.

### 6.2 — Traffic completion (2-B)

**Feature:** F10. **Test family:** T10.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/reconcile.rs` — the domain
  verification gate (the route is not "applied" until the proxy *serves* it)
- `modify:` `crates/sovereign-core/src/domain/certificate.rs` — cert-mode
  arbitration (http-01 vs dns-01 vs internal CA)
- `modify:` `crates/sovereign-core/src/ports/proxy.rs` — `route_timeout_secs`
  and `limit_req` fields
- `modify:` `crates/sovereign-proxy-caddy/src/lib.rs` — render the new fields
- `modify:` `crates/sovereign-proxy-nginx/src/lib.rs` and
  `crates/sovereign-proxy-nginx/src/render.rs` — same
- `new:` `crates/sovereign-core/tests/traffic_matrix.rs` — the conformance
  suite both engines run against one table-driven spec

**Exit criteria.** The 11 existing reconciler tests still pass (the G1
baseline); the traffic matrix covers cert swap, unknown host, reserved ports.

---

## 7. Phase E — Backup and restore v1 (Slice 2-C)

**Feature:** F11. **Test family:** T11.

**Files**

- `modify:` `crates/sovereign-core/src/domain/backup.rs` — a *backup set*:
  several artefacts (SQLite snapshot, `.sov`, config) under one id
- `modify:` `crates/sovereign-core/src/use_cases/backup.rs` — compose the set
- `new:` `crates/sovereign-core/src/use_cases/restore.rs` — the restore job
  with an **epoch guard**: a restore from a snapshot older than the current
  data epoch is refused, because restoring stale state over fresh state is
  how a fleet loses data
- `modify:` `crates/sovereign-storage-sqlite/src/backup.rs` — the set's
  storage
- `modify:` `crates/sovereign/src/commands_backup.rs` — `restore` submits the
  job; the runbook in `README.md` is updated (docs edits are allowed here)

**Exit criteria.** The drill in the master plan §26.3: a clean-host restore
from an encrypted backup, with the key unwrapped separately, ends in
`doctor` reporting healthy.

---

## 8. Phase F — Fleet, automations, delivery, cloud (Slices 3-A, 3-B, 3-C)

### 8.1 — Fleet reality (3-A)

**Feature:** F12. **Test family:** T12.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0034_fleet.sql` — server
  credential kinds, job claims scoped `server:<id>`
- `modify:` `crates/sovereign/src/daemon.rs` — `POST /agent/jobs/claim`, the
  §8.2 claim transaction scoped to a server
- `modify:` `crates/sovereign/src/commands_agent.rs` — the agent's poll loop
- `modify:` `crates/sovereign-core/src/use_cases/server.rs` — heartbeat
  sweeper, decommission drain
- `modify:` `crates/sovereign-core/src/domain/server.rs` — the version
  handshake (a mixed-major fleet refuses to work together)

**Exit criteria.** Two real hosts: an agent partitioned mid-job reports
`ambiguous`, not a reissued effect; a decommissioned server drains its jobs
before it goes.

### 8.2 — Automations and outbound delivery (3-B)

**Features:** F3 (delivery), F13 (automations). **Test family:** T13.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0035_outbox.sql` — the
  outbox: `event`, `channel`, `payload`, `attempts`, `next_attempt_at`,
  `state`, `error`
- `modify:` `crates/sovereign-notify/src/notifier.rs` — delivery moves from
  fire-and-forget to the outbox: enqueue, then a `delivery` job drains it
- `modify:` `crates/sovereign-notify/src/channels.rs` — every channel reports
  a classified outcome (`sent`, `retryable`, `permanent`), and payloads pass
  through a redaction layer before they are stored
- `modify:` `crates/sovereign-storage-sqlite/src/notifier.rs` — the outbox
  storage and the queue-growth cap
- `modify:` `crates/sovereign-core/src/use_cases/` — automation policies
  (promote a deployment, prune old ones, notify on a schedule)
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `delivery` and
  `automation` kinds

**Exit criteria.** A provider outage grows the queue to the cap and no
further; the queue drains with backoff when the provider returns; a
secret-bearing payload never lands in the outbox in plaintext; a replayed
event is delivered exactly once (the confirm-replay test).

### 8.3 — Cloud providers (3-C)

**Feature:** F14.

**Files**

- `modify:` `crates/sovereign-core/src/ports/cloud.rs` — `CloudPort` is the
  *only* way the binary touches a provider
- `new:` `crates/sovereign-hetzner/` — the first implementation
- `modify:` `crates/sovereign-cloud/src/lib.rs` — the existing surface becomes
  one implementation of the port
- `new:` `crates/sovereign-core/src/domain/cloud_credential.rs` — credentials
  are refs, never values

**Exit criteria.** Creating an instance through the port, then destroying it,
works against the real provider; the provider-side name/tag lookup happens
*before* a create (the master plan §9.3 "remote API success, response lost"
row: ambiguous ⇒ inspect, never blind reissue).

---

## 9. Phase G — Observability, performance, version maintenance, release (cross-cutting)

### 9.1 — Readiness and the metric set

**Feature:** F15. (§19.1/§19.2 of the master plan; the G2 gate.)

**Files**

- `new:` `crates/sovereign/src/readyz.rs` — the readiness probe: SQLite write
  probe + engine workers alive + proxy reachable-if-configured + disk
  headroom
- `modify:` `crates/sovereign/src/daemon.rs` — `/readyz` route, distinct from
  `/health`
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — the engine's heartbeat
  feeds the readiness signal (`EngineStatus::is_stalled` already exists)
- `modify:` `crates/sovereign-observability/` — the metric names from §19.2:
  `sovereign_job_queued`, `job_runtime_seconds`, `job_retries_total{class}`,
  `lease_reclaims_total`, `sqlite_busy_retries_total`,
  `db_write_tx_seconds`, `route_generation_gap`, `cert_days_to_expiry{host}`,
  `probe_failures_total`, `notify_delivery_attempts_total{outcome}`
- `modify:` `crates/sovereign/src/scripts/sovereign.service` — `WatchdogSec=`
  and `sd_notify(WATCHDOG=1)` from the engine heartbeat

**Exit criteria.** A disk-full simulation flips `/readyz` false while
`/health` stays true (liveness is not readiness); the label set is closed —
no app id, user id or job id ever appears in a label.

### 9.2 — Benchmark harness with committed baselines

**Feature:** F16. (§19.4, T14.)

**Files**

- `new:` `crates/sovereign-core/benches/orchestrator.rs` — criterion harness
  for the claim transaction and the engine tick
- `new:` `benchmarks/baselines/` — the committed baselines and the run log
  format
- `modify:` `crates/sovereign-core/Cargo.toml` — the `[[bench]]` target

**Exit criteria.** A regression over 2× fails CI unless a decision record
exists next to the baseline. No number is claimed without a run log.

### 9.3 — Version maintenance (self-update)

**Feature:** F4. This is the "version maintenance" feature: keeping the
installed binary correct, safe to update, and reversible.

**Current state (fact).** `crates/sovereign-update/` implements the port
(`http_update.rs` fetches the manifest and the tarball; `verify.rs` performs
cosign blob verification, keyless-identity-pinned by default);
`crates/sovereign/src/commands_update.rs` implements `check`, `apply`,
`rollback`, `history` against the `update_history` table (migration
`0004_update_history.sql`).

**Gaps.**

| Gap | Consequence |
|---|---|
| The update is a foreground CLI call | a daemon that is mid-update has no record; the process dies with the swap half-done |
| No channel policy | `stable`/`beta`/`nightly` are parsed but nothing enforces which channel a host is allowed to follow |
| No scheduled check | a fleet drifts; every host is checked by hand |
| `rollback` restores the previous binary, but the *reason* is not recorded | a host that rolled back looks identical to one that never updated |
| No fleet-wide version view | the operator cannot see which hosts are behind |

**Sub-phases**

- **G.3.1 — the update becomes a job.**
  - `modify:` `crates/sovereign/src/commands_update.rs` — `apply` submits a
    `self_update` job
  - `modify:` `crates/sovereign/src/daemon_jobs.rs` — the handler: fetch,
    verify, atomic swap, record; each step checkpointed so a crash mid-swap
    is *known* to be mid-swap rather than silently half-applied
  - `modify:` `crates/sovereign-core/src/domain/job.rs` — `job_kind::SELF_UPDATE`
- **G.3.2 — channel policy and pinning.**
  - `modify:` `crates/sovereign-core/src/ports/update.rs` — the channel a host
    is allowed to follow, persisted
  - `new:` `crates/sovereign-storage-sqlite/migrations/0036_update_policy.sql`
  - `modify:` `crates/sovereign/src/commands_update.rs` — `update policy
    set/show`, `update pin <version>`
- **G.3.3 — scheduled checks.**
  - `modify:` `crates/sovereign/src/daemon_jobs.rs` — a `update.check` kind on
    a schedule; the check *notifies*, it never applies
  - an apply policy (`never` / `on-request` / `auto`) decides whether the
    check escalates
- **G.3.4 — rollback evidence.**
  - `modify:` `crates/sovereign-core/src/use_cases/update.rs` — the rollback
    record carries the version it rolled back *from* and the reason
  - `modify:` `crates/sovereign-storage-sqlite/src/retention.rs` — the
    `update_history` retention already exists; keep it
- **G.3.5 — fleet version view.**
  - `modify:` `crates/sovereign/src/daemon.rs` — the dashboard gains a
    per-server version column (with the mixed-major handshake from §8.1)
  - `modify:` `crates/sovereign/src/commands_server.rs` — `sovereign server
    versions`

**Exit criteria.** `sovereign update apply` survives a daemon restart mid-swap
(the job resumes and reports honestly); a rollback records why; a fleet view
shows which hosts are behind and on which channel.

### 9.4 — Soak and release readiness

**Feature:** F17. (T15, §26.)

**Files**

- `new:` `docs/evidence/soak-<date>.md` — the soak report (RSS growth, table
  growth with retention on, lease churn)
- `new:` `docs/evidence/` — the artifacts §26 demands for each claim
- `modify:` `docs/operations-runbook.md` — the runbook gains the job-operator
  procedures (`sovereign job list --state needs_operator`, cancel, approve)

**Exit criteria.** A 72-hour daemon run with scheduled jobs on a reference
box shows no unbounded RSS and no unbounded table growth; every claim in the
README's "production-ready" section points at an artifact in
`docs/evidence/`.

---

## 10. Ledgers

### 10.1 — Migration ledger

Migrations are forward-only, additive, and numbered in order.

| Number | Name | Phase |
|---|---|---|
| `0029_orchestrator.sql` | `job`, `schedule` tables | A (done) |
| `0030_git_source.sql` | `git_source` | C.1 |
| `0031_webhook_inbox.sql` | `webhook_inbox` | C.2 |
| `0032_*` | reserved for B's deploy-job parameters if a column is needed | B |
| `0033_*` | reserved for 2-A/2-B config columns | D |
| `0034_fleet.sql` | server credentials, fleet job claims | 8.1 |
| `0035_outbox.sql` | delivery outbox | 8.2 |
| `0036_update_policy.sql` | update channel policy / pins | 9.3 |

### 10.2 — CLI surface ledger

Every command below must exist, be documented in `crates/sovereign/llms.txt`,
and appear in the `--dry-run` gate (`dry_run_plan` in
`crates/sovereign/src/commands.rs`) if it mutates anything.

| Command | Phase | Mutating |
|---|---|---|
| `sovereign job list\|status\|wait` | A.3 | no |
| `sovereign job cancel\|approve\|resume\|close` | A.3 | yes |
| `sovereign source add\|list\|sync\|remove` | C.1 | yes (`sync` is read-only) |
| `sovereign update policy set\|show`, `update pin` | 9.3 | yes |
| `sovereign update apply\|rollback` | 9.3 | yes (already today) |
| `sovereign server versions` | 9.3 | no |

### 10.3 — Test families

| Family | Subject | Phase |
|---|---|---|
| T7 | orchestrator: fencing, leases, dedupe, cancel, stall, schedules | A.1 |
| T6 | deploy-as-job, health semantics | B |
| T8 | webhook dedupe, git integration | C.6 |
| T9 | runtime isolation e2e (real Docker) | 6.1 |
| T10 | traffic matrix (both proxy engines) | 6.2 |
| T11 | backup/restore drills | 7 |
| T12 | fleet partial failure | 8.1 |
| T13 | chatops/notify durability | 8.2 |
| T14 | benchmarks and regressions | 9.2 |
| T15 | soak and long-run | 9.4 |

### 10.4 — Gates

| Gate | Requires | Phase |
|---|---|---|
| **G1** | T7 green incl. fencing/stale-worker; deploy path e2e behaviour unchanged (11 reconciler + 7 prober tests still pass); webhook dedupe test | A + C.6 |
| **G2** | T6/T9/T10/T11 green; readiness endpoint reflects worker/storage/disk; benchmark harness with committed baselines | B, D, 7, 9.1, 9.2 |
| **G3** | T12/T13/T15; fleet demo on two real hosts | 8.1, 8.2, 9.4 |

### 10.5 — Invariants every sub-phase must preserve

- **I1** no effect without a durable row
- **I2** applied route generation ≤ verified serving generation
- **I3** at most one running job per `target_scope`
- **I4** an unknown outcome is only ever resolved by observation
- **I5** a fenced write that loses the fence writes nothing
- **I6** secrets never touch disk in plaintext
- **I7** every migration is forward-only and additive
- **I8** the append-only audit log is never pruned by a retention sweep

---

## 11. Sequenced backlog (the order to actually work in)

Each line is the next sub-phase, with its gate impact.

1. **A.1** T7 suite — *unblocks G1*
2. **A.2 / A.3 / A.4** daemon + CLI + DTO — *completes 1-A*
3. **B.1** deploy-as-job — *the biggest behaviour change in the product*
4. **C.1 / C.2** git source + webhook inbox — *the substrate for auto-pull*
5. **C.3** auto-pull enqueue — *the feature the brief names*
6. **B.2 / B.3 / B.4** health + rollback semantics
7. **B.5** `.sov` hardening
8. **6.1 / 6.2** isolation + traffic
9. **7** backup/restore
10. **8.1** fleet
11. **8.2** delivery + automations
12. **9.1 / 9.2** readiness + benchmarks
13. **9.3** version maintenance
14. **9.4 / 8.3** soak + cloud

**P2/DEFER** (master plan §25, intentionally not file-mapped here): in-process
ACME, reproducible builds, canary/rolling deploys, OPA/ML, export/import,
incident/compliance suites, per-tenant SaaS posture.

---

## 12. Open questions for the operator

These are decisions the plan cannot make on the operator's behalf; each one
blocks a specific sub-phase.

1. **Auto-pull trigger** — webhook only, poll only, or both? (C.3/C.4. Both is
   the default in this plan; a webhook is lower-latency and a poll is the
   fallback when the provider cannot reach the host.)
2. **Build executor** — does "auto pull" include building an image on the
   host, or is CI always the builder? (C.3.4. This plan assumes CI builds and
   the host pulls a digest-pinned image; a local build executor is a separate
   feature.)
3. **Update channel policy** — is a fleet allowed to follow `nightly`, or only
   `stable`? (9.3.2.)
4. **Auto-apply** — should the daemon apply a verified update on its own, or
   only report it? (9.3.3. The plan defaults to report-only, because an
   unattended binary swap on a control plane is a large blast radius.)
5. **Backup retention and offsite** — where do backup sets go, and how long
   are they kept? (7.)
6. **Fleet scope** — is the agent protocol SSH-free only, or does the control
   plane keep its SSH path as a fallback? (8.1. The master plan's F2 prefers
   polling.)
