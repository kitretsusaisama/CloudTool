# Sovereign — feature-wise implementation plan (file phase → sub-phase)

This directory is the **file-level** implementation plan. One document per
feature area. Each document states, for the feature it owns:

1. **Current state** — facts verified against the tree, cited `path:line`.
2. **Phases** — ordered, each with the exact files that change.
3. **Sub-phases** — the reviewable commit units inside a phase.
4. **Exit criteria** — the test family that must be green before the phase is
   called done.

`docs/plans/sovereign-production-master-plan.md` remains the *why* (problem
statement, invariants, staged gates). `docs/plans/sovereign-feature-implementation-plan.md`
is the earlier single-file draft; it is **superseded by this directory** and its
factual corrections are listed in §4 below.

---

## 0. Baseline this plan is written against

| Fact | Value |
|---|---|
| Branch / HEAD | `main` @ `e0d896e` |
| Tracked files modified but uncommitted | **109** |
| Untracked files | **76** |
| Net tracked diff | `+12,523 / −742` across 109 files |
| Highest migration | `0029_orchestrator.sql` |
| Registered job kinds | `routes.reconcile`, `certs.renew`, `retention.prune`, `health.probe` |
| Job kinds declared but unregistered | `deploy` |

**A large part of the orchestrator is in the untracked set.** `crates/sovereign-core/src/use_cases/orchestrator.rs`,
`crates/sovereign-core/src/ports/jobs.rs`, `crates/sovereign-core/src/domain/job.rs`,
`crates/sovereign-core/src/use_cases/reconcile.rs`, `crates/sovereign-core/src/use_cases/retention.rs`,
`crates/sovereign-core/src/domain/certificate.rs` and `crates/sovereign-storage-sqlite/migrations/0029_orchestrator.sql`
are all untracked. Phase 01.0 exists solely to commit that work before anything
is built on top of it — every later phase assumes these files are in history.

---

## 1. How to read a feature document

**File-list conventions**

| Marker | Meaning |
|---|---|
| `new:` | the file does not exist yet |
| `modify:` | the file exists and changes |
| `delete:` | the file goes away |
| a `symbol` after the path | the entry point that changes |

**Ground rules that apply to every sub-phase** (these are the repo's own
conventions, not per-feature choices):

1. **Forward-only migrations.** New tables/columns with defaults; no rebuilds.
   The 0008/0015 `DROP`/recreate hazard must not be repeated.
2. **The state machine is the only writer.** A CLI or HTTP handler that sets a
   `state` column by hand is a bug.
3. **Every effect has a durable row first.** No `tokio::spawn` that performs an
   effect without a `job` row or an `event_outbox` row behind it.
4. **Secrets never touch disk in plaintext.** Every new persistence path for a
   secret-bearing value goes through the age/`SecretString` layer. Two live
   violations of this rule are tracked in this plan (§4, V1 and V2).
5. **No claim without evidence.** A feature is not done until its test family is
   green, in CI, and committed.
6. **One sub-phase per commit.**

---

## 2. Operator decisions (recorded 2026-10-31)

These were open questions in the previous plan. They are now decided, and every
document below is written to the decision.

| # | Question | Decision | Consequence |
|---|---|---|---|
| D1 | Auto-pull trigger | **Webhook + poll, both** | `event_inbox` is shared; poll is the fallback for remotes that cannot reach us |
| D2 | Auto-pull build model | **Both, per-app** (`pull` = digest-pinned registry pull, `build` = on-host build) | Requires a real build executor (doc 04) *and* digest resolution (doc 02) |
| D3 | Build sandbox backend | **Engine-agnostic** — Docker, rootless Podman, or another OCI builder; never hard-wired to Docker | A `BuildPort` with a detected backend (doc 04), not a Docker-only adapter |
| D4 | Delivery scope | **All four**: every channel through the outbox, real event→notify triggers, encrypted channel secrets, retryable/permanent classification | Doc 05 is a full rewrite of the delivery path, not a patch |
| D5 | Version policy | **`stable` + `rc` + `nightly`, manual apply, report-only escalation** | The daemon never swaps its own binary unattended (doc 06) |
| D6 | Rollback shape | **Durable job + native coverage + idempotent** | Rollback becomes a job kind; the prober gains a native path (doc 07) |
| D7 | Remaining scope | **Isolation, traffic + cert arbitration, backup/restore with epoch guard, fleet + cloud** | Docs 08–12 |
| D8 | Developer pain to fix | **All four**: opaque deploy failures, slow feedback loop, contributor build/test, API/CLI inconsistency | Docs 14, 19.4, 20.1 |
| D9 | New features | **All four**: preview environments, app logs & exec, MCP server, DR export/import | Docs 15–18 |
| D10 | Foundation hardening | **All four**: crash-injection tests, upgrade safety, backpressure & limits, typed error taxonomy | Doc 19; typed errors (19.4) land first |
| D11 | Performance | **All four**: deploy latency, daemon footprint, reconcile scale, DB growth & query speed | Doc 20 |

