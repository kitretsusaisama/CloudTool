# 19 — Robustness: survive the crash, refuse the unsafe upgrade, bound the load

**Features:** F23 (crash safety, upgrade safety, backpressure & limits, typed
errors).
**Test family:** T21.
**Gate:** G5.
**Depends on:** doc 01 (deploy is a job with checkpoints), doc 03 (webhook
inbox), doc 13 (`/readyz`, engine readiness), doc 14 (its phase 14.4 consumes
19.4's vocabulary).

---

## 1A. Implementation state (2026-11-24)

The table in §1 is the historical pre-P19 baseline, not a statement about the
current worktree. The following source increment has been applied to the P18
baseline. It is **not G5 accepted**: the Rust build is not available in the
current execution environment and the real process-kill recovery matrix from
§5/§6 has not yet been implemented or executed.

| Slice | Current source state | Evidence / remaining gate |
|---|---|---|
| 19.4 error vocabulary | `AppError` has stable codes/status/retryability; RFC 9457 producer, request ID middleware, `ApiJson`, overload/schema hints and append-only exit-code mapping exist. The job CLI storage/operator error boundary now consumes typed mappings | Unit/source checks are present; legacy HTTP handler bodies are normalized at the daemon edge, but the 26 old handler construction sites and the wider legacy CLI command set have not all been refactored into typed errors |
| 19.2 pre-migration safety | Snapshot-before-migrate, `VACUUM INTO`, conservative free-space preflight, integrity check, owner-only mode, fsync, pruning, newer-schema refusal and populated pre-ledger handling exist | The snapshot opt-out still enforces the schema-too-new guard; actual migration fixture and corruption/read-only failure tests require Rust test execution |
| 19.2 migration lint | Actual migration head is **0062**; historical holes are 0006, 0010–0013, 0034 and 0035; exact SHA-256 exceptions protect rebuild/pragma history | Rebuild exceptions: 0005, 0008, 0015 and 0051. Foreign-key pragma exceptions: 0005, 0008 and 0029. Historical migration files are not rewritten |
| 19.3 backpressure | Per-class admission, bounded response-lifetime permits, route body caps, global live-job cap, idempotent retry bypass, disk watermark pause, strict engine knobs and readiness signal exist | Static checks and selected source tests exist; saturation with 100 concurrent webhook requests, dashboard isolation, actual disk-pressure settlement and PoolTimedOut HTTP behavior still require runtime tests |
| 19.1 fault instrumentation | A compile-out `sovereign-faults` crate has ten named points. Deploy verifies ownership labels/image and adopts only safe lifecycle states; only Created/Exited are started. Lease-release order is fixed | A small child-process abort test is wired into CI. The planned test runtime/effect journal and the full daemon kill/restart matrix are **not implemented**; no end-to-end crash-recovery claim is made |

### Important corrections to the original plan

- The checked-in database migration head is 0062, not 0029. Migration version numbers contain historical gaps; the linter locks the exact current gap set rather than fabricating continuity.
- The rebuild exception set includes 0051 as well as 0005, 0008 and 0015. 0029 contains a historical `PRAGMA foreign_keys` and is separately hash-allowlisted; it is not a table-rebuild exception.
- The snapshot switch `SOVEREIGN_MIGRATE_SNAPSHOT=off` skips only snapshot creation. It never suppresses the newer-schema refusal.
- The container recovery implementation uses authoritative `inspect_container` observations (state, image and ownership labels) rather than a weaker ID-only `find_container` contract.
- The process test currently verifies that an injected abort terminates a child rather than its parent test runner. It does not prove deploy/webhook/backup recovery across a real daemon restart.

The source verifier is `scripts/verify-runtime-p19-static.py`. It checks source contracts and repository wiring only. It is not a substitute for `cargo fmt`, `cargo check`, workspace tests, Clippy, HTTP stress, or the §5 process-kill matrix.

---

## 1. Original baseline assessment (historical; at plan creation)

| Thing | State | Evidence |
|---|---|---|
| Fault-injection points | **none.** No `SOVEREIGN_FAULT` handling anywhere; the durability claims are tested by engine unit tests that simulate crashes, never by killing a process mid-effect | repo-wide grep (empty) |
| Process-kill harness | **none.** No test in `crates/*/tests/` spawns the binary and kills it at a chosen instant; `crates/sovereign/tests/` does not exist | `ls crates/sovereign/tests` → absent |
| Pre-migration snapshot | **none at open.** The only snapshot is `update apply`'s, written before it swaps the binary | `use_cases/update.rs:59-69`; test `upgrade_drill.rs:248-307` |
| Migration runner | `sqlx::migrate!` runs on **every** `open`, before any other statement | `lib.rs:264-270` |
| Destructive migrations | **0015** rebuilds `server`; **0008** rebuilds `app`; **0005** rebuilds `secret` — all via `PRAGMA foreign_keys=OFF` + `DROP TABLE` + `RENAME`. Nothing prevents a fourth | `0005_secret_partial_unique.sql:24-54`; `0008_native_deploy_mode.sql:5-49`; `0015_servers_cloud.sql:47-49` |
| Migration lint | **none** — a new migration with `DROP TABLE` passes every gate | no test in `crates/sovereign-storage-sqlite/tests/` |
| Upgrade ladder | fixtures at **0014 / 0020 / 0027**; idempotent reopen; a newer (9999) schema is refused with the version named | `upgrade_drill.rs:146`, `:196`, `:214-241`; `ci.yml:118-141` |
| HTTP body cap | one global **16 MiB** for every route, webhook included | `daemon.rs:159-161` |
| HTTP concurrency cap | one global **64** (`ConcurrencyLimitLayer`); a rejection carries no JSON body and no `Retry-After` | `daemon.rs:168` |
| Engine in-flight cap | `max_concurrent = 4`, checked before every claim | `orchestrator.rs:92,116,956` |
| Job queue cap | **none** — `submit_job` inserts unconditionally; only `uq_job_live_scope` limits *per-scope* liveness | `jobs.rs:344-360`; invariant I3 |
| Storage pool | **single connection** for a file DB; `PoolTimedOut` maps to `Storage` → 500 with no detail | `lib.rs:202-205`; `error.rs:140-141` |
| Disk guard | **none** in admission; a full disk becomes storage errors and the engine pauses only after 5 consecutive failures (`stall_after`) | `orchestrator.rs:95,629-638` |
| Webhook ingress | per-app **hourly deploy count** only; a flood of malformed posts is bounded by nothing but the 64-slot global cap | `webhook.rs:42-90,216-217,422-448` |
| API error bodies | **26** hand-rolled `Json(json!({"error": …}))` responses; `AppError::http_status()` exists but the middleware does not use it | `daemon.rs:262,279,299,312,324,332,344,353,371,390,549,559,569,595,614,670,678,696,704,717,729,746,757,808,918,930` |
| Stable error codes | **none.** The wire carries a prose string; the CLI prints `error: {e}` | `error.rs:97-109`; `commands_deployment.rs:179-181` |
| Problem+json (RFC 9457) | named in a comment on `Conflict` only; nothing produces it | `error.rs:19-22` |
| Request ids | **none.** `TraceLayer` opens a span but no id is generated, echoed, or logged | `daemon.rs:169` |
| Exit codes | 0–5, documented as stable; nothing for "refused" or "unsupported" | `exit.rs:14-28` |
| JSON extractor rejections | axum's default `JsonRejection` (plain text, no envelope) | `daemon.rs` login/agent handlers |

### What is actually wrong

1. **The engine's durability claims have never met a real crash.** Leases,
   fencing, checkpoints and `uq_job_live_scope` exist precisely to make a
   mid-effect process death safe, and the only tests that exercise them are
   in-process simulations. The failure mode the design exists to prevent —
   an effect applied twice, or a container left running with no row — is the
   one failure mode with no test.
2. **The upgrade is the only operation that can destroy the database, and its
   safety net exists on one path.** `update apply` snapshots first; a manual
   binary swap, a distro package upgrade, or a `docker pull` of a new image
   migrates in place with no artifact to go back to.
3. **Limits are the wrong shape.** A single global 64-slot cap lets a webhook
   flood starve the operator API; the public webhook route shares the API's
   16 MiB body budget; a saturated endpoint returns a bodiless error; a
   `PoolTimedOut` is reported as an internal failure; the job queue grows
   without bound.
4. **Every error is a different shape.** There is no code a client can branch
   on, no request id to join a log line to a response, and the CLI and the
   daemon describe the same failure differently. Doc 14's `--json` envelope
   cannot exist until the taxonomy does.

---

## 2. Phase 19.4 — One error vocabulary (lands first; docs 14–18 reference it)

> Numbering note: docs 14, 16, 17 and 18 cite "19.4" by number for the error
> taxonomy. The phase keeps that number and is sequenced **first** inside this
> slice, so no other document needs editing.

**Change.** `AppError` gains a stable `code()`, two new variants
(`Overloaded`, `Unsupported`) and the `SchemaTooNew` variant 19.2 needs. The
daemon answers every handler and middleware failure with one RFC 9457
problem+json producer, and every response carries a request id.

**Files**

- `modify:` `crates/sovereign-core/src/error.rs`

```rust
pub enum AppError {
    // … existing variants unchanged …
    /// A bounded resource (HTTP slots, queue, DB pool) is saturated.
    #[error("overloaded ({capacity}); retry in {retry_after_secs}s")]
    Overloaded { capacity: &'static str, retry_after_secs: u64 },
    /// The operation is not available on this build/host.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// The database was migrated by a newer binary (forward-only means
    /// downgrade is not schema rollback).
    #[error("schema too new: database is at migration {found}, this binary supports {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
}

pub fn code(&self) -> &'static str;   // closed mapping, table below
pub fn retryable(&self) -> bool;      // true only for Overloaded today
```

| Variant | `code()` | HTTP |
|---|---|---|
| `NotFound` | `not_found` | 404 |
| `Conflict` | `version_conflict` | 409 (+ `current_version`) |
| `DeploymentInProgress` | `deployment_in_progress` | 409 |
| `InvalidTransition` | `invalid_transition` | 409 |
| `Validation` | `validation` | 400 |
| `Unauthorized` | `forbidden` | 403 |
| `Unauthenticated` | `unauthenticated` | 401 |
| `Upstream` | `upstream` | 502 |
| `Audit` | `audit_violation` | 500 |
| `Overloaded` | `overloaded` | 503 + `Retry-After` |
| `Unsupported` | `unsupported` | 501 |
| `SchemaTooNew` | `schema_too_new` | 409 |
| `Storage` / `Internal` | `storage` / `internal` | 500, **detail withheld** |

  The code strings are the contract. Once shipped, a code is never renamed or
  reused for a different meaning — only appended. `FailureCode` in doc 14.1
  is the same vocabulary extended with deploy steps; doc 14's rule ("if 19.4
  names a code differently, 19.4 wins") resolves toward this table.

- `new:` `crates/sovereign/src/problem.rs`

```rust
#[derive(Serialize)]
pub struct Problem<'a> {
    pub r#type: String,          // https://sovereign.dev/errors/<code>
    pub title: &'static str,     // short, stable, from code()
    pub status: u16,
    pub detail: String,          // Display, or "internal error" for 500s
    pub instance: &'a str,       // request id
    pub code: &'static str,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<i64>,
}

pub fn problem_response(err: &AppError, request_id: &str) -> axum::response::Response
```

  The body is served as `application/problem+json`. For `Storage`/`Internal`
  the `detail` is the fixed string `"internal error"`; the full error is
  logged at `error!` with the request id. `Overloaded` sets `Retry-After` to
  `retry_after_secs`.

- `new:` `crates/sovereign/src/request_id.rs` — one middleware, outermost in
  the stack: generate `uuid::Uuid::new_v4().simple()` (the `uuid` crate is
  already a dependency, `Cargo.toml:74`), or accept an inbound `x-request-id`
  only when it is 8–64 bytes of `[A-Za-z0-9._-]` (anything else is replaced —
  an attacker-chosen id must not inject into logs). Insert it into the request
  extensions, echo it on the response, and add it as a field on the `TraceLayer`
  span via `make_span_with`.
- `new:` `crates/sovereign/src/api_json.rs` — `ApiJson<T>` extractor wrapping
  `axum::Json`; a `JsonRejection` becomes `AppError::Validation` →
  problem+json (`code=validation`). Used by the login and agent POST handlers;
  `webhook.rs` reads bytes itself and is unaffected.
- `modify:` `crates/sovereign/src/daemon.rs` — all 26 hand-rolled bodies are
  replaced by `problem_response`. `require_api_action` now constructs the error
  value (`AppError::Unauthenticated` / `Unauthorized` / `Storage`) instead of a
  string; the request id comes from the extensions. `.layer(from_fn(request_id::set))`
  is added as the outermost layer. `openapi.json` gains a `Problem` component
  and every error response references it (drift test at `daemon.rs:2399`).
- `modify:` `crates/sovereign/src/webhook.rs` — the two hand-rolled error
  bodies (`:440-448`) use `problem_response`; the webhook's success bodies are
  unchanged. GitHub ignores the body but honours `Retry-After`.
- `modify:` `crates/sovereign/src/exit.rs` — append-only:

```rust
Refused = 6,      // authentication/authorization failure
Unsupported = 7,  // the operation is unavailable on this build/host
```

  `pub fn for_error(e: &AppError) -> AppExit` maps `Unauthenticated` /
  `Unauthorized` → `Refused`, `Unsupported` → `Unsupported`, everything else →
  `Generic`. `Overloaded` deliberately stays `Generic` (1) with
  `"retryable": true` in JSON — the CLI does not talk to the daemon yet, and a
  new numeric code for a case the CLI cannot hit would be contract noise.
  Codes 0–5 are untouched; 6/7 are a deliberate extension, documented in
  `llms.txt`.
- `modify:` `crates/sovereign/src/commands*.rs` — the paths that report an
  `AppError` use `AppExit::for_error` instead of hard-coded `Generic`
  (mechanical; the compiler finds the sites because `err()` keeps its
  signature).
- `modify:` `crates/sovereign/llms.txt` — the error envelope, the code table,
  the exit-code table including 6/7.
- `new:` `crates/sovereign/tests/error_contract.rs`

**Sub-phases**

- **19.4a** — `code()`, `retryable()`, the three new variants, the unit tests
  that pin the mapping table. No wire change yet.
- **19.4b** — `problem.rs`, `request_id.rs`, `api_json.rs`; every daemon body
  and the auth middleware converted; OpenAPI updated.
- **19.4c** — webhook bodies, exit codes, `llms.txt`, `error_contract.rs`.

**Exit criteria.** `grep -rn 'json!({"error"' crates/sovereign/src` matches
only `problem.rs`; a missing token yields `401 unauthenticated`, a token
without the scope yields `403 forbidden` (**distinct codes**); a saturated
endpoint yields `503 application/problem+json` with `Retry-After`; every
response carries `x-request-id` equal to the `request_id` field of its log
line; a `Storage` failure's body contains no storage text; the code set equals
the committed list in `error_contract.rs` (a new code requires editing that
list, which is reviewed).

---

## 3. Phase 19.2 — An upgrade you can walk back

**Change.** Before `sqlx::migrate!` touches an existing database, the binary
writes a verified `VACUUM INTO` snapshot next to it. A migration that would
rebuild a table is rejected by a lint, not by review. A binary older than the
database names the version and refuses.

**Files**

- `new:` `crates/sovereign-storage-sqlite/src/pre_migrate.rs`

```rust
/// Snapshot the database iff it exists and is behind the head migration.
/// Returns the snapshot path, or None for a new/current/in-memory database.
pub(crate) async fn snapshot_if_needed(
    pool: &Pool<Sqlite>,
    db_path: &Path,
) -> Result<Option<PathBuf>, AppError>;

pub(crate) fn prune_snapshots(db_path: &Path, keep: usize) -> Result<usize, std::io::Error>;
```

  Logic, in order:

  1. Read `MAX(version)` from `_sqlx_migrations`; absent table or version ==
     head ⇒ `None` (a fresh database is not snapshotted).
  2. `version > head` ⇒ `AppError::SchemaTooNew` (19.4a). This replaces the
     opaque sqlx error the drill currently asserts on, and the message says
     *binary rollback is not schema rollback* and points at
     `SOVEREIGN_BACKUP_DIR`.
  3. Free space on the database volume ≥ `2 × db_file_len + 64 MiB`, else
     refuse with a message naming the required and available bytes.
  4. `VACUUM INTO '<db>.pre-migrate-v<version>-<unix>.db'` using the same
     path-validating helper the backup port uses (`lib.rs:804-890`; extracted
     to `pub(crate) async fn vacuum_into_pool(pool, &Path)` so both callers
     share it).
  5. Re-open the snapshot with a plain read-only connection and assert
     `PRAGMA integrity_check` returns `ok`. A snapshot that cannot be verified
     is deleted and the migration is refused.
  6. `SOVEREIGN_MIGRATE_SNAPSHOT=off` skips steps 3–5 for CI and diskless
     hosts; it is read once and logged at `warn!` when off. The default is
     **on**.

- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — `open` calls
  `pre_migrate::snapshot_if_needed(&pool, path)` after the pool is built and
  before `from_pool` (which keeps its raw-migrate behaviour for tests that
  seed first). After a successful migrate, `prune_snapshots(path, 2)` keeps
  the newest two and deletes older ones **matching the naming scheme only** —
  the database directory may hold backups and the DR staging area.
- `new:` `crates/sovereign-storage-sqlite/tests/migration_lint.rs` — scans
  `migrations/*.sql` after stripping `--` comments and rejects:
  `DROP TABLE`, `DROP COLUMN`, `ALTER TABLE … RENAME`, `PRAGMA foreign_keys`,
  and any `ALTER TABLE` that is not `ADD COLUMN`. Historical table rebuilds
  are pinned by name plus exact SHA-256 (`0005`, `0008`, `0015`, `0051`); the
  older foreign-key pragma occurrences (`0005`, `0008`, `0029`) have a separate
  digest allowlist. The actual head is 0062 and the historical gaps are pinned
  explicitly; migration history is not rewritten to simulate contiguity. The
  highest checked-in migration must equal the guarded head constant.
- `modify:` `crates/sovereign-storage-sqlite/tests/upgrade_drill.rs`
  - fixture list `[14, 20, 27]` becomes `[14, 20, 27, 29, head-1]`
    (`head-1` computed from the checked-in directory);
  - `pre_migrate_snapshot_is_taken_on_open`: open the 0029 fixture, assert the
    snapshot exists, opens, and still contains the seeded app/deployment/user;
  - `prune_keeps_the_newest_two`;
  - `snapshot_failure_refuses_the_migration` (`cfg(unix)`, read-only parent
    directory);
  - `a_newer_schema_is_refused_by_an_older_binary` asserts
    `AppError::SchemaTooNew { found: 9999, .. }` and the hint text.
- `modify:` `crates/sovereign/src/commands_doctor.rs` — one check: pre-migrate
  snapshots that exist but do not open are reported at `warn` severity with
  their paths.
- `modify:` `docs/` — `docs/operations.md` (or the closest runbook) gains the
  restore-from-snapshot procedure; the doc 10 restore path is referenced, not
  duplicated.

**Sub-phases**

- **19.2a** — extract `vacuum_into_pool`, add `SchemaTooNew` handling, snapshot
  on `open`, no pruning. Commit is behaviour-preserving on head databases.
- **19.2b** — space precheck, integrity check, prune, `SOVEREIGN_MIGRATE_SNAPSHOT`
  switch, drill tests.
- **19.2c** — migration lint + fixture matrix + doctor check.

**Exit criteria.** Opening a version-29 database creates exactly one
`<db>.pre-migrate-v29-*.db` before any migration runs, and that file opens with
all rows intact; a third open does not create a third snapshot; with the
directory read-only, `open` fails with a message naming the snapshot path and
the fix, and the database is left at version 29 (not half-migrated); a new
migration containing `DROP TABLE` fails `migration_lint`; the 0014/0020/0027/29
fixtures all reach head with no data loss.

---

## 4. Phase 19.3 — Backpressure that names the resource

**Change.** Admission is per route class, not one global counter; saturation
returns `503 overloaded` with `Retry-After`; the job queue has a ceiling; the
engine stops starting work below a disk watermark. The outbox cap stays doc
05's, but it returns the same `Overloaded` error.

**Files**

- `modify:` `crates/sovereign-core/src/error.rs` (from 19.4a) — add the
  mapping `sqlx::Error::PoolTimedOut | PoolClosed → AppError::Overloaded {
  capacity: "storage", retry_after_secs: 1 }`. A saturated pool is a 503, not
  a 500.
- `new:` `crates/sovereign/src/admission.rs`

```rust
pub struct AdmissionConfig {          // parsed once at startup, invalid = startup error
    operator: usize,                  // SOVEREIGN_ADMISSION_OPERATOR,   default 64
    webhook: usize,                   // SOVEREIGN_ADMISSION_WEBHOOK,    default 16
    mcp: usize,                       // SOVEREIGN_ADMISSION_MCP,        default 16
    auth_agent: usize,                // SOVEREIGN_ADMISSION_AUTH_AGENT, default 16
    streams: usize,                   // SOVEREIGN_ADMISSION_STREAMS,    default 8
    wait_ms: u64,                     // SOVEREIGN_ADMISSION_WAIT_MS,    default 250
    webhook_body_bytes: usize,        // SOVEREIGN_WEBHOOK_BODY_BYTES,   default 5 MiB
    api_body_bytes: usize,            // SOVEREIGN_API_BODY_BYTES,       default 4 MiB
}
```

  Each class is one `Semaphore`. A request `try_acquire`s; on failure it waits
  up to `wait_ms` (bounded queueing, so a burst of 20 absorbs rather than
  sheds) and then returns `AppError::Overloaded`. The permit is held for the
  life of the response **except** for streaming routes (`/logs/stream`,
  doc 16.2), which draw from the `streams` class so a long-lived SSE
  connection cannot starve the operator API. Rejections increment
  `sovereign_admission_rejected_total{class, reason}` (`reason` ∈
  `saturated`, closed).
- `modify:` `crates/sovereign/src/daemon.rs`
  - delete the global `ConcurrencyLimitLayer(64)` (`:168`);
  - class layers: operator routes + `/metrics` → `operator`; the public auth
    routes and agent routes → `auth_agent`; `/webhook/{app}` → `webhook`;
    `/mcp` (doc 17.2) → `mcp`;
  - route-layer body caps: webhook `webhook_body_bytes`, `/api/v1` handlers
    `api_body_bytes`, `/mcp` 1 MiB; the global 16 MiB layer stays as the outer
    ceiling. The 120 s timeout (`:164`) is unchanged.
  - A body-limit rejection keeps tower's `413` (the body was refused before
    any handler ran, so no problem body is promised; this is the one documented
    exception in `llms.txt`).
