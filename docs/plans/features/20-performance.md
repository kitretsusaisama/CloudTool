# 20 — Performance and scale: spend the milliseconds where they are

**Features:** F24 (deploy latency, daemon footprint, reconcile scale, database
growth and query speed).
**Test family:** T22.
**Gate:** G5.
**Depends on:** doc 01 (deploy is a job), doc 13 (benchmark harness T14,
`/readyz`), doc 15 (previews add routes), doc 19 (`Overloaded`, readiness
reasons, engine env knobs), doc 18 (the liveness probe reused by `db compact`).

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| Deploy duration metric | `sovereign_deployment_duration_seconds{app}` — whole deploy only, no steps | `use_cases/deploy.rs:144-149` |
| Health budget | `DEFAULT_HEALTH_TIMEOUT = 30s` is **declared and never used by the probe**. `probe_http` makes a fixed **3 attempts** with 100 ms / 400 ms backoff — a ~0.5 s decision — against a 5 s per-attempt timeout | `deploy.rs:23-28,365-366`; `health.rs:24-28,48-51,79-81` |
| Consequences of the fixed budget | a container that binds later than ~0.5 s after start **fails its deploy** despite the 30 s constant; `recover.rs` justifies a 900 s stale-lease horizon by that same unused constant | `recover.rs:44-47`; `commands_deploy.rs:606-612` |
| Job pickup latency | the engine sleeps `tick` (5 s) between ticks; a submitted job waits up to a full tick | `orchestrator.rs:114,662-685` |
| Route convergence fallback | a deploy whose route push failed waits for the reconciler's 15 s tick | `reconcile.rs:70-77,354-397`; `deploy.rs:410-429` |
| Image pull | every deploy calls `pull_image` before the deployment row is begun — even when the ref is already a digest the host has | `deploy.rs:186-214` |
| Reconciler inventory | `1 + N + M` queries per tick: `list_apps`, then `get_current_deployment` **and** `list_domains` per app | `reconcile.rs:111-167` |
| Reconciler comparison | `proxy.inspect()` every tick (Caddy admin GET, nginx config read + parse) | `reconcile.rs:247,289-292`; `proxy-caddy/src/lib.rs:131-146`; `proxy-nginx/src/lib.rs:127-147` |
| Indexes the join needs | **already present**: `deployment(app_id,status,started_at DESC)` and `domain(app_id)` | `0003_rollback_target.sql:21`; `0001_init.sql:60` |
| Pool | file DB `max_connections(1)`; acquire timeout 30 s; busy timeout 10 s | `lib.rs:202-205`, `:103,122` |
| SQLite pragmas | WAL, `synchronous=NORMAL`, `foreign_keys`, `busy_timeout`; **no** `cache_size`, `temp_store`, `wal_autocheckpoint`, and no `PRAGMA optimize` anywhere | `lib.rs:193-199`; repo-wide grep (empty) |
| DB size | no command, no gauge; `page_count`/`freelist_count` are never read | repo-wide grep |
| Audit read surface | **none** — there is no `sovereign audit` command; `query_audit` is exercised only by tests | `cli.rs:84-388`; `storage/audit.rs:41-73` |
| Audit indexes | actor, target, **ts** — the `ts` index already exists (do not re-add it) | `0002_audit.sql:26,29`; `0020_audit_ts_index.sql:7` |
| Retention | 30-day sweep of `app_metric`, `notifier_event`, `join_token`, `certificate_operations`, `login_failure`, `job`, `update_history`; audit excluded by design (I8); `deployment` never pruned | `retention.rs:8-10`; `storage/retention.rs:37-94` |
| Freed pages | deleted rows free pages inside the file; nothing returns them (no `auto_vacuum`, no compact command) | `lib.rs` (no `auto_vacuum`) |
| Daemon RSS | **no gauge**; the `p50_rss_mib` columns in `app_metric` are app-reported, not the daemon's | `daemon.rs:984-986` |
| Boot bench | `bench boot` times `env!` reads in-process — not a process | `commands_bench.rs:33-46` |
| Footprint gates | binary ≤ 25 MB musl; state transition ≤ 1 µs | `ci.yml:171-181`, `:82-87` |

### What is actually wrong