D8–D11 were recorded after a second review of developer pain; they extend the
plan beyond the original twelve features without changing D1–D7.

---

## 3. Status board

State vocabulary: **shipped** (works, tested) · **partial** (works, named gap) ·
**scaffold** (types/table exist, no working path) · **absent**.

| Doc | Feature | State today | Blocking gate |
|---|---|---|---|
| 01 | Durable jobs (engine + deploy-as-job) | **partial** — engine complete and wired, zero engine-driven tests, `deploy` has no handler | G1 |
| 02 | Auto-pull (git source, poll) | **absent** — `sovereign-git` is not a dependency of the binary | G1 |
| 03 | Webhook inbox + dedupe | **scaffold** — `event_inbox` table exists, no writer; dispatch is `tokio::spawn` | G1 |
| 04 | Build executor (engine-agnostic sandbox) | **absent** — `deploy_mode: build` records a *failed* deployment | G2 |
| 05 | Outbound delivery | **scaffold** — 10 channel adapters; only call site is `notify channel test` | G3 |
| 06 | Version maintenance | **partial** — `update check/apply/rollback/history` work; no channel policy, no schedule, no evidence | G2 |
| 07 | Rollback + health semantics | **partial** — manual rollback works, is not idempotent, Docker-only auto-rollback | G2 |
| 08 | Isolation | **absent** — `HostConfig` sets only `port_bindings` | G2 |
| 09 | Traffic completion + cert arbitration | **partial** — reconciler works, nginx can never verify, no domain gate | G2 |
| 10 | Backup / restore v1 | **partial** — backup/restore/verify exist; no set, no drill, no epoch guard | G2 |
| 11 | Fleet | **partial** — atomic enrollment credential rotation, protocol-aware heartbeat/command gate and hardened local agent credential storage; remote execution remains disabled pending RuntimePort and recovery integration | G3 |
| 12 | Cloud providers | **partial** — vault credentials, honest capabilities, and job-backed Hetzner provisioning are implemented; Rust/live-provider qualification remains open | G3 |
| 13 | Observability, perf, release | **partial** — metrics exist, no `/readyz`, no watchdog, no baselines | G2/G3 |
| 14 | Developer experience | **partial** — steps, error classes and checkpoints exist; the deployment row keeps a one-line string, has no `job_id`, and neither `explain` nor `dev` exists | G4 |
| 15 | Preview environments | **absent** — no `app.kind`, no preview row, no `preview.*` job family, no PR trigger | G4 |
| 16 | App logs & exec | **partial** — `logs` imports `DockerRuntime` directly and cannot see native apps; `exec` is absent | G4 |
| 17 | MCP server | **absent** — no MCP crate, no tool surface; token scopes are dropped below the API layer (V13) | G4 |
| 18 | DR export/import | **absent** — backup is single-host; no bundle format, no epoch refusal or safety backup on import | G4 |
| 19 | Robustness (crash, upgrade, limits, errors) | **partial** — leases and checkpoints exist; no fault injection, no pre-migrate snapshot, no admission caps, one flat `AppError` behind 26 hand-rolled bodies | G5 |
| 20 | Performance & scale | **partial** — source increment is present; runtime benchmarks, SQLite concurrency, Docker warm-deploy and 72-hour soak remain open | G5 |
| 21 | High availability (rqlite) | **partial** — P21.01–P21.07 source increments exist; full StoragePort/JobPort parity, target-side fencing and live three-host qualification remain open | G6 |
| 22 | Air-gapped installation | **partial** — signed offline kit, bundled Caddy, Debian package, optional OCI archives and network policy implemented; disconnected-VM and runtime egress proof remain open | G7 |

---

