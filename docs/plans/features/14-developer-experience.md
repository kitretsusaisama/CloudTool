# 14 — Developer experience: failures that explain themselves, a loop that is fast

**Features:** F18 (developer experience).
**Test family:** T16.
**Gate:** G4.
**Depends on:** doc 01 (deploy is a job with checkpoints), doc 19 (the error
taxonomy this document shapes its failures for).

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| Deploy failure record | one free-text column, `deployment.error`, written from the health probe's last error | `domain/deployment.rs:135`; `use_cases/deploy.rs:364-380` |
| Deploy failure output | `deploy failed: upstream: <text>`; a failed deployment prints `error: <text>` | `commands_deploy.rs:248`; `commands_deployment.rs:179-181` |
| Step information | `job.checkpoint_json` carries durable step progress; `job status --verbose` prints it | `domain/job.rs:303-309`, `:436`; `commands_job.rs` |
| Failure classification | `job.error_class` has five values (`retryable`, `permanent`, `ambiguous`, `compensatable`, `needs_operator`) | `domain/job.rs:202-213` |
| Deployment ↔ job link | **none.** `deployment` has no `job_id`; nothing joins the domain record to its execution record | `0001_init.sql:33-46`; `domain/deployment.rs:121-151` |
| `deploy --watch` | absent; `--wait` is a bool that blocks and prints only the final outcome | `cli.rs:146-148`; `commands_deploy.rs:200-249` |
| `--dry-run` | global; a mutating command prints a prose intent, not the request it would send | `commands.rs:100-140` |
| `sovereign explain` | absent | no subcommand in `cli.rs:84-300` |
| Local dev loop | absent. `init` knows each framework's `port`, `health_path` and `run_cmd`, and nothing runs them | `commands_init.rs:1234-1302` |
| Local secrets | `secret set/list/rotate` only; no way to run a process with an app's secrets injected | `cli.rs:653-675` |
| Test runner | `cargo test --workspace`; **1,184** test functions; no nextest, no sharding, no per-test timeout | `ci.yml:79-80` |
| Lint setup | `cargo install --locked cargo-deny` and `cargo install --locked cargo-audit` **built from source on every run** | `ci.yml:36-40` |
| Upgrade drill | already a CI job over 0014/0020/head fixtures | `ci.yml:118-141` |
| Dev profile | `line-tables-only` debug, incremental, deps at `opt-level = 0` — already tuned for link time | `Cargo.toml:108-120` |
| Contributor guide | **none** (`CONTRIBUTING.md` absent); `persona-rust.md:344` already recommends nextest | repo root |

### What is actually wrong

1. **The most expensive failure in the product is a one-line string.**
   `upstream: container did not become healthy` does not say which step failed,
   what the probe actually saw, what is still running, or what to do. The
   engine already knows the step (`started`, `healthy`, `promoted` — doc 01
   §01.2.2); the deployment row cannot.
2. **The domain record and the execution record are unlinked.** "Why did this
   deployment fail?" requires guessing which job belongs to it from timestamps
   and app scope. Every explainability feature starts with a `job_id` column.
3. **The local loop is `docker deploy` or nothing.** The framework registry
   already encodes how to run each app; a contributor's inner loop should not
   require a daemon, Docker, and a 30 s health budget to discover a syntax
   error.
4. **CI spends more time installing tools than running tests,** and a failing
   test does not say which crate or which class of failure. The repository's own
   persona note asks for nextest; the workflow does not use it.

---

## 2. Phase 14.1 — A failure is a report, not a string

**Change.** Every failed deploy step writes a structured `FailureReport`: which
step, which stable code, which class, what was observed, what the operator
should do, and which job/deployment produced it. `sovereign explain` reads it.

**Files**

- `new:` `crates/sovereign-core/src/domain/failure.rs`