1. **The health probe's budget is fiction.** A 30-second constant exists, is
   referenced in a recovery-horizon comment, and is never passed to the probe.
   The real budget is three attempts and 500 ms of backoff, so a slow-starting
   framework fails a deploy that should have waited — and a fast one is noticed
   up to 400 ms late because the intervals grow from 100 ms.
2. **Latency is gated by timers, not by work.** A submitted job waits for the
   next 5 s tick; a failed route push waits for the next 15 s reconcile tick.
   Every event that creates work already knows it created work — it just cannot
   tell the loops.
3. **The reconciler is O(apps) round trips per tick.** On a single-connection
   pool, 1,000 apps is ~2,000 serialized queries every 15 seconds. The indexes
   for a single join already exist; this is a query-shape problem, not a schema
   problem.
4. **The database is a one-way ratchet that nobody measures.** Retention frees
   pages but the file never shrinks, there is no `db size`, no size gauge, no
   compaction path, no `PRAGMA optimize`, and the one table that grows forever
   (audit) has no read or export surface at all.
5. **The daemon's own footprint is unmeasured.** The only process-level gate is
   the binary size; RSS and idle CPU are claims without a number.

No migration is added by this document. The query work needs no new index, and
the audit `ts` index that an earlier draft assumed was missing has existed since
`0020`.

---

## 2. Phase 20.1 — A probe that honours its budget, a tick you do not wait for

**Change.** The deploy health check uses the 30 s budget it advertises, polling
on a schedule that notices a fast app quickly and tolerates a slow one; every
phase of a deploy records its own duration; the engine and the reconciler can be
woken by the event that created work; a digest-pinned image already on the host
is not pulled again.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/health.rs`

```rust
/// Poll until the deadline. First 2 s: one attempt every 100 ms.
/// After that: one attempt every 500 ms. Returns on the first 2xx,
/// or with the last error when the budget is exhausted.
pub async fn probe_http_until(
    host: &str,
    port: u16,
    path: &str,
    per_attempt: Duration,
    budget: Duration,
) -> HealthResult;
```

  `probe_http` (three attempts) stays as the doctor's one-shot probe; deploy and
  the native verifier (`commands_deploy.rs:606-612`) move to `probe_http_until`.
  The two-phase schedule fixes both halves of §1's finding: a 1.2 s starter is
  healthy at ~1.25 s instead of failing at 0.5 s, and a 50 ms starter is
  detected at ~100 ms instead of ~500 ms. Attempts are bounded by the deadline,
  not by a retry count.
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs`
  - pass `DEFAULT_HEALTH_TIMEOUT` (overridable by
    `SOVEREIGN_HEALTH_TIMEOUT_SECS`, clamped 1–300; an unparseable value is a
    startup error) as the budget;
  - record `sovereign_deploy_step_duration_seconds{step}` around `pull`,
    `create`, `start`, `probe`, `route`, `persist` — a closed label set, app
    never a label here (per-app series already exists on the outcome metric);
  - per-app timeouts can ride doc 08's `app_runtime_config` later; this phase
    deliberately adds no column.
- `modify:` `crates/sovereign-core/src/state.rs` — one field:

```rust
#[derive(Clone, Default)]
pub struct WakeHandles {
    pub engine: Option<Arc<tokio::sync::Notify>>,
    pub reconciler: Option<Arc<tokio::sync::Notify>>,
}
pub struct AppState { …, pub wake: WakeHandles }
```

  All literal `AppState` construction sites add `wake: Default::default()`
  (~38 sites, the same sweep doc 16 performs for its `native` field; whichever
  lands second rebases mechanically). `start_deploy` calls
  `state.wake.engine.notify_one()` as soon as a job or lease is durably
  created, and `state.wake.reconciler.notify_one()` after a terminal
  deployment or a failed route push.
- `modify:` `crates/sovereign-core/src/use_cases/orchestrator.rs` —
  `Engine::wake_handle() -> Arc<Notify>`; the run loop selects on
  `wake.notified()` in addition to `sleep(tick)`. A wake runs one tick
  immediately; the tick schedule is unchanged. `notify_one` stores a permit, so
  a wake that arrives before the loop waits is not lost.