## 4. Corrections to the superseded plan (verified)

`docs/plans/sovereign-feature-implementation-plan.md` was written from an
earlier tree. Six of its load-bearing claims are now false. They are corrected
here so no lane of work is spent building something that exists.

| # | Prior claim | Verified reality | Effect |
|---|---|---|---|
| C1 | "The last of the wiring remain" (A.2) | `engine.run(cancel)` **is** spawned — `crates/sovereign/src/commands_daemon.rs:341-345`; schedules installed at `:328` | Delete A.2. Only the **test suite** is missing |
| C2 | `sovereign job` CLI is `new:` (A.3) | `crates/sovereign/src/commands_job.rs` exists with all seven sub-commands, wired at `cli.rs:475` and `commands.rs:363`, `--dry-run` gate at `commands.rs:113-123` | Delete A.3 |
| C3 | Add `JobSummary` to the dashboard DTO (A.4) | `sovereign-proto/src/lib.rs:165`, populated at `daemon.rs:1004`, in `openapi.json:657` | Delete A.4 |
| C4 | Create `0031_webhook_inbox.sql` (C.2) and `0035_outbox.sql` (8.2) | **Both tables already exist**: `event_inbox` and `event_outbox` in `0029_orchestrator.sql:171-209`. They simply have no writers | No new migration for either. Only the writers |
| C5 | Self-update trusts a manifest with no cosign (master plan §1.3) | Cosign **is** wired into the apply path — `http_update.rs:49,62,166-173,212`, fail-closed `verify.rs:216-248` | Downgrade from "critical" to "harden": see doc 06 |
| C6 | Backup prune is broken on the append-only trigger (master plan §1.4) | Fixed. Prune issues `DELETE FROM backup` only and appends a `BACKUP_PRUNE` audit event — `sovereign-storage-sqlite/src/backup.rs:171,181-193`, regression test at `lib.rs:1786-1789` | Removed from scope |

### 4.1 Live defects found during this audit

These are not features. They are defects that will silently defeat the feature
built on top of them, so each is scheduled inside the document that owns the
area.

| # | Defect | Where | Owner |
|---|---|---|---|
| **V1** | Notifier channel credentials (`bot_token`, `routing_key`, `api_key`, `auth_token`, `smtp_url`) stored **in cleartext** in `notifier_channel.config_json` | `ports/notifier.rs:163-172`, `storage-sqlite/src/notifier.rs:23-34` | 05 |
| **V2** | Fleet join tokens stored **in cleartext** in `join_token.token`, and the live agent header authenticates with a public-key **fingerprint** — a value that is not a secret | `storage-sqlite/src/ssh_key.rs:90-104`; `daemon.rs:407-453`; `ports/storage.rs:568-571` | 11 |
| **V3** | nginx `inspect()` returns `upstream: None` while `desired_set` always carries `Some(port)` — **an nginx route can never compare equal**, so the reconciler never credits it | `proxy-nginx/src/lib.rs:292-311` vs `reconcile.rs:175-195` | 09 |
| **V4** | Update target triple is `{arch}-{os}-{env}` → `x86_64-linux-gnu`; release manifests use `x86_64-unknown-linux-musl` — `update apply` cannot find its artifact | `commands_update.rs:372-386` vs `ports/update.rs:117` | 06 |
| **V5** | `update check` treats an unreachable manifest as "no update available" and exits **0** | `commands_update.rs:44-52` | 06 |
| **V6** | `update history` filters `WHERE rolled_back_at IS NULL` — in the storage layer — so a rolled-back update vanishes from history entirely | `storage-sqlite/src/lib.rs:928` | 06 |
| **V7** | Auto-rollback records `triggered_by = "user:system:auto-rollback:rollback"` — a `user:` prefix on a system action | `rollback.rs:321` | 07 |
| **V8** | `sovereign-git` mutates the process-global `GIT_SSH_COMMAND` env var; two concurrent clones race | `sovereign-git/src/lib.rs:81,132` | 02 |
| **V9** | `ContainerSpec::mounts` is defined and never consumed by the Docker adapter — a declared mount silently does nothing | `ports/runtime.rs:60-63` vs `runtime-docker/src/lib.rs:338-344` | 08 |
| **V10** | The daemon's `notification_tx` is never wired to the chatops poller; `run_poller` builds its own broadcast channel whose sender is dropped | `commands_chatops.rs:228` | 05 |
| **V11** | `MockUpdate::fetch` performs **no verification at all** | `mock_update.rs:57-81` | 06 |
| **V12** | README claims "Not started: OIDC/SSO" — OIDC is implemented (`daemon_oidc.rs`) | `README.md:130` | 13 |
| **V13** | Token scopes are dropped at the use-case boundary: `to_actor_string` emits only `actor:<id>:<role>` and `from_str_loose` rebuilds with an **empty** scope set, so use-case-level `rbac::check` sees the role, not the token's scopes. Additive scopes fail closed; restrictive scopes on a broad role are not enforced at that boundary | `rbac.rs:216-220,232-239`; `use_cases/deploy.rs:83-84`; `use_cases/secret.rs:34-36` | 17 (M1 rule) |