```rust
pub struct FailureReport {
    pub step: DeployStep,          // resolved | built | started | healthy | promoted
    pub code: FailureCode,         // closed set, below
    pub class: ErrorClass,         // domain/job.rs:202
    pub message: String,           // what was observed, operator-safe
    pub hint: Option<String>,      // one actionable next step
    pub upstream: Option<String>,  // provider error, truncated, secret-redacted
}

pub enum DeployStep { Resolved, Built, Started, Healthy, Promoted }

pub enum FailureCode {
    ConfigInvalid, ImagePullFailed, BuildFailed, PortUnavailable,
    ContainerStartFailed, HealthTimeout, HealthStatus, RoutePushFailed,
    CredentialRejected, UpstreamUnreachable, Unknown,
}
```

  `FailureReport` serialises to snake_case and is what `deployment.failure_json`
  holds. `FailureCode` and doc 19's API `code` strings are the **same**
  vocabulary: 19.4 owns the wire list; this document owns the deploy subset and
  must not grow a parallel enum. If 19.4 names a code differently, 19.4 wins.

- `new:` `crates/sovereign-storage-sqlite/migrations/0039_failure_report.sql`

```sql
ALTER TABLE deployment ADD COLUMN job_id BLOB REFERENCES job(id) ON DELETE SET NULL;
ALTER TABLE deployment ADD COLUMN failure_json TEXT
    CHECK (failure_json IS NULL OR json_valid(failure_json));
CREATE INDEX IF NOT EXISTS idx_deployment_job ON deployment(job_id);
```

  Additive only. `deployment.error` stays and keeps being written with
  `failure_json.message`, so every existing reader (`commands_deployment.rs`,
  the TUI, the HTTP DTO) keeps working while the new field is adopted.

- `modify:` `crates/sovereign-core/src/domain/deployment.rs` — `Deployment`
  gains `job_id: Option<JobId>` and `failure: Option<FailureReport>` (mapped
  from `failure_json` in the storage adapter, not parsed ad hoc in the CLI).
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — each checkpoint
  records the deployment's `job_id` on first write; `record_failure` builds a
  `FailureReport` at the step that failed instead of passing a raw string.
  `DEFAULT_HEALTH_TIMEOUT` stays the budget; the report carries the last probe
  error and the probe URL (`127.0.0.1:<port><health_path>`) so "connection
  refused" and "http 404 on /healthz" are distinguishable.
- `modify:` `crates/sovereign-storage-sqlite/src/deployment.rs` — persist
  `failure_json` and `job_id` in the deployment row; a
  `Deployment` read parses `failure_json` into the domain type, failing the
  read loudly on malformed JSON rather than silently dropping it.
- `modify:` `crates/sovereign/src/commands_deployment.rs` — text output prints
  `step`, `code`, `message`, and `hint` (when present); `--json` carries the
  full report. The raw `error:` line disappears from the default view but
  remains in JSON for compatibility.
- `new:` `crates/sovereign/src/commands_explain.rs`

```
sovereign explain <deployment-id | job-id> [--json]
```

  Accepts either id (a job id resolves to its deployment, a deployment id to
  its job), prints the report plus the terminal state of both records, and
  exits 0 when a report exists, `AppExit::Usage` (2) when the id is unknown.
  It is a read-only command and runs under `--dry-run` (it mutates nothing).
- `modify:` `crates/sovereign/src/cli.rs` — add `Explain { id: String, json }`
  and wire it in `commands.rs`'s dispatch and `dry_run_plan` (read-only).
- `modify:` `crates/sovereign/openapi.json` — `deployment` schema gains
  `job_id` and `failure`; the drift test at `daemon.rs:2399` enforces it.
- `modify:` `crates/sovereign/src/commands_deploy.rs` — `--watch`: after
  submitting, poll the job's checkpoint and print one line per new step with
  elapsed time (`resolved 0.0s`, `built 2.1s`, `started 3.4s`, …), then the
  final state and URL. `--wait` keeps its current meaning (final outcome only).
  `--watch` and `--wait` are mutually exclusive in clap.

