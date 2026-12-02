# 16 — App logs and exec: one runtime contract, and a redaction boundary

**Features:** F20 (app logs and exec).
**Test family:** T18 (log/exec contract, redaction, remote bounds).
**Gate:** G4.
**Depends on:** doc 08 (isolation; the container a log target resolves to),
doc 11 (the `agent_command` ledger for remote hosts), doc 14 (output
envelope), doc 19 (typed errors: the `unsupported` code and 403 mapping).

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| `RuntimePort` | documents "log streaming" as its responsibility; **has no log method** | `ports/runtime.rs:3-5` vs `:133-189` |
| Docker log streaming | implemented **on the concrete adapter only** | `runtime-docker/src/lib.rs:114-140` |
| `sovereign logs` | imports the **concrete** `DockerRuntime` and calls `.logs()` directly, bypassing the port | `commands_logs.rs:10`, `:73`, `:83` |
| Native logs | the module comment claims `journalctl`; the file contains no `journalctl` call | `commands_logs.rs:4`; repo-wide grep |
| Native app + `logs` | tries to connect Docker first, so a native app's logs fail with "cannot connect to docker" | `commands_logs.rs:73-80` |
| Log flags | `--tail`, `--follow` only; no `--since`, `--grep`, `--json`, no timestamps | `cli.rs:176-185` |
| `exec` | **absent** — no CLI command, no port method, no HTTP route | repo-wide grep |
| HTTP logs/exec | **absent** | `daemon.rs:100-155` route list |
| Secret redaction | comment-level only ("redacted") — no helper, no test | `domain/job.rs:305-308`; `ports/jobs.rs:87` |
| RBAC | no `AppLogs` / `AppExec` actions | `rbac.rs:23-49` |
| Audit | no exec family; `AuditKind` has eleven variants | `domain/audit.rs:14-42` |
| `RuntimePort` implementors | five (Docker + four test doubles) | `runtime-docker`, `state.rs:60`, three integration test doubles |
| Remote logs | no path; the agent has no command loop yet | doc 11 §11.4 |

### What is actually wrong

1. **The port is a fiction.** The use case's doc comment names log streaming as
   a port responsibility; the trait has no such method, and the only caller
   imports the Docker crate to get one. Every future runtime would have to
   either reimplement an undocumented method or expose a bollard handle.
2. **Native apps cannot show logs at all.** `DeployMode::Native` is a shipped
   mode (`domain/app.rs:66-76`); the log command ignores it.
3. **Logs and exec cross the secret boundary unguarded.** App secrets are
   injected into the process environment, so a stack trace or a debug print can
   contain a live credential. There is no redactor between the process output
   and the operator's terminal, the audit log, or the HTTP response.
4. **"Exec" is the highest-privilege operation the product can offer.** It must
   not arrive as an unguarded convenience; it needs its own action, its own
   audit, a default of off, and output bounds before it exists at all.

---

## 2. Phase 16.1 — Logs belong to the runtime port

**Change.** One log contract with two adapters, one use case, and a redactor
between them.

**Files**

- `modify:` `crates/sovereign-core/src/ports/runtime.rs`

```rust
pub struct LogOptions {
    pub tail: usize,             // default 100, cap 10_000
    pub since: Option<String>,   // "15m", RFC3339, or a unix timestamp
    pub follow: bool,
    pub timestamps: bool,        // default true
}

pub enum Stream { Stdout, Stderr }

pub struct LogLine {
    pub ts: Option<Timestamp>,   // None when the source has no clock
    pub stream: Stream,
    pub text: String,            // one line, trailing newline removed
}

pub type LogStream =
    Pin<Box<dyn futures::Stream<Item = Result<LogLine, AppError>> + Send>>;

pub trait RuntimePort {
    // … existing methods …

    /// Stream logs for a container. The default refuses, so an
    /// adapter that cannot stream says so instead of silently
    /// returning an empty stream.
    async fn logs(&self, id: &str, opts: &LogOptions) -> Result<LogStream, AppError> {
        let _ = (id, opts);
        Err(AppError::upstream("this runtime does not support log streaming"))
    }
}
```

  The comment at the top of the trait stops claiming what the trait now
  actually has.

- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — implement
  `logs` by moving the existing `logs` body into the trait impl. Set
  `LogsOptions { timestamps: true, since, tail, follow }`; parse Docker's
  RFC3339 prefix into `Timestamp` and strip it from `text`; map
  `StdOut/StdErr/Console` to the unified `Stream`. Keep
  `inner_handle()` (doctor and the daemon's own container inspect use it) and
  mark it `#[doc(hidden)]` so a use case does not reach for it.
- `modify:` `crates/sovereign-core/src/ports/runtime.rs` —
  `SystemdNativePort::journal(app_name, opts) -> Result<LogStream, AppError>`
  with the same default-refusal pattern.
- `modify:` `crates/sovereign-core/src/state.rs` — `AppState` gains
  `native: Option<Arc<dyn SystemdNativePort>>`, beside `runtime`. The
  composition roots (`commands_logs.rs`, `commands_daemon.rs`,
  `commands_deploy.rs`'s native path) pass `Some(Arc::new(NativeRuntime))`;
  every other construction site passes `None` (38 sites, mechanical).
- `modify:` `crates/sovereign-core/Cargo.toml` — `futures = "0.3"` for the
  `LogStream` type (the other crates already depend on it directly:
  `sovereign-runtime-docker/Cargo.toml:16`, `sovereign/Cargo.toml:77`).
- `modify:` `crates/sovereign/src/native_runtime.rs` — implement `journal`
  with `journalctl -u sovereign-<app> -o json --no-pager [-n tail] [-f]
  [--since]`, parsing `__REALTIME_TIMESTAMP` (µs), `MESSAGE` (may be an array
  of bytes), and `PRIORITY` (`<= 3` → stderr). One `tokio::process::Command`,
  killed on stream drop.
- `new:` `crates/sovereign-core/src/use_cases/logs.rs`

```rust
pub async fn open_logs(state: &AppState, app_id: AppId, actor: &str,
                       opts: LogOptions) -> Result<LogStream, AppError>
```

  - `rbac::check(actor, Action::AppLogs)`.
  - resolves the app's `deploy_mode` and current deployment; a `None`
    deployment is `AppError::Validation("no deployment to read logs from")`.
  - Docker/pack/build modes → `RuntimePort::logs` on
    `container_name(app.id, deployment.id)`; native →
    `state.native`'s `journal` (a missing native port is
    `AppError::internal`, never a silent Docker attempt).
  - wraps the stream in `RedactingStream` (below).
- `new:` `crates/sovereign-core/src/redact.rs`

```rust
pub struct Redactor { needles: Vec<(String, String)> } // (value, key)

impl Redactor {
    /// Values shorter than 6 bytes are skipped: a 3-byte "secret"
    /// would redact every occurrence of a common substring.
    pub fn from_secrets(values: impl Iterator<Item = (String, String)>) -> Self;
    pub fn apply(&self, line: &str) -> String; // replaces with [REDACTED:<key>]
    pub fn is_empty(&self) -> bool;
}
```

  Built by the caller from the app's secret rows (`list_secrets` +
  `SecretsPort::decrypt`) — this is the only place in the log path that holds
  plaintext, and it holds it in memory for the duration of the stream. A
  locked vault yields an empty redactor **and** a warning on stderr, never a
  silent unredacted stream. Tests cover: exact replacement, multiple keys,
  overlapping keys (longest first), a value spanning case variants (no — redact
  exact bytes only; document it), and short values skipped.
- `modify:` `crates/sovereign/src/commands_logs.rs` — build `AppState` via the
  existing `connect` helpers, call the use case, and delete the direct
  `DockerRuntime` import. Native and Docker apps take the same path.
- `modify:` `crates/sovereign/src/cli.rs` — `Logs` gains `--since <when>`,
  `--grep <pattern>` (substring, applied after redaction), `--json`,
  `--timestamps/--no-timestamps`, `--tail` cap documented. `--json` emits one
  object per line: `{"ts": 1730…, "stream": "stdout", "line": "…"}`.
- `modify:` `crates/sovereign/src/commands.rs` — `logs` stays in the
  read-only, pass-through set of `--dry_run_plan` (it mutates nothing).

**Sub-phases**

- **16.1a** — trait + Docker impl + CLI rewired; behaviour-compatible for
  Docker apps; default refusal in the dummy/mock runtimes keeps every test
  compiling.
- **16.1b** — native journal adapter; a native app's `logs` works on Linux.
- **16.1c** — redactor + flags. (A separate commit because redaction changes
  observable output.)