---

## 5. Migration ledger

Forward-only, additive, numbered in order. `0029` is the current head.
`event_inbox`, `event_outbox`, `job` and `schedule` already exist in `0029` —
they are not re-created.

| Number | File | Adds | Doc |
|---|---|---|---|
| `0030` | `git_source.sql` | `git_source`: per-app repo/ref/observed-commit/deployed-commit | 02 |
| `0031` | `build_record.sql` | `build_record`: image-build attempts, digest, log ref | 04 |
| `0032` | `notifier_secret.sql` | `notifier_channel.config_secret_ref`; `outbox_subscription(topic, channel_id)` | 05 |
| `0033` | `update_policy.sql` | `host_update_policy`: channel, pin, apply policy; `update_history.rolled_back_from`/`reason` | 06 |
| `0034` | `fleet_credential.sql` | `server_credential` (hashed enroll/agent secrets); `agent_command` (the command ledger); `job.target_server`; `server.protocol_version` | 11 |
| `0035` | `backup_set.sql` | `backup_set`, `backup_artifact`, `data_epoch` singleton | 10 |
| `0036` | `domain_verification.sql` | `domain.verified_at`, `domain.verification_token`; route timeout/limit columns | 09 |
| `0037` | `app_runtime_config.sql` | `app_runtime_config`: resources, network, ports, userns | 08 |
| `0038` | `cloud_credential.sql` | `cloud_credential`: encrypted provider secrets + display fingerprint | 12 |
| `0039` | `failure_report.sql` | `deployment.job_id`; `deployment.failure_json` (structured `FailureReport`); `idx_deployment_job` | 14 |
| `0040` | `preview_environment.sql` | `app.kind`; `preview_policy`; `preview_environment` + open-branch/shadow-app/expiry indexes | 15 |

Hard constraint on every one of these: additive `CREATE TABLE` / `ALTER TABLE
ADD COLUMN` only. A migration that rebuilds a populated table is rejected in
review.

Docs 16–20 add **no** migration. Doc 20 in particular needs no index: the
route join uses `deployment(app_id,status,started_at DESC)` and `domain(app_id)`
(both since `0001`/`0003`), and the audit `ts` index assumed missing by an
earlier draft has existed since `0020`.

---

## 6. CLI surface ledger

Every command below must exist, be documented in `crates/sovereign/llms.txt`,
and appear in the `--dry-run` gate (`dry_run_plan` in `crates/sovereign/src/commands.rs`)
when it mutates.