- `modify:` `crates/sovereign-core/src/use_cases/reconcile.rs` —
  `RoutingReconciler::wake_handle()`; the loop selects on the notify. A wake is
  honoured only while the loop is on its success interval — after a failed
  tick the exponential backoff (`:354-397`) is a floor, so a broken proxy
  cannot be hammered by deploy events.
- `modify:` `crates/sovereign/src/commands_daemon.rs` — install the handles
  (engine, reconciler) into `AppState` before the loops are spawned.
- `modify:` `crates/sovereign/src/webhook.rs` — wake the engine after the
  webhook path durably enqueues (doc 03's inbox/outbox path).
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — one default method:

```rust
/// The digest the runtime has locally for `image`, if any.
async fn image_digest(&self, _image: &str) -> Result<Option<String>, AppError> {
    Ok(None)
}
```

  A default keeps all implementors compiling. The Docker adapter implements it
  via image inspect.
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — `image_digest`.
- `modify:` `deploy.rs` — skip `pull_image` when the requested ref is
  `name@sha256:…` and `image_digest` reports the same digest (the bytes are
  already exactly the pinned ones; re-pulling is a registry round trip with no
  effect). A tag, a missing image, or a digest mismatch keeps today's pull.
- `new:` `crates/sovereign-core/tests/deploy_latency.rs` — a `LatencyRuntime`
  (no Docker) plus a local listener; measures the use case's orchestration
  overhead. Budget: p95 < 2 s excluding pull and container start; separate the
  Docker-inclusive budget into the nightly job below.
- `modify:` `.github/workflows/ci.yml` — a `perf-deploy` nightly job on a
  Docker runner: 20 warm deploys of a 10 MB local image; p50 < 10 s,
  p95 < 60 s (cold pull excluded from the budget and reported alongside).

**Sub-phases**

- **20.1a** — `probe_http_until` + deploy/native callers + budget env. This is
  also a **correctness fix**: slow starters stop failing.
- **20.1b** — step-duration metric.
- **20.1c** — wake handles + loops + call sites.
- **20.1d** — `image_digest` + pull skip + latency test.

**Exit criteria.** A server that binds 1.2 s after start deploys successfully
and its probe step reports ~1.25 s; a server that binds in 50 ms is healthy in
≤ 150 ms; a submitted job is picked up within 250 ms p95 with the tick left at
5 s; a deploy with a deliberately broken proxy converges its route within 2 s
of the terminal transition; a digest-pinned redeploy makes no
`pull_image` call (the mock records none).

---

## 3. Phase 20.2 — A footprint with numbers

**Change.** The daemon exposes its own RSS; SQLite gets the pragmas a small host
needs; the pool is allowed concurrent readers behind a test that can veto it;
the soak asserts the budgets instead of only staying alive.

**Files**

- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — connection options
  gain `cache_size(-16000)` (16 MiB page cache), `temp_store(Memory)`,
  `wal_autocheckpoint(4000)` (~16 MiB). `PRAGMA optimize` runs once after
  migrations complete and best-effort on shutdown; failure is logged at debug
  and never fails the open/close. `synchronous=NORMAL`, WAL and the busy
  timeouts (`:103,122,193-199`) are unchanged.
- `modify:` `lib.rs` — file-DB pool `max_connections` moves from 1 to 4 with
  `min_connections(1)`, **gated on the test below**. WAL allows concurrent
  readers; the single writer is enforced by SQLite, and `WRITE_TX_BUSY_RETRIES`
  already rides the lock. If the concurrency test fails, the phase records that
  and leaves `max_connections(1)` — the number is the deliverable, not the
  change.
- `new:` `crates/sovereign-storage-sqlite/tests/concurrency.rs` — 8 reader
  tasks (`list_apps`, `get_current_deployment`, `query_audit`) plus one writer
  loop for 5 s: zero `database is locked`, zero `PoolTimedOut`; a second test
  holds a write transaction and asserts a reader still completes from another
  connection.
- `modify:` `crates/sovereign/src/daemon.rs` — emit
  `sovereign_process_rss_bytes` every 30 s (`/proc/self/statm`, field 2 × page
  size; `cfg(target_os = "linux")`, omitted elsewhere with a debug log). Idle
  CPU is measured by the soak script (`pidstat`/`ps`), not a counter.
- `modify:` `.github/workflows/soak.yml` (doc 13's T15) — the run now asserts:
  RSS slope < 1 MB/h over 72 h; steady-state RSS < 100 MB with 10 apps and no
  jobs; idle CPU < 2 % of one core over a 5-minute window after startup. A
  violation fails the workflow, it does not annotate a graph.
- `modify:` `crates/sovereign/src/commands_bench.rs` — doc 13.3 makes `bench
  boot` spawn a real process; this phase sets its budget (p95 < 50 ms over 50
  runs, `sovereign version`) and adds the CI step that enforces it.
- `modify:` `crates/sovereign/src/commands_doctor.rs` — report RSS, the
  SQLite cache setting actually in effect, and the WAL size, so the numbers are
  visible where an operator already looks.

**Sub-phases**

- **20.2a** — pragmas + optimize + pushdown test of the settings
  (`sqlite_pragmas_are_applied`).
- **20.2b** — concurrency test; pool change only if it is green.
- **20.2c** — RSS gauge + soak assertions + boot budget.

**Exit criteria.** `sovereign doctor` shows the cache size the host is
actually using; the RSS gauge appears on `/metrics` and moves with a synthetic
allocation; the concurrency test either passes with 4 connections (kept) or
fails and the pool stays at 1 with the failure recorded in the PR; a 72 h soak
with no work shows a flat RSS line within the budget.

---

## 4. Phase 20.3 — Reconcile at 1k routes: one query, no N+1

**Change.** The route inventory is one SQL join instead of `1 + 2N` queries,
proven equivalent by a property test and gated by a benchmark at 1,000 apps.

**Files**

- `modify:` `crates/sovereign-core/src/ports/storage.rs`

```rust
pub struct RouteInventoryRow {
    pub app_id: AppId,
    pub app_name: String,
    pub host_port: u16,
    pub hostname: Option<String>,   // None = default_v0_host fallback
    pub app_status: AppStatus,
}

/// One round trip regardless of app count. The default implementation
/// composes the existing per-app calls so other implementors stay
/// correct; the SQLite adapter overrides it with a single join.
async fn route_inventory(&self) -> Result<Vec<RouteInventoryRow>, AppError> {
    /* list_apps + get_current_deployment + list_domains, as today */
}
```

- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — the override:

```sql
SELECT a.id, a.name, a.status, d.host_port, dm.hostname
FROM app a
JOIN deployment d ON d.id = (
    SELECT id FROM deployment
    WHERE app_id = a.id AND status = 'healthy'
    ORDER BY started_at DESC, id DESC LIMIT 1
)
LEFT JOIN domain dm ON dm.app_id = a.id
WHERE a.status != 'archived'
ORDER BY a.id, dm.hostname;
```

  This uses `idx_deployment_app_status_started` (`0003:21`) for the correlated
  pick and `idx_domain_app` (`0001:60`) for the join. **No migration.**
- `modify:` `crates/sovereign-core/src/use_cases/reconcile.rs` —
  `derive_desired_routes` consumes `route_inventory()`; the per-app loop
  (`:111-167`) is deleted. Semantics are preserved exactly: archived skipped,
  healthy with a recorded port only, the reserved-port allowlist applied, one
  row per domain or the `default_v0_host` fallback, sorted by host then port.
  Preview apps (doc 15) need no special case: a live preview is a healthy
  shadow app with a domain, which the join already routes.
- `new:` `crates/sovereign-storage-sqlite/tests/route_inventory_equivalence.rs`
  — seeds randomized inventories (0–50 apps, 0–5 domains each, mixed statuses,
  missing host ports, archived apps) and compares
  `route_inventory()` against the compose-from-repository path for 1,000 cases.
  The old loop survives only here, as the oracle.
- `new:` `crates/sovereign-storage-sqlite/benches/route_derive.rs` — seeds
  1,000 apps × 2 domains and times `derive_desired_routes` and
  `route_inventory`. PR gate at 1k: p95 < 200 ms (generous for shared runners);
  nightly at 10k routes with the real budget (< 50 ms p95 at 1k, < 500 ms at
  10k).
- `modify:` `ci.yml` — add `cargo bench -p sovereign-storage-sqlite --bench
  route_derive` next to the state-transition budget step (`:82-87`); the bench
  binary exits non-zero above the ceiling like `state_transitions.rs` does.

**Sub-phases**

- **20.3a** — port method + default implementation; reconciler uses it; no
  behaviour change (the default path is the old loop).
- **20.3b** — SQLite override + equivalence test.
- **20.3c** — benchmark + CI gate.

**Exit criteria.** `reconcile_once` issues one inventory query at 1,000 apps
(counted with sqlx's statement log in a test); the equivalence test is green at
1,000 randomized inventories; the 1k bench is under the CI ceiling; a deploy
that changes one app's port still converges in one tick (the join reflects it).

---

## 5. Phase 20.4 — A database that reports its size and gives pages back

**Change.** `sovereign db size|compact` and `sovereign audit list|export` exist;
the database's size is a metric; the audit log becomes readable and exportable
without ever being pruned.

**Files**

- `new:` `crates/sovereign/src/commands_db.rs`

```
sovereign db size [--json]      # file, WAL, page size/count, freelist, top tables
sovereign db compact --yes      # VACUUM INTO + atomic swap
```

  - `size` reads `PRAGMA page_count`, `page_size`, `freelist_count`, stats the
    `-wal` file, and prints row counts for the ten largest tables (bounded
    `COUNT(*)`, no `dbstat` dependency).
  - `compact` refuses while a daemon is live or a job is in flight — the same
    helper doc 18.2 defines (TCP probe of the configured listen address plus a
    live-job scan); if 20.4 lands first, the helper is extracted from here and
    doc 18 reuses it. It then `VACUUM INTO <db>.compact-<ts>.db` with the
    existing validated helper (`lib.rs:804-890`), runs `PRAGMA integrity_check`
    on the copy, fsyncs, renames over the original, fsyncs the directory, and
    deletes only the `-wal`/`-shm` files it created by closing its own
    connection cleanly. `--yes` is mandatory: this is a whole-file rewrite.
- `new:` `crates/sovereign/src/commands_audit.rs`

```
sovereign audit list   [--actor --kind --target --since --until --limit --json]
sovereign audit export [--since --until] [--out <file|->]        # JSONL
```

  `list` is a window onto `query_audit` (the domain type exists; the CLI has no
  reader today — `cli.rs:84-388`). `export` streams pages in ascending `id`
  order and writes JSONL; it never deletes. This is the archival path the
  append-only invariant (I8) requires. `AuditQuery` gains
  `after_id: Option<i64>` for ascending pagination — an additive field on the
  domain type, no schema change.
- `modify:` `crates/sovereign/src/cli.rs`, `commands.rs`, `llms.txt` — `Db` and
  `Audit` top-level commands; `db compact` is in the `--dry-run` gate, the read
  commands are not.
- `modify:` `crates/sovereign/src/daemon.rs` — emit
  `sovereign_db_size_bytes{kind}` (`kind` ∈ `main`, `wal`, `freelist`) at
  scrape time from a cheap cached read refreshed on every engine tick: file
  metadata, `page_count × page_size`, `freelist_count × page_size`.
- `modify:` `crates/sovereign/src/commands_doctor.rs` — print the database
  size and warn when freelist pages exceed 25 % of the file ("free pages are
  reused but never returned; `sovereign db compact`").
- `new:` `crates/sovereign-storage-sqlite/benches/audit_query.rs` — seeds
  100,000 audit rows in CI and 1,000,000 in the nightly job; times
  `query_audit` with `--since`/`--kind`/`--limit 100` and `--limit 1000`.
- `modify:` `.github/workflows/ci.yml` — the 100k audit bench runs with the
  storage benches; the 1M run joins the nightly `perf` job.
- Explicitly out of scope: pruning `audit_event` or `deployment`. The audit log
  is evidence (I8), and deployment rows are rollback history. The answer to
  growth is export, compaction, and a measured budget — not deletion.

**Sub-phases**

- **20.4a** — `db size` + size metric + doctor line.
- **20.4b** — `db compact` + liveness guard + tests.
- **20.4c** — `audit list|export` + `after_id` + bench.

**Exit criteria.** After a retention sweep frees pages, `db size` reports the
freelist and `db compact` returns them (file shrinks; row counts unchanged;
`integrity_check` ok); `compact` refuses with a clear message while a daemon
answers on the listen address; `audit export --since …` round-trips a seeded
window byte-for-byte into JSONL; the 100k query bench is under its ceiling; the
size gauge moves after a large insert and after compaction.

---

## 6. Budgets and where they are enforced

| Budget | Target | Where gated |
|---|---|---|
| Deploy orchestration overhead (mock runtime, no pull) p95 | < 2 s | PR (`deploy_latency.rs`) |
| Deploy end-to-end, warm host, cached image p50 / p95 | < 10 s / < 60 s | nightly `perf-deploy` |
| Job pickup after enqueue p95 | < 250 ms | PR (engine wake test) |
| Route convergence after a failed push p95 | < 2 s | PR (reconciler wake test) |
| Probe detects a 50 ms starter | ≤ 150 ms | PR (health tests) |
| Route derive at 1k apps p95 | < 50 ms (CI ceiling 200 ms) | PR + nightly |
| Audit query `--limit 100` at 100k / 1M rows p95 | < 10 ms / < 20 ms | PR + nightly |
| `deployment list` at 100k rows p95 | < 10 ms | nightly |
| Idle RSS, 10 apps, no jobs | < 100 MB | nightly soak |
| RSS slope over 72 h | < 1 MB/h | nightly soak |
| Idle CPU | < 2 % of one core | nightly soak |
| `sovereign version` process p95 | < 50 ms | PR (`bench boot`) |
| Binary size (musl) | ≤ 25 MB | existing gate (`ci.yml:171-181`) |
| State-transition cost | ≤ 1 µs | existing gate (`ci.yml:82-87`) |

A budget that is missed twice in a week becomes a defect with an owner; a
budget is never relaxed without editing this table in the same PR.

---

## 7. Test family T22

| Test | Asserts |
|---|---|
| `probe_honours_the_30s_budget` | a server binding at 1.2 s is healthy; today's 3-attempt probe would fail |
| `probe_detects_fast_start_quickly` | success within 150 ms of binding |
| `probe_reports_last_error_on_exhaustion` | timeout error preserved after the budget |
| `deploy_step_durations_are_closed_labels` | six step values, no app label |
| `engine_wake_after_durable_submit_is_serviced_within_quarter_second` | post-enqueue pickup under 250 ms with tick = 5 s |
| `engine_wake_permit_sent_before_run_is_not_lost` | a retained pre-run wake permit still triggers a tick |
| `reconciler_wake_events_are_consumed_during_backoff_without_proxy_hammering` | repeated wake events do not bypass the 500 ms retry floor |
| `digest_pinned_redeploy_skips_pull` | zero `pull_image` calls when the digest matches |
| `tag_deploy_still_pulls` | a mutable tag always pulls |
| `rss_gauge_is_exposed` | `/metrics` carries `sovereign_process_rss_bytes` |
| `sqlite_pragmas_are_applied` | cache_size, temp_store, wal_autocheckpoint on every new connection |
| `db_concurrency_has_no_locked_errors` | 8 readers + 1 writer, 5 s, zero busy timeouts |
| `route_inventory_matches_the_per_app_loop` | 1,000 randomized inventories, same routes in the same order |
| `reconcile_inventory_is_one_query` | statement count is 1 at 1,000 apps |
| `route_derive_1k_under_ceiling` | bench exits non-zero above 200 ms |
| `db_size_reports_pages_and_freelist` | numbers match `PRAGMA` values and the file stat |
| `vacuum_into_compaction_returns_free_pages_and_preserves_every_table_count` | file shrinks; every table count survives; integrity and foreign-key checks pass; freelist reaches zero |
| `compact_refuses_while_the_daemon_is_live` | refusal names the live process; file untouched |
| `all_audit_kinds_round_trip_through_sqlite_and_id_pagination` | all 12 audit kinds survive ordinary and export-page readers |
| `jsonl_export_streams_multiple_pages_in_id_order_without_mutation` | 2,053 same-timestamp records span three JSONL pages in ID order; count is unchanged |
| `audit_query_100k_under_ceiling` | bench gate |
| `size_gauge_moves_after_insert_and_compact` | gauge reflects both events |

The soak-only rows (RSS slope, idle CPU) live in the T15 workflow; T22 owns the
assertions they make.

---

## 8. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 20.1a | probe budget | a correctness fix (slow starters) and the largest single latency win; independent of everything else |
| 20.1c | wake handles | needs doc 01's submit path to have somewhere to wake; doc 19.3's env knobs make the tests fast |
| 20.3a–b | route inventory | independent; 20.3a is a no-behaviour-change refactor, 20.3b is one SQL statement |
| 20.2a | pragmas + optimize | independent, no test depends on it |
| 20.1b | step metrics | consumes 20.1a's call sites |
| 20.3c | route bench | after the query lands, so the number means something |
| 20.4a | `db size` + gauge + doctor | the smallest observability win; unblocks the compaction test |
| 20.4b | `db compact` | needs the liveness helper from 18.2 (or extracts it) |
| 20.4c | audit list/export + bench | independent; pairs with I8's archival story |
| 20.1d | pull skip | needs `image_digest`; lowest urgency (saves one round trip) |
| 20.2b | pool experiment | deliberately last: it is the one change that can regress, and the test is designed to veto it |
| 20.2c | soak assertions | needs the soak job from doc 13 to exist |

20.1a, 20.3, and 20.2a are independent of each other; if the slice is split
across contributors, those are the three parallel lanes. The pool experiment
(20.2b) is the only item that may be *closed as not done* — and that outcome is
a success if the test says so.


## 9. Implementation and qualification record (2026-11-24)

The source increment is present in the workspace: deadline-aware probes and
step metrics; engine/reconciler wake handles; digest-aware pull skipping; SQLite
pragma tuning and best-effort optimize/checkpoint on daemon shutdown; RSS and
database footprint metrics/doctor reporting; one-query route inventory with
1,000 randomized equivalence coverage; database size/compaction; immutable-ID
audit list/export; process boot, route, audit and deployment-list benches; and
a detached systemd 72-hour soak controller with an independent idle preflight
and resource-budget verifier. See `docs/performance-runbook.md`.

The following gates remain **unqualified** and must not be inferred from source
checks: Rust workspace build/tests/fmt/Clippy; the new probe/deploy and SQLite
concurrency Rust tests; the actual PR/nightly storage and boot benchmarks; the
Docker-inclusive 20-warm-deploy timing gate; the eight-reader/one-writer
contention result (so the production pool remains `max_connections(1)`); and a
real 72-hour run on a disposable host with ten active apps and zero live jobs.
The four-connection pool is intentionally not enabled before its gate passes.

The deployment-list performance gate is wired as a nightly 100,000-row
benchmark against the actual `StoragePort::list_deployments` path. The nightly
workflow also runs 10,000 routes and 1,000,000 audit events. These CI jobs are
configured but have not executed from this environment. Static verification is
not a substitute for those measurements; Gate G5 remains open.

**Continuation review (2026-11-24).** A persistence-path audit found that the
SQLite audit decoder recognized neither `job` nor `exec`; both were silently
reported as `system` by audit list/export even though the writer and CLI filter
already supported those kinds. The decoder now maps both values explicitly,
and `tests/audit_kind_roundtrip.rs` exercises all 12 persisted kinds through
both the ordinary audit query and the ascending immutable-ID export-page query.
A binary-level JSONL regression also exports 2,053 same-timestamp records
across multiple pages, checks strict ID ordering and confirms the ledger count
does not change. These close an audit data-integrity defect and add direct
coverage for the multi-page export path. The new Rust tests are source-added
but remain unexecuted here because this environment has no Rust toolchain;
they are not counted as Rust runtime qualification. Engine integration tests
now cover both retained pre-run wake permits and post-enqueue pickup latency;
the reconciler integration suite also checks that repeated wake events cannot
bypass the failure backoff floor. A file-backed `VACUUM INTO` regression now seeds and deletes 5,900 rows, then
checks the compacted candidate for integrity, zero foreign-key violations,
identical table counts, a smaller on-disk file, and zero freelist pages. The
P20 static verifier now passes 102/102 checks.