**Exit criteria.** `sovereign logs` for a native app prints journal lines with
timestamps and does not contact Docker; a sealed vault prints one warning and
still streams; `--json` parses each line; a secret value injected into the app
and echoed by it appears as `[REDACTED:<KEY>]` in text and JSON; the four test
doubles compile without implementing the new methods.

---

## 3. Phase 16.2 — Logs over HTTP, for the dashboard and the MCP server

**Change.** A bounded, authenticated, RBAC-checked HTTP surface. Follow is SSE;
tail is a plain JSON array. No unbounded reads.

**Files**

- `modify:` `crates/sovereign/src/daemon.rs`

| Route | Shape |
|---|---|
| `GET /api/v1/apps/{app}/logs?tail=&since=&grep=` | `{"app":"api","lines":[{"ts","stream","line"}]}`, ≤ 2,000 lines and ≤ 1 MiB |
| `GET /api/v1/apps/{app}/logs/stream?since=` (SSE) | `event: line` per `LogLine`; server closes after 30 min; client disconnect drops the stream |
| `GET /api/v1/apps/{app}/logs/download` | **not added** — a log download is a retention decision, not a read |

  Both routes call the same use case with `follow = false|true`. Auth is the
  existing bearer middleware; the RBAC check inside the use case maps
  unauthorized to 403. Redaction applies before bytes hit the wire.
- `modify:` `crates/sovereign/src/daemon.rs` — the SSE handler sets
  `Cache-Control: no-store`, `X-Accel-Buffering: no`, and a `tokio::time`
  keep-alive every 15 s; a slow client that cannot keep up is disconnected
  (bounded `mpsc`), never allowed to grow an unbounded buffer.
- `modify:` `crates/sovereign-core/src/rbac.rs` — `Action::AppLogs`; update
  `Action::ALL` and the exact-role test vectors. The `viewer` role gets
  `AppLogs`; `deployer` gets it; a metrics-only token does not.
- `modify:` `crates/sovereign/openapi.json` — both routes and the `LogLine`
  schema; the drift test at `daemon.rs:2399` enforces it.
- `modify:` `crates/sovereign/src/daemon.rs` — the route-level body limit is
  irrelevant for GETs, but the SSE channel's buffer is a constant
  (`LOG_STREAM_BUFFER = 256` lines) with a drop-oldest policy recorded in a
  `sovereign_log_stream_dropped_total` counter (doc 13's closed label set;
  no app label).

**Exit criteria.** `curl` with a token lacking `AppLogs` gets 403; a follow
stream survives a 30-minute idle test with keep-alives and closes cleanly;
`/docs` OpenAPI drift test passes; a redacted secret never appears in the SSE
bytes (single test that greps the streamed body for the value).

---

## 4. Phase 16.3 — `exec`: present, bounded, off by default

**Change.** A non-interactive exec with an explicit gate, output caps, a
timeout, an audit row, and no shell. Interactive TTY attach is **out of
scope**: it needs a different transport (raw socket or WebSocket with flow
control) and a different threat model.

**Files**

- `modify:` `crates/sovereign-core/src/ports/runtime.rs`

```rust
pub struct ExecOptions {
    pub timeout: Duration,      // default 30s, cap 300s
    pub max_output: usize,      // per stream, default 64 KiB, cap 256 KiB
}

pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u64,
}

pub trait RuntimePort {
    // …
    async fn exec(&self, id: &str, argv: &[String], opts: &ExecOptions)
        -> Result<ExecResult, AppError> {
        Err(AppError::upstream("this runtime does not support exec"))
    }
}
```

- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — bollard
  `create_exec` (`AttachStdout/Stderr: true`, `Tty: false`, `Env: []` so the
  exec does **not** inherit the container's secret env) → `start_exec` →
  `inspect_exec` for the exit code, collecting output under the cap. A
  timeout kills the exec instance and returns `AppError::Upstream` with
  `exec timed out after Ns`; the partial output is discarded (an operator who
  needs partial output uses logs).
- `new:` `crates/sovereign-core/src/use_cases/exec.rs`

```rust
pub async fn exec_in_app(state: &AppState, app_id: AppId, actor: &str,
                         argv: Vec<String>, opts: ExecOptions)
    -> Result<ExecResult, AppError>
```

  Guards, in order, each returning a typed error (doc 19):
  1. `SOVEREIGN_ALLOW_EXEC=1` is set for the process **and** the app's runtime
     is Docker — otherwise `code=exec_disabled` (403). The env gate is
     checked by the CLI/daemon composition root, not by the use case, so a
     use case embedded in another binary cannot bypass it.
  2. `argv` is non-empty, each element ≤ 4 KiB, total ≤ 32 KiB; no shell
     interpretation (`argv` is passed verbatim). `sh -c "…"` is allowed only
     because the caller asked for it explicitly, and the audit records it as
     such.
  3. RBAC `Action::AppExec`.
  4. Deploy mode must be Docker-backed; native/pack-on-native returns
     `code=exec_unsupported`.
  5. The current deployment exists and is `Healthy`.
  6. Redact stdout/stderr with the same `Redactor`; audit
     `AuditKind::Exec` / `app.exec` with `{argv, exit_code, duration_ms,
     truncated}` — never the output.

- `modify:` `crates/sovereign-core/src/domain/audit.rs` — `AuditKind::Exec`
  (`"exec"`), `kind::APP_EXEC`; the storage layer stores the string as-is (no
  migration; `audit_event.kind` is TEXT).
- `modify:` `crates/sovereign-core/src/rbac.rs` — `Action::AppExec`; **only the
  `admin` role** by default. Owner-level tokens can be granted it explicitly.
- `modify:` `crates/sovereign/src/cli.rs` — `Exec { app: String, #[arg(last =
  true)] argv: Vec<String>, timeout: u32, json }`; `commands_exec.rs` prints
  stdout to stdout, stderr to stderr, and the exit code line; the process
  exits `AppExit::Generic` (1) on a non-zero child, and `--json` carries
  `exit_code` so a script can distinguish. The CLI's own exit-code contract
  does not become the child's.
- `modify:` `crates/sovereign/src/daemon.rs` — `POST
  /api/v1/apps/{app}/exec`, body `{"argv": [...], "timeout_secs": 30}`,
  gated by the env flag at startup: when unset, the route returns 404 (not
  403; a disabled feature is not an authorization problem) and logs one
  startup warning. Body limit 64 KiB.
- `modify:` `crates/sovereign/src/commands.rs` — `exec` is mutating for
  `--dry-run`: it prints the resolved target, argv, timeout, and "no command
  is run".

**Sub-phases**

- **16.3a** — port + Docker impl + use case guards + audit, tested against a
  fake runtime.
- **16.3b** — CLI `exec` and the dry-run rendering.
- **16.3c** — HTTP route with the startup gate.

**Exit criteria.** Without `SOVEREIGN_ALLOW_EXEC=1`, `sovereign exec` exits
non-zero with `code=exec_disabled` and the daemon's route is 404; with it, a
token lacking `AppExec` gets 403; `exec -- env | grep SECRET` prints no secret
value (the exec environment is empty by construction); a command that sleeps
past the timeout is killed and reports the timeout; the audit row exists with
the argv and no output; native apps return `exec_unsupported`.

---

## 5. Phase 16.4 — Remote logs and exec through the agent ledger

**Change.** A control plane can read a bounded log tail from a worker and, when
the worker's agent opts in, execute a command there. Follow-over-the-fleet is
not offered; a bounded tail is what an operator and an MCP tool need.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/logs.rs` — if the app's
  deployment has `target_server`, submit an `agent_command` of kind
  `logs.tail` (params `{app_id, tail, since}`; result `{lines, truncated}`)
  and return a one-shot stream. The command ledger is doc 11's; the id is
  `uuidv5("logs:" + app_id + ":" + since_marker)` so a retried request does
  not duplicate.
- `modify:` `crates/sovereign/src/agent.rs` — handle `logs.tail` by calling
  the same `open_logs` use case locally with `follow=false` and a hard cap of
  1,000 lines / 256 KiB; put the lines in the ack result. Handle `exec` only
  when the agent config has `allow_exec = true`; the default is false and the
  refusal is a typed `exec_disabled` ack, not a crash.
- `modify:` `crates/sovereign/src/daemon.rs` — the HTTP logs route
  transparently uses the remote path; a remote stream never claims `follow`
  (SSE with `follow=true` for a remote app returns `code=remote_follow_unsupported`
  and suggests `logs --tail`).
- `modify:` `docs/plans/features/11-fleet.md` — the command-kind table gains
  `logs.tail` and `exec`; the protocol's `min_protocol` is bumped in the same
  commit (an old agent must not claim a command it cannot run).
- `modify:` `crates/sovereign/src/commands_server.rs` — `server logs` gains
  `--tail/--since/--json` and uses the same remote path (it is the
  cross-host wrapper for this feature, not a separate implementation).

**Exit criteria.** `server logs <host>` returns lines from a worker with no
SSH; a partitioned worker makes the request fail `needs_operator` after the
command's lease expires (never hang forever); an agent with `allow_exec=false`
refuses `exec` while still serving `logs.tail`; the agent's audit shows the
same redacted tail size it returned.

---

## 6. Test family T18

| Test | Asserts |
|---|---|
| `docker_logs_go_through_the_port` | the use case never imports `DockerRuntime`; the trait method is called |
| `native_logs_use_journal` | a fake `SystemdNativePort` receives the app name; no Docker call |
| `runtime_without_logs_refuses` | default trait impl returns the `unsupported` error, not an empty stream |
| `log_options_are_capped` | tail > 10,000 clamps; since is parsed in all three forms |
| `redactor_replaces_exact_values` | longest-first, `[REDACTED:<key>]`, short values skipped |
| `redactor_sees_every_stream` | apply happens before text/JSON/SSE |
| `logs_json_is_line_delimited` | each line parses; timestamps present when the source has one |
| `http_logs_requires_app_logs` | viewer 200, metrics-only 403 |
| `sse_keepalive_and_buffer_bound` | idle keep-alive; slow consumer drops oldest, counter increments |
| `exec_disabled_by_default` | CLI error code; HTTP 404 |
| `exec_requires_app_exec` | deployer 403, admin 200 with the env gate |
| `exec_does_not_inherit_env` | a container env secret is absent in `env` output |
| `exec_timeout_kills_the_process` | duration ≈ timeout; error names it |
| `exec_audit_has_no_output` | audit payload carries argv/exit/size only |
| `remote_tail_is_bounded` | 1,000-line cap, `truncated: true` |
| `remote_follow_is_refused_with_a_code` | `remote_follow_unsupported`, not a silent empty stream |

---

## 7. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 16.1a | port + Docker + CLI rewire | deletes the concrete-crate import; no behaviour change for Docker apps |
| 16.1b | native journal | closes the "native has no logs" hole |
| 16.1c | redaction + flags | changes output; landed before any network surface exposes logs |
| 16.2 | HTTP + RBAC `AppLogs` | dashboard and MCP consume it |
| 16.3 | exec | highest privilege; after redaction exists |
| 16.4 | remote | depends on doc 11's ledger; the agent refuses what it cannot run |

Exec is deliberately absent until redaction, RBAC and audit are in place. The
order is the security argument.


---

## 8. P16 implementation delivery status (2026-11-23)

This section records the implementation in the P15 baseline package. It
supersedes the initial-state table above for the code shipped in this slice.
It does **not** claim the full P16 gate is closed: the remote phase remains
security-blocked and Rust compilation could not be run in the build
container.

### 16.1 — Runtime logs and redaction: implemented in source

- `RuntimePort::logs` is the common Docker log contract; native applications
  use `SystemdNativePort::journal` and `journalctl -o json`.
- The CLI supports `--tail`, `--follow`, `--since`, `--grep`, `--json`,
  `--timestamps` and `--no-timestamps`. Native and remote-target log requests
  do not establish a local Docker connection.
- Redaction is applied before grep and before CLI/HTTP/SSE output. Docker log
  frames are reassembled into bounded lines before redaction, so a secret split
  across transport frames is not exposed as fragments. The redactor includes
  every non-empty secret value, including short values, sanitizes replacement
  labels, and refuses more than 512 stored secrets or a secret value over 16 KiB.
  The line-framed log path refuses apps with CR/LF-containing secret values
  until a stateful cross-line redactor is implemented. This deliberately
  differs from the original proposal to skip short values: skipping valid
  short credentials was a leak.
- A locked/unavailable vault with stored secrets is fail-closed. A missing
  vault with no stored secret rows logs a warning and uses an empty redactor.

### 16.2 — HTTP JSON and SSE logs: implemented with a backpressure variant

- `GET /api/v1/apps/{app}/logs` is limited to 2,000 lines, 1 MiB serialized
  log payload, and 16 KiB per line. Tail, since and grep inputs are validated.
- `GET /api/v1/apps/{app}/logs/stream` uses pull-based streaming (no
  intermediate queue), a 30-minute maximum lifetime, 15-second keep-alives,
  `Cache-Control: no-store`, and `X-Accel-Buffering: no`.
- Both endpoints require the `app.logs` action and use the same redacting use
  case. Remote follow is refused with a typed 501 response.
- The initial plan's buffered/drop-oldest metric was not implemented because
  the direct stream has no application-side queue to overflow. Docker log frames
  are reassembled per stdout/stderr stream into lines bounded at 64 KiB.
  Runtime and slow-client load testing remains outstanding.

### 16.3 — Guarded exec: implemented with documented runtime constraints

- `SOVEREIGN_ALLOW_EXEC=1` is required. The daemon captures this at router
  startup; disabled requests receive 404 before RBAC or JSON body extraction.
  The CLI checks the flag before opening the runtime.
- `app.exec` is separate from `app.logs` and is granted by default only to
  Owner/Admin roles. The use case validates argv (non-empty, at most 256
  arguments, 4 KiB per argument, 32 KiB total), requires a healthy local
  Docker-backed deployment, redacts the audit argv, writes a request audit
  before the side effect, and writes completion/failure metadata without
  storing stdout/stderr.
- Docker `Env: []` does **not** clear the environment configured at container
  creation. The implementation therefore starts `/usr/bin/env -i` with a
  controlled `PATH`, `HOME`, `TMPDIR` and `LC_ALL`, then runs
  `/usr/bin/timeout` and the requested argv without a shell. Fixed absolute
  supervisor paths prevent container-controlled PATH substitution. This is safer
  than the original plan's assumption; see the Docker documentation:
  https://docs.docker.com/reference/cli/docker/container/exec/.
- The container image must provide coreutils-compatible `/usr/bin/env` and
  `/usr/bin/timeout`. The supervisor sends TERM and then KILL after one
  second. Exec stdout/stderr are assembled as raw bytes across Docker frames
  before UTF-8 decoding and redaction; a timeout result is treated as an error
  and partial output is discarded. A native app is rejected before Docker
  connection.
- The CLI supports up to 300 seconds. The HTTP endpoint caps requests at 90
  seconds because the daemon has a 120-second global request deadline; allowing
  a longer HTTP exec would cancel the request before its in-container
  supervisor's deadline and could leave a process running after the client
  received a timeout.

### 16.4 — Remote logs/exec: intentionally not enabled

The legacy `log.fetch` operation returns raw worker logs into the durable
central job/command ledger before the control plane can redact them. Renaming
that operation to `logs.tail` would preserve the leak. Therefore this delivery:

- removes `log.fetch` from the control-plane remote job-handler registry;
- makes the current worker executor reject legacy `log.fetch` before calling
  the runtime;
- disables `sovereign server logs` with an explicit explanation;
- makes the regular logs use case return a typed 501 for remote deployments;
- does not dispatch remote exec, and does not add an agent `allow_exec`
  switch.

To close 16.4, the worker must decrypt/resolve its own app secret material,
redact before any result enters the command acknowledgement/ledger, enforce
agent-side `allow_exec=false` by default, version the new `logs.tail` and
`exec` command contracts, and handle idempotency, fencing, timeout and
partition recovery. Until then, remote log/exec is unavailable by design.

### T18 verification record

Added source-level unit tests cover exact/case-sensitive redaction, short
secrets, overlap ordering, invalid redaction bounds, UTF-8-safe truncation,
Docker environment-scrub argv construction, native journal parsing, remote
legacy-log refusal, query validation, and exec output handling.

The P15 static verifier still passes in this container (67/67 checks). A Rust
build/test run was **not possible**: `cargo`, `rustc` and `rustfmt` are not
installed. Therefore compilation, unit/integration test execution, real
Docker/systemd behavior, request cancellation, SSE slow-consumer behavior,
and production load qualification remain unverified. The P16 gate is not
closed until those checks and phase 16.4 are completed.

### Remaining acceptance work

1. Implement the worker-side secret-resolution and `logs.tail` ledger contract
   before re-enabling remote logs.
2. Add versioned agent-side exec policy (`allow_exec=false` by default),
   command signing/idempotency, and remote execution audit parity.
3. Compile and run all workspace tests with the pinned Rust toolchain; run
   Linux systemd and Docker integration tests, including env leakage and
   timeout process-tree termination tests.
4. Load-test the HTTP/SSE endpoints with disconnects and deliberately slow
   consumers; verify 1 MiB/16 KiB bounds on the wire.
5. Confirm target app images contain the required coreutils `env` and
   `timeout` executables or replace this dependency with a platform-native
   supervisor that is available in every supported image.