| Command | Doc | Mutating | Exists today |
|---|---|---|---|
| `sovereign job list\|status\|wait` | 01 | no | **yes** |
| `sovereign job cancel\|approve\|resume\|close` | 01 | yes | **yes** |
| `sovereign deploy --as-job` (submit instead of inline) | 01 | yes | no |
| `sovereign source add\|list\|sync\|remove` | 02 | yes (`sync` is read-only) | no |
| `sovereign build list\|logs` | 04 | no | no |
| `sovereign notify send` / `notify subscription` | 05 | yes | no |
| `sovereign update policy set\|show`, `update pin` | 06 | yes | no |
| `sovereign update history --include-rolled-back` | 06 | no | no (flag) |
| `sovereign rollback --wait` | 07 | yes | no (flag) |
| `sovereign app config set` (resources/network/ports) | 08 | yes | no |
| `sovereign domain verify\|show` | 09 | yes (`show` read-only) | no |
| `sovereign backup create --set` / `restore --as-job` | 10 | yes | flag |
| `sovereign server drain\|undrain\|versions`, `server add` prints an enroll token once | 11 | yes / no | no |
| `sovereign agent enroll\|start\|status\|drain` | 11 | yes | partial (HTTPS enrollment + heartbeat/poll loop; executor intentionally fails closed) |
| `sovereign cloud auth set\|show\|clear`, `cloud providers` | 12 | yes | yes (vault-backed; provider capability details surfaced) |
| `sovereign version` (structured, with `protocol`) | 13 | no | no (`--json` carries only the semver) |
| `sovereign explain <deployment-id\|job-id>` | 14 | no | no |
| `sovereign dev` | 14 | no (runs the app locally; no daemon state) | no |
| `sovereign deploy --watch` | 14 | yes | no (flag) |
| `sovereign preview enable\|disable\|create\|list\|destroy` | 15 | yes (`list` read-only) | no |
| `sovereign logs --since --grep --json --timestamps --tail` | 16 | no | `logs` only |
| `sovereign exec <app> -- <cmd>` | 16 | yes (environment-gated; audit-logged) | no |
| `sovereign mcp serve` | 17 | no (read-only default; mutations double-gated) | no |
| `sovereign dr export\|inspect\|import` | 18 | yes (`inspect` read-only) | no |
| `sovereign audit list\|export` | 20 | no | no |
| `sovereign db size\|compact` | 20 | yes (`size` read-only; `compact --yes` gated) | no |
| `sovereign ha status` | 21 | no | **yes** (read-only rqlite topology/quorum inspection) |

---

## 7. Test families

| Family | Subject | Doc |
|---|---|---|
| **T7** | engine-driven: fencing, lease takeover, dedupe, cancel, ambiguous, stall, catch-up, scope serialization | 01 |
| **T6** | deploy-as-job end to end, resume-after-crash | 01 |
| **T8** | webhook dedupe, ordering, replay, git integration (wiremock) | 03 |
| **T9** | runtime isolation e2e on a real engine | 08 |
| **T10** | traffic conformance matrix across both proxy engines | 09 |
| **T11** | backup set + restore drill + epoch refusal | 10 |
| **T12** | fleet partial failure (agent partitioned mid-job) | 11 |
| **T13** | delivery outbox: cap, backoff, exactly-once, redaction | 05 |
| **T14** | benchmark harness with committed baselines | 13 |
| **T15** | soak / long-run | 13 |
| **T16** | developer experience: failure-report/`explain` contract, `dev` loop, contributor CI | 14 |
| **T17** | preview lifecycle: create → deploy → route → expire → destroy, shadow isolation | 15 |
| **T18** | log/exec contract, redaction, native parity, remote bounds | 16 |
| **T19** | MCP conformance + authorization (read-only default, double-gated mutations, scope rule) | 17 |
| **T20** | DR round-trip + refusal matrix (tamper, epoch, schema-too-new, in-flight job) | 18 |
| **T21** | crash/upgrade/limits/error-taxonomy: fault matrix, SIGKILL resume, migration lint, admission caps, problem+json | 19 |
| **T22** | scale/perf: probe budget, step durations, wake latency, reconcile at 1k apps, DB growth, footprint | 20 |
| **T23** | HA topology, transport, lifecycle, storage semantics, migration, consensus faults, backup/restore, scale | 21 |

---

## 8. Gates

| Gate | Requires | Docs |
|---|---|---|
| **G1** | T7 green **and** T6 green **and** T8 green; the 11 `route_reconcile_integration` tests and 7 `auto_rollback_integration` tests still pass unchanged | 01, 02, 03 |
| **G2** | T9–T11 green; `/readyz` reflects worker/storage/disk; benchmarks have committed baselines | 04, 06, 07, 08, 09, 10, 13 |
| **G3** | T12, T13, T15 green; a fleet demo on two real hosts | 05, 11, 12, 13 |
| **G4** | T16–T20 green, and the 19.4 error contract (part of T21) green first; a failed deploy explains itself via `sovereign explain`; a webhook-opened preview is reachable over HTTPS and reaped at expiry; MCP conformance passes with mutations off; a DR bundle restores into a fresh instance and refuses a stale epoch | 14, 15, 16, 17, 18, 19 (19.4) |
| **G5** | T21 and T22 green; the crash matrix passes in CI with real SIGKILL resume; the 29 → head upgrade is snapshot-protected and lint-clean; error codes are append-only; deploy probe, wake latency, reconcile-at-1k and DB-growth budgets from doc 20 are met | 19, 20 |
| **G6** | T23 green on a three-host cluster; one-voter loss preserves writes; two-voter loss fails closed; storage migration, fencing, backup/restore and partition evidence are signed off | 21 |