**Sub-phases**

- **14.1a** — migration + storage/domain fields; every existing construction
  site compiles with `None`; no behaviour change. Commit is read-only.
- **14.1b** — deploy writes reports at each step; `commands_deployment` prints
  them. Regression: a failed health probe produces `step=healthy`,
  `code=health_timeout|health_status`, `class=retryable` for a timeout and
  `class=permanent` for a 404 on a configured path.
- **14.1c** — `sovereign explain` + `deploy --watch`.

**Exit criteria.** A deploy whose app returns 404 at `health_path` prints
`step: healthy`, `code: health_status`, `message: http 404`, and a hint naming
`app.yaml`'s `health_path`; the same data is visible from `sovereign explain`
using only the deployment id; `deployment.job_id` is non-null for every deploy
submitted through the job engine and null for pre-0039 rows (the migration must
not invent a link).

---

## 3. Phase 14.2 — `sovereign dev`: the inner loop without a daemon

**Change.** `sovereign dev` runs the app from its own `app.yaml` on the
developer's machine, with the app's secrets injected, and restarts on change.
It never talks to Docker, Caddy, or the daemon.

**Files**

- `new:` `crates/sovereign/src/commands_dev.rs`

```
sovereign dev [--port <u16>] [--no-secrets] [--no-build] [--no-watch]
              [--cmd "<command>"] [-- <args>…]
```

  Behaviour:

  1. Parse `./app.yaml` with the existing `AppConfig` parser
     (`app_yaml.rs:41-…`, `deny_unknown_fields`). A malformed file fails here,
     in milliseconds, with the validator's message — not after a build.
  2. Resolve the command: `--cmd` if given, else `app.yaml`'s `run_cmd`, else
     the framework registry's `run_cmd` (`commands_init.rs:1234-1302`), else a
     usage error naming `--cmd`.
  3. Environment: `HOST=127.0.0.1`, `PORT=<app.yaml port or --port>`,
     `SOVEREIGN_DEV=1`, plus the app's secrets when the app is registered and
     `--no-secrets` is absent. Secrets come from `env_for_deploy`
     (`use_cases/secret.rs`) through the unlocked master key; values are never
     written to disk and are redacted from any echoed command line. If the
     vault is locked, the command still runs, prints one warning naming
     `sovereign login`, and says the environment is incomplete.
  4. Build: run `build_cmd` once unless `--no-build` (the command is optional;
     a missing one is not an error).
  5. Start the child in its own process group; pipe stdout/stderr through the
     existing output layer (no new logging stack).
  6. Watch the working tree with `notify` (debounced 300 ms), ignoring
     `.git/`, `target/`, `node_modules/`, `.venv/`, `dist/`, `.next/`. On a
     change: stop the child (SIGTERM, 5 s grace, then SIGKILL on Unix;
     `Child::kill` on Windows), rebuild, restart. `--no-watch` hands the loop to
     the framework's own reloader (`next dev`, `uvicorn --reload`).
  7. On Ctrl+C: stop the child, print the last health probe result if one was
     taken, exit 0. A child that exits non-zero before Ctrl+C exits with
     `AppExit::Generic` (1) and prints the report-style hint (`is port 3000
     already in use?` when the child's stderr contains `EADDRINUSE`).
- `modify:` `crates/sovereign/cli.rs` — `Dev { … }` variant; `commands.rs`
  dispatch; `--dry-run` prints the resolved command, environment **keys only**
  (never values), and the watch roots.
- `modify:` `crates/sovereign/Cargo.toml` — `notify = "7"` (workspace-level
  dependency declaration, one version for the workspace). No other new
  dependency.
- `modify:` `crates/sovereign/llms.txt` — document `dev` as "run locally,
  no daemon".

**Sub-phases**

- **14.2a** — command resolution + child lifecycle + health probe, no watcher.
- **14.2b** — secret injection + redaction test.
- **14.2c** — watcher + restart, including the "child refuses to die" path.

**Exit criteria.** `sovereign dev` in a fresh FastAPI scaffold serves the
health path within 5 s with no Docker daemon running; editing a Python file
restarts the child exactly once (not once per editor temp file); the process
tree contains no orphan after Ctrl+C and after a forced kill of `sovereign`
itself (the child is in the same process group and receives SIGTERM).

---

## 4. Phase 14.3 — A contributor loop that is measured

**Change.** The test suite gets a runner with per-test timeouts and sharding;
the workflow stops compiling its own tools; a single script reproduces CI
locally; the upgrade drill is part of the default gate (it already is — this
keeps it that way).

**Files**

- `new:` `.config/nextest.toml`

```toml
[profile.default]
retries = 0
slow-timeout = { period = "60s", terminate-after = 3 }   # 3 min hard cap
fail-fast = false

[profile.quick]
inherits = "default"
fail-fast = true
default-filter = "not (test(/docker/) | test(/runtime_e2e/))"
```

  Profiles are named, not magic: `quick` is the inner loop (skips the tests
  that need a Docker daemon), `default` is CI-parity.
- `new:` `scripts/dev-check.sh` — `cargo fmt --check`, `cargo clippy -p
  <changed crates> --all-targets -- -D warnings`, `cargo nextest run
  --profile quick`, and (when `--full`) the storage coverage gate. It prints
  the wall-clock of each step; no step is allowed to be silent for the reason
  "it was slow".
- `modify:` `crates/sovereign/Cargo.toml` (workspace `[dev-dependencies]` is
  not needed) — nothing; nextest is a runner, not a dependency.
- `modify:` `.github/workflows/ci.yml`
  - replace `cargo install --locked cargo-deny` / `cargo-audit` with
    `taiki-e/install-action@v2` (`tool: cargo-deny,cargo-audit`), which
    downloads prebuilt binaries;
  - add `taiki-e/install-action@nextest`, then run `cargo nextest run
    --workspace --profile default --partition count:${{ matrix.shard }}/4`
    with `matrix.shard: [1,2,3,4]`; keep one `cargo test --workspace` job
    (non-sharded) so the plan does not depend on partition balance;
  - keep `upgrade-drill` exactly as it is; add a comment that it is the
    canonical upgrade gate and must not be folded into the sharded job;
  - add a job `dev-loop` that runs `scripts/dev-check.sh --full` on Linux with
    the storage coverage gate.
- `new:` `CONTRIBUTING.md` — the commands, the profiles, the "one sub-phase per
  commit" rule, and the invariant checklist from the plan README §9. It links
  the feature docs rather than restating them. (`persona-rust.md` already
  recommends nextest; this makes the workflow match the recommendation.)
- `modify:` `README.md` — the "Development" section points at
  `CONTRIBUTING.md` and stops duplicating build commands.

**Exit criteria.** On a clean CI cache, `lint` no longer spends time compiling
`cargo-deny`/`cargo-audit`; a hung test is terminated by the 3-minute cap and
reported by name; `scripts/dev-check.sh` exits non-zero on a formatting error
and prints each step's duration; the sharded and unsharded jobs agree on the
pass/fail set (a test that only fails in one shard is a test-isolation bug, and
nextest's process-per-test model is what exposes it).

---

## 5. Phase 14.4 — The CLI is a client of the same contract

**Change.** The CLI's machine output and the daemon's HTTP errors are the same
envelope, and `--dry-run` prints the request the API would receive rather than
a sentence about it. The taxonomy itself is doc 19.4; this phase adopts it.

**Files**

- `modify:` `crates/sovereign/src/output.rs` — the error envelope for
  `--json` becomes

```json
{"error": {"code": "health_status", "message": "…", "hint": "…",
           "instance": "<deployment-or-job-id>", "retryable": false}}
```

  The text renderer prints `error: <message>` and `hint: <hint>` on its own
  line. `AppError` → `code` mapping lives in one function shared with the
  daemon's RFC 9457 layer (doc 19.4), so the CLI cannot drift.
- `modify:` `crates/sovereign/src/commands.rs` — `dry_run_plan` for a mutating
  command prints the canonical request: `{"method": "POST", "path":
  "/api/v1/apps/:app/deploy", "body": {…}}`, built from the same struct the
  command would submit. No prose, no secrets (secret references only). A
  command without a canonical request (a local file operation) keeps its prose
  and says `"transport": "local"`.
- `modify:` `crates/sovereign/src/daemon.rs` — one `problem_response(AppError)`
  helper used by every handler; the existing ad-hoc `Json(json!({"error": …}))`
  bodies are deleted. A grep test fails on a new hand-rolled error body (see
  doc 19.4's test; this phase adds the CLI half).
- `modify:` `crates/sovereign/src/commands_validate.rs` — reports use the same
  `code`/`hint` shape (`app_yaml.invalid_field`), so `init`, `validate`, and
  `deploy` fail in one vocabulary.
- `new:` `crates/sovereign/tests/cli_docs.rs` — every clap subcommand path
  appears in `llms.txt`; every mutating command is handled by
  `dry_run_plan` with either a canonical request or an explicit `local`
  transport. The test's command list comes from `Cmd::command()`, so a new
  command fails until it is documented.

**Exit criteria.** `sovereign deploy --dry-run --json` prints a request body
that validates against the OpenAPI schema for `POST /apps/{app}/deploy`;
`daemon.rs` has zero remaining `Json(json!({"error"` literals;
`cli_docs.rs` fails when a command is added without a `llms.txt` entry.

---

## 6. Test family T16

| Test | Asserts |
|---|---|
| `failure_report_names_step_and_code` | a 404 health path yields `healthy`/`health_status`; a timeout yields `healthy`/`health_timeout` |
| `failure_report_class_matches_retry_policy` | a timeout is `retryable`; a malformed config is `permanent`; a lost mid-swap connection is `ambiguous` |
| `deployment_and_job_are_linked` | `job_id` is written once and survives reload; pre-0039 rows read with `None` |
| `explain_accepts_either_id` | deployment id and job id resolve to the same report |
| `explain_unknown_id_is_a_usage_error` | exit 2, JSON envelope has `code=not_found` |
| `deploy_watch_prints_each_checkpoint_once` | one line per step, in order, elapsed monotonic |
| `dev_starts_without_docker` | child serves `health_path`; no Docker call is made |
| `dev_injects_secrets_without_writing_them` | child sees the value; `--dry-run` shows keys only; log output contains no value |
| `dev_restarts_once_per_change` | one debounced restart for three rapid writes |
| `dev_kills_the_child_on_ctrl_c` | no orphan after SIGINT to the parent |
| `dry_run_is_a_canonical_request` | the printed body validates against the OpenAPI operation |
| `error_envelope_is_shared` | CLI JSON and HTTP problem+json carry the same `code` for the same failure |
| `llms_txt_covers_every_command` | clap command set ⊆ documented set |
| `nextest_quick_skips_engine_tests` | the quick profile filter excludes `docker`/`runtime_e2e` |

---

## 7. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 14.1a | migration + link + report type | every later failure surface needs the column |
| 14.1b | deploy writes reports | makes `explain` possible |
| 14.1c | `explain` + `--watch` | the observable half of 14.1 |
| 14.3 | nextest + CI + contributor doc | cheap, independent, unblocks review of everything after |
| 14.2a–c | `dev` command | depends on nothing in 14.1; order only because 14.1 is the higher-value pain |
| 14.4 | shared envelope + dry-run request | consumes doc 19.4; last so it does not churn output twice |

14.3 can land first if CI time is the more urgent pain; nothing in 14.1 or 14.2
depends on it.