- `modify:` `crates/sovereign-storage-sqlite/src/jobs.rs` — `submit_job` adds
  an admission check inside its existing `write_tx` (`:344`):

```rust
// inside the transaction, before the INSERT
let live: i64 = sqlx::query_scalar(
    "SELECT COUNT(*) FROM job WHERE state IN ('queued','running')",
).fetch_one(&mut *tx).await?;
if live >= self.max_live_jobs {
    return Err(AppError::Overloaded { capacity: "jobs", retry_after_secs: 5 });
}
```

  `max_live_jobs` is `SOVEREIGN_MAX_LIVE_JOBS` (default 1000), read once when
  the state is constructed (the Docker adapter already reads its configuration
  from the environment, so this is the established adapter pattern). The count
  is O(queue) on an indexed state column against a queue bounded by the cap,
  so it stays cheap. Per-scope liveness is already bounded by
  `uq_job_live_scope` (I3) — this is the global ceiling.
- `new:` `crates/sovereign-core/src/use_cases/disk.rs` — `pub fn free_mb(path:
  &Path) -> Option<u64>` (`nix::sys::statvfs` on Unix; `None` on non-Unix).
  One implementation, two consumers: `/readyz` (doc 13.1) and the engine.
- `modify:` `crates/sovereign-core/src/use_cases/orchestrator.rs`
  - `EngineConfig.min_free_mb: u64` (default 512) and `EngineConfig.max_queued`
    is **not** added here — the queue cap is the adapter's (above), because
    submission does not pass through the engine;
  - `TickReport.disk_low` and `EngineStatus::disk_low()`;
  - in `tick`, after the stall check, `if free_mb(db_dir) < min_free_mb`:
    skip `materialize`/`fill_pool`, still `reap`/`enforce_leases`/`sweep`
    (recording what already happened is not an effect), and report
    `disk_low = true`. The statvfs call runs at most once per tick.