---

## 9. Invariants every sub-phase must preserve

- **I1** no effect without a durable row
- **I2** applied route generation ≤ verified serving generation
- **I3** at most one running job per `target_scope` (`uq_job_live_scope`)
- **I4** an unknown outcome is resolved only by observation
- **I5** a fenced write that loses the fence writes nothing
- **I6** secrets never touch disk in plaintext
- **I7** every migration is forward-only and additive
- **I8** the append-only audit log is never pruned by a retention sweep

I6 currently has two live violations (V1, V2). They are scheduled work, not
accepted exceptions.

---

## 10. Sequenced backlog

The order to actually work in. Each line names the next sub-phase and what it
unblocks.

| # | Sub-phase | Unblocks |
|---|---|---|
| 1 | **01.0** commit the untracked orchestrator | everything |
| 2 | **19.4a** typed error enum + mapping | docs 14–18 reference it by number |
| 3 | **19.2a–c** pre-migrate snapshot + migration lint | protects every migration after `0029` (`0030`–`0040`) |
| 4 | **01.1** T7 engine suite | G1 |
| 5 | **01.2–01.4** deploy as a job | T6, auto-pull |
| 6 | **02.1–02.2** git source model + `sovereign source` | auto-pull |
| 7 | **03.1–03.3** inbox writer + durable dispatch | T8 |
| 8 | **02.3** auto-pull enqueue + digest resolution | the brief's headline feature |
| 9 | **02.4** poll fallback (D1) | self-hosted remotes |
| 10 | **04.1–04.3** build executor, engine-agnostic (D3) | `deploy_mode: build` |
| 11 | **07.1–07.4** rollback job + native + idempotent (D6) | G2 |
| 12 | **05.1–05.5** delivery outbox + triggers + secrets + classification (D4) | G3 |
| 13 | **06.1–06.5** version maintenance (D5) | G2 |
| 14 | **08.1–08.2** isolation | G2 |
| 15 | **09.1–09.4** traffic + certs (incl. V3) | G2 |
| 16 | **10.1–10.4** backup set + restore + epoch guard | G2 |
| 17 | **11.1–11.5** fleet | G3 |
| 18 | **12.1–12.3** cloud | G3 |
| 19 | **13.1–13.4** readiness, metrics, benchmarks, soak | G2/G3 |
| 20 | **19.4b–c** problem+json, request id, webhook, exit codes | the wire contract docs 14–18 render |
| 21 | **14.1–14.4** failure report, `explain`, `dev`, contributor loop | G4 |
| 22 | **15.1–15.4** preview environments (needs 02–04 and 09) | G4 |
| 23 | **16.1–16.3** log port, redaction, exec | G4 |
| 24 | **17.1–17.4** MCP server (token scope rule enforced at mint time) | G4 |
| 25 | **18.1–18.4** DR export/inspect/import | G4 |
| 26 | **19.3a–c** admission classes + queue cap + disk watermark | G5 |
| 27 | **19.1a–c** fault points, mock runtime, SIGKILL matrix | G5 |
| 28 | **20.1–20.4** latency, footprint, reconcile scale, DB growth | G5 |
| 29 | **I3** signed offline installation, bundled Caddy/docs, offline image archives and default-deny service egress (P22) | G7 |

Rows 2–3 are foundation work and land **before** the first migration of the
first wave. Rows 20–28 are the second wave: they start once G1–G3 are green,
with 19.4b–c first because four later documents shape their API bodies and
failures against it.

---

## 11. Explicitly out of scope

Recorded so the plan does not silently grow. These are deliberate deferrals, not
oversights.

- In-process ACME (Caddy's internal CA and certbot already cover the two cases).
- Reproducible builds / SLSA provenance for app images.
- Canary and percentage-rollout deploy strategies (blue-green stays the only
  strategy; `rolling`/`recreate` remain rejected with a clear error).
- OPA/ML policy engines.
- Per-tenant SaaS posture.
- A second chatops platform (Telegram is the only adapter; doc 05 fixes the
  wiring, not the platform count).