- `modify:` `crates/sovereign/src/daemon.rs` — `/readyz` uses `disk::free_mb`
  (replacing doc 13.1's inline call) and adds the engine's `disk_low` as
  reason `disk`.
- `modify:` `crates/sovereign/src/commands_daemon.rs` — `EngineConfig::default()`
  (`:325`) becomes env-tunable for the crash matrix and real deployments:
  `SOVEREIGN_ENGINE_TICK_MS`, `SOVEREIGN_ENGINE_LEASE_SECS`,
  `SOVEREIGN_ENGINE_MAX_CONCURRENT`, `SOVEREIGN_ENGINE_MIN_FREE_MB`. An
  unparseable value is a startup error naming the variable — never a silent
  default.
- `modify:` `crates/sovereign/src/commands_*.rs` — `Overloaded` renders as
  `error: overloaded (<capacity>); retry in Ns` and exits `Generic` (1) with
  `retryable: true` in JSON.
- Doc 05 contract (no code here): the outbox refuses an insert when pending >
  `SOVEREIGN_OUTBOX_MAX_PENDING` and returns the same `Overloaded { capacity:
  "outbox" }`; the policy is **drop-new**, never drop-oldest.

**Sub-phases**

- **19.3a** — `Overloaded` + pool mapping + queue cap + tests.
- **19.3b** — admission layer + per-class caps + body caps + metrics;
  remove the global concurrency layer.
- **19.3c** — disk watermark + `/readyz` reason + engine env overrides.

**Exit criteria.** With the webhook class capped at 16 and a handler held open,
100 concurrent posts put 16 in flight and the rest receive
`503 application/problem+json` with `Retry-After`, while `/dashboard` still
answers 200; a job submission with the live queue at its cap returns
`overloaded (jobs)` before any insert; with `SOVEREIGN_ENGINE_MIN_FREE_MB=u64::MAX`
the engine starts no new work, `/readyz` reports `reasons:["disk"]`, and
already-running work still settles; a `PoolTimedOut` produces a 503, not a 500.

---

## 5. Phase 19.1 — Kill it at the worst moment

**Change.** The binary gains compile-out fault points at every effect boundary;
a test-only mock runtime records effects to a durable log; an unprivileged
Linux test spawns the real daemon, waits for a point, `SIGKILL`s it, restarts,
and asserts the invariants hold across the death. Deploy adopts an existing
canonical container instead of creating a second one.

**Files**

- `new:` `crates/sovereign-faults/Cargo.toml`, `src/lib.rs` — no dependencies,
  always compiled, a no-op unless its `fault-injection` feature is on:

```rust
pub const DEPLOY_AFTER_LEASE: &str = "deploy.after_lease";
pub const DEPLOY_AFTER_CREATE: &str = "deploy.after_container_create";
pub const DEPLOY_AFTER_HEALTH: &str = "deploy.after_health";
pub const DEPLOY_AFTER_ROUTE_PUSH: &str = "deploy.after_route_push";
pub const DEPLOY_AFTER_SETTLE: &str = "deploy.after_settle";
pub const ROLLBACK_AFTER_STOP: &str = "rollback.after_stop";
pub const ROLLBACK_AFTER_POINTER: &str = "rollback.after_pointer";
pub const WEBHOOK_AFTER_INBOX: &str = "webhook.after_inbox_insert";
pub const JOB_AFTER_CHECKPOINT: &str = "job.after_checkpoint";
pub const BACKUP_AFTER_SNAPSHOT: &str = "backup.after_snapshot";

/// `SOVEREIGN_FAULT_AT=point[,point=pause:<ms>][,point=crash]`
pub fn at(point: &'static str);
```

  On a `pause` hit the function writes `fault: <point> paused` to stderr,
  flushes, and sleeps (`ms`, default 60 000). `crash` calls
  `std::process::abort()`. The plan is parsed once into a `OnceLock`. Without
  the feature, `at` is `#[inline(always)]` and empty — the call sites are
  unconditional, so instrumentation cannot drift from production code.

- Points and what each proves:

| Point | Call site | Proves |
|---|---|---|
| `deploy.after_lease` | `use_cases/deploy.rs` after the lease is held | a restart reclaims the lease exactly once |
| `deploy.after_container_create` | `deploy.rs:283-288` | a resumed deploy **adopts** the container, it does not create a second |
| `deploy.after_health` | after the `Healthy` transition, `deploy.rs:388-393` | a resumed deploy does not re-run the probe loop |
| `deploy.after_route_push` | after `post_healthy_url`, `deploy.rs:410-429` | the reconciler converges a route the dead process pushed |
| `deploy.after_settle` | after the terminal deployment write | the lease is released on the next tick, not left to TTL |
| `rollback.after_stop` / `after_pointer` | `use_cases/rollback.rs:218-224` and the pointer write | a half-rollback is finished, not restarted from the top |
| `webhook.after_inbox_insert` | doc 03's inbox writer | the inbox row is the durable trigger; no effects precede it |
| `job.after_checkpoint` | `orchestrator.rs:280` | progress survives; no completed step re-runs |
| `backup.after_snapshot` | `use_cases/backup.rs:198-268` | a killed backup leaves no completed record |

- `modify:` `crates/sovereign-core/Cargo.toml` — `sovereign-faults` dependency;
  feature `fault-injection = ["sovereign-faults/fault-injection"]`.
- `modify:` `crates/sovereign/Cargo.toml` — feature
  `fault-injection = ["sovereign-core/fault-injection"]`. Off by default; the
  release profile (`Cargo.toml:91-97`) and `cargo dist` never enable it.
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — one default method:

```rust
/// Find a container by its canonical name (`ports::container_name`).
/// Default: none. Docker inspects by name; native/systemd have no
/// containers; the mock reads its effect log.
async fn find_container(&self, _name: &str) -> Result<Option<String>, AppError> {
    Ok(None)
}
```

  A default keeps all five implementors compiling untouched; the Docker
  adapter implements it and treats a name conflict on create as "adopt the
  existing id".
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — `find_container`
  via `inspect_container`; `create_container` maps a 409 name conflict to the
  existing container id.
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — before
  `create_container`, `find_container(&container_name)`; on a hit, log
  `adopted existing container` and continue from step 4b with that id. The
  effect is now idempotent by construction: the container name is canonical
  (`ports::container_name`, single source).
- `new:` `crates/sovereign/src/runtime_mock.rs` — `#[cfg(feature =
  "fault-injection")]` `MockRuntime`:
  - every call appends one JSON line to `$SOVEREIGN_MOCK_EFFECTS` and
    `sync_all`s before returning (`{"op":"create","container":"…"}`);
  - `container_host_port` returns `$SOVEREIGN_MOCK_HOST_PORT`;
  - `find_container` answers from the log; `pull_image` returns a pinned
    digest; stop/remove are recorded, not simulated.
- `modify:` `crates/sovereign/src/connect.rs` — `connect_runtime() ->
  Result<Arc<dyn RuntimePort>, AppError>`: the mock when the feature is on and
  `SOVEREIGN_RUNTIME=mock`; otherwise the Docker adapter as today. The three
  construction sites (`commands_deploy.rs:135`, `commands_logs.rs:73`,
  `webhook.rs:719`) use it.
- `new:` `crates/sovereign/tests/crash_matrix.rs` (`#![cfg(unix)]`) — helpers:
  a spawner that runs the real binary with a temp `SOVEREIGN_HOME`, captures
  stderr, waits for `fault: … paused` (30 s timeout), and `SIGKILL`s the child;
  an effect-log reader. Every test starts the first daemon with
  `SOVEREIGN_ENGINE_TICK_MS=100`, `SOVEREIGN_ENGINE_LEASE_SECS=1` (19.3) and a
  local HTTP listener answering `200 ok` on `SOVEREIGN_MOCK_HOST_PORT`:

| Test | Assertion |
|---|---|
| `kill_after_lease_recovers_once` | daemon 2 reclaims; deployment reaches a terminal state; job settled exactly once |
| `kill_after_create_adopts` | the effect log has **one** `create` across both daemons |
| `kill_after_health_no_reprobe` | no `create` and no second deployment row after resume |
| `kill_after_settle_releases_lease` | a subsequent deploy for the same app is accepted immediately |
| `kill_after_checkpoint_does_not_repeat_step` | the mock log shows no effect for a step the checkpoint marks complete |
| `kill_during_backup_leaves_no_complete` | no `completed` backup row; the temp file is not referenced |
| `fault_plan_is_inert_without_feature` | a build without the feature ignores `SOVEREIGN_FAULT_AT` (asserted by a `cargo run` of `sovereign status`) |

- `modify:` `.github/workflows/ci.yml` — job `crash-matrix`:
  `cargo test -p sovereign --features fault-injection --test crash_matrix --
  --test-threads=1` on `ubuntu-latest`, no Docker, 10-minute timeout.
- Rollback's effect log: the mock's `stop`/`remove` ops are how
  `rollback.after_stop` proves the second half is finished rather than
  repeated.

**Sub-phases**

- **19.1a** — `sovereign-faults` crate + the ten call sites + `find_container`
  (defaults only, Docker implementation) + deploy adoption. No test harness
  yet; `cargo test --workspace` unchanged.
- **19.1b** — planned test-only mock runtime + `connect_runtime` + engine env
  knobs. Engine env knobs exist; the mock runtime and effect journal remain
  pending.
- **19.1c** — planned `crash_matrix.rs` daemon kill/restart suite. A focused
  child-process fault-abort test exists, but the real recovery matrix remains
  pending and G5 cannot close.

**Exit criteria.** Every point in the table is hit by at least one test;
`kill_after_create_adopts` shows exactly one `create` in the effect log across
the death; every recovered deployment ends in a terminal state with exactly one
settlement audit row; the crash job runs in CI without Docker; a release build
contains no fault plan (the feature is off and the mock module is not
compiled).

---

## 6. Test family T21

| Test | Asserts |
|---|---|
| `error_codes_are_unique_and_snake_case` | the closed mapping table is a bijection onto distinct codes |
| `error_code_set_is_append_only` | the committed list matches `code()` for every variant |
| `internal_errors_leak_nothing` | `Storage`/`Internal` responses carry `detail: "internal error"` and the full text only in logs |
| `problem_json_content_type_and_fields` | `application/problem+json`, `type/title/status/detail/instance/code` present |
| `status_mapping_is_total` | every variant maps to its documented status; `Overloaded` sets `Retry-After` |
| `auth_failures_have_distinct_codes` | 401 `unauthenticated` ≠ 403 `forbidden` |
| `request_id_is_generated_and_echoed` | missing header ⇒ generated; response header == span field |
| `request_id_rejects_injection` | CR/LF/overlong inbound ids are replaced, not echoed |
| `json_rejection_is_a_problem` | a malformed login body yields `code=validation`, not axum's text/plain |
| `no_hand_rolled_error_bodies` | source scan: `json!({"error"` only in `problem.rs` |
| `exit_code_refused_and_unsupported` | 6 and 7 are produced; 0–5 unchanged |
| `pre_migrate_snapshot_is_taken_on_open` | version-29 fixture ⇒ exactly one snapshot with all rows |
| `prune_keeps_the_newest_two` | a third open leaves two `pre-migrate-*` files |
| `snapshot_failure_refuses_the_migration` | read-only directory ⇒ refuse, database still at 29 |
| `snapshot_integrity_check_rejects_a_corrupt_copy` | a truncated snapshot is deleted and the open fails |
| `migration_lint_rejects_drop` | `DROP TABLE`/`RENAME`/`foreign_keys` fail; `ADD COLUMN` passes |
| `migration_lint_allowlist_is_exact` | exactly 0005/0008/0015, versions contiguous |
| `upgrade_matrix_reaches_head` | fixtures 14/20/27/29/head-1 → head, no data loss, FK ok |
| `schema_too_new_names_the_version` | `SchemaTooNew { found: 9999 }`, message includes the hint |
| `pool_timeout_is_overloaded` | `PoolTimedOut` ⇒ 503 `overloaded`, not 500 |
| `queue_cap_refuses_before_insert` | live queue at cap ⇒ no new row, `overloaded (jobs)` |
| `admission_is_per_class` | a webhook flood leaves `/dashboard` at 200 |
| `streaming_route_does_not_starve_operator` | an open SSE stream consumes the `streams` class only |
| `disk_watermark_pauses_starts_but_not_settles` | no new claims; in-flight work still settles; `/readyz` says `disk` |
| `kill_after_lease_recovers_once` | see 19.1 table |
| `kill_after_create_adopts` | exactly one container create across the crash |
| `kill_after_settle_releases_lease` | the next deploy is accepted without waiting for TTL |
| `kill_after_checkpoint_does_not_repeat_step` | no repeated effect for a checkpointed step |
| `fault_plan_is_inert_without_feature` | default build ignores `SOVEREIGN_FAULT_AT` |

Cross-cutting: every row above runs in `cargo test --workspace` except the
`kill_*` rows, which run in the `crash-matrix` job.

---

## 7. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 19.4a | codes + variants + mapping | docs 14–18 reference 19.4 by number; it must be the first thing that lands so `Overloaded`/`SchemaTooNew` exist for 19.3/19.2 |
| 19.2a–b | snapshot on open + prune | protects every migration after 0029, which docs 02–18 all add; independent of 19.3/19.1 |
| 19.2c | migration lint + fixture matrix | cheap, and it is the gate for every later migration file |
| 19.4b–c | problem+json, request id, webhook, exit codes | makes the wire contract real; 14.4 then only adds the CLI renderer |
| 19.3a | pool + queue overloading | needs 19.4a's variant; unblocks doc 05's outbox cap contract |
| 19.3b–c | HTTP admission + disk watermark | operator-facing; needs a daemon route class table that doc 17's `/mcp` joins |
| 19.1a | fault points + container adoption | independent of the wire changes; the adoption path is a real bug fix on its own |
| 19.1b–c | mock runtime + kill matrix | needs doc 01's deploy-as-job and 19.3's env knobs to run fast |

If doc 01 lands late, 19.1a can still ship: `find_container` adoption is
correct on today's inline deploy and removes a class of orphans even without
the matrix.
