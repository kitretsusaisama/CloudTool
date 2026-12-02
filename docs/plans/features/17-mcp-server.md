# 17 — MCP server: the product's own tools, not a second API

**Features:** F21 (Model Context Protocol server).
**Test family:** T19 (MCP conformance + authorization).
**Gate:** G4.
**Depends on:** doc 01 (deploy/rollback are jobs), doc 11 (`server status` for
the fleet tool), doc 14 (error envelope, `FailureReport`), doc 15 (preview
tools), doc 16 (`logs_tail`, redaction), doc 19 (typed codes).

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| MCP | **absent** | repo-wide grep |
| Agent-facing surface | `llms.txt`, a static markdown document with a route-link test | `daemon.rs:1087-1101`, `:2396-2422` |
| HTTP API | **three operator routes only**: `/agent/servers`, `/dashboard`, `/metrics` | `daemon.rs:103-125` |
| Mutation over HTTP | **none** — there is no deploy, rollback, job or backup route | `daemon.rs:99-177` |
| Auth | bearer token → `api_token` row → `Actor::User { id, role, scopes }`; the route's action is checked in middleware | `daemon.rs:359-395` |
| Token scopes | a CSV that can name **any** action, including one the user's role lacks | `domain/user.rs:91`; `rbac.rs:426-440` |
| Scope survival | use cases take `actor: &str` and re-parse with `from_str_loose`, which **drops scopes** | `rbac.rs:204-225`; `use_cases/deploy.rs:83-84` |
| Local operator | `Actor::Operator` for the strings `cli` / `operator` | `rbac.rs:208-210` |
| CLI binary | one binary, foreground commands, no long-running stdio server | `main.rs` |
| Effect discipline | every effect has a `job` row; job kinds are a registry | doc 01; `orchestrator.rs:register` |

### What is actually wrong (and what not to build)

1. **There is no general HTTP API to wrap.** The obvious MCP design — "expose
   the REST API as tools" — cannot work yet: the only mutating routes are the
   agent's own. An MCP server that calls HTTP would have to invent the REST API
   at the same time, doubling the surface and the authorization story.
2. **Token scopes are silently dropped at the use-case boundary.**
   `from_str_loose` reconstructs `Actor::User` with an **empty** scope set, so a
   token whose role lacks `AppDeploy` but whose scope carries it is authorized
   by the MCP middleware and then denied by the use case. It fails closed
   (safe), but it makes "scopes" a feature that only half-works. This document
   resolves it with the doc-local decision **M1**: *scopes narrow a role, never widen it* —
   token creation rejects a scope the user's role does not already imply, and
   the fail-closed re-check becomes a guarantee instead of a surprise.
3. **An MCP server is a second control plane if built carelessly.** If tools
   talk to the database directly in the daemon but to HTTP in stdio, there are
   two authorization paths, two audit actors and two failure models. The tools
   must be **transport-agnostic functions over the existing use cases**, and
   both transports must inject the same `Actor`.

---

## 2. Decision M1 — scopes narrow, mutations are double-gated

This is a document-local decision, distinct from the plan-wide D1–D11 in the
README.

- A token's scope set may only contain actions its user's role already grants.
  `sovereign token create --scope` and the HTTP login path reject a widening
  scope with `code=scope_exceeds_role` (doc 19). Scopes remain useful to
  *remove* an action from a role for one token (narrowing) — the MCP gate
  checks the effective set.
- MCP mutations require **two independent gates**: the token/gate flag
  (`SOVEREIGN_MCP_MUTATIONS=1` on the daemon, `--allow-mutations` on stdio)
  **and** the RBAC action. A read-only token on a mutation-enabled daemon still
  gets `forbidden`.
- Every mutation tool takes an explicit `"confirm": true` argument. A model
  that calls `sovereign_deploy` without it gets a structured refusal that names
  the missing argument; it is not an error the model can "retry blindly"
  without a human seeing the call.
- Reads never require the mutation flag.

---

## 3. Phase 17.1 — One tool registry, two transports

**Change.** A new crate owns the tool definitions and calls use cases. The
daemon mounts Streamable HTTP; the CLI serves stdio. No tool knows which
transport it is on.

**Files**

- `new:` `crates/sovereign-mcp/Cargo.toml` — depends on `sovereign-core`,
  `rmcp` (pin **≥ 1.4.0**: RUSTSEC-2026-0189 is the DNS-rebinding fix in the
  Streamable HTTP transport), `tokio`, `serde`, `serde_json`, `tracing`.
- `new:` `crates/sovereign-mcp/src/lib.rs`

```rust
pub struct ToolContext {
    pub state: AppState,
    pub actor: Actor,          // constructed by the transport, never from args
    pub mutations_allowed: bool,
    pub transport: Transport,  // Stdio | Http | InProcess (tests)
}

pub struct ToolDef {
    pub name: &'static str,    // "sovereign_status", …
    pub description: &'static str,
    pub input_schema: serde_json::Value, // JSON Schema, checked before dispatch
    pub action: Action,        // the RBAC gate for this tool
    pub mutating: bool,
    pub handler: fn(&ToolContext, serde_json::Value) -> BoxFuture<'_, Result<ToolOutput, ToolError>>,
}

pub fn registry() -> &'static [ToolDef];
```

  The dispatcher does, in order: schema validation →
  `rbac::check(&ctx.actor, def.action)` → `def.mutating && !mutations_allowed`
  refusal → `confirm: true` check → handler. A handler receives typed args
  (deserialised inside the handler from the validated value) and calls the
  use case with `ctx.actor.to_actor_string()`.
- `new:` `crates/sovereign-mcp/src/tools.rs` — one function per tool. The
  initial surface:

| Tool | Action | Mutating | Returns |
|---|---|---|---|
| `sovereign_status` | `AppList` | no | readiness, app count, oldest queued job, fleet summary (from doc 13's `EngineStatus`) |
| `sovereign_app_list` / `sovereign_app_show` | `AppList` | no | app rows + current deployment + URL |
| `sovereign_deployment_list` / `_show` | `AppList` | no | history + `FailureReport` (doc 14) |
| `sovereign_job_list` / `_show` | `AppList` | no | job state, class, checkpoint (**params redacted per doc 05's rules**) |
| `sovereign_logs_tail` | `AppLogs` | no | ≤ 1,000 redacted lines; `truncated` |
| `sovereign_reconcile_status` | `AppList` | no | desired vs serving generation per proxy |
| `sovereign_backup_list` | `BackupList` | no | backup sets + state |
| `sovereign_preview_list` | `AppList` | no | preview rows + URLs |
| `sovereign_secret_list` | `SecretRead` | no | **keys only**, never values |
| `sovereign_server_list` | `ServerList` | no | fleet rows + status |
| `sovereign_deploy` | `AppDeploy` | **yes** | submits a deploy job; `{app, image_ref?, commit?}` |
| `sovereign_rollback` | `AppRollback` | **yes** | submits a rollback job; `{app, to?}` |
| `sovereign_job_cancel` | `AppDeploy` | **yes** | cancels at the next checkpoint |
| `sovereign_preview_create` | `PreviewCreate` | **yes** | submits `preview.up` |
| `sovereign_preview_destroy` | `PreviewDestroy` | **yes** | submits `preview.down` |
| `sovereign_backup_create` | `BackupCreate` | **yes** | submits a backup set job |

  Tools that do not exist yet because the use case does not: `sovereign_exec`
  (doc 16's exec is operator-only and not an AI tool by default), `secret_set`
  (a model must never write a credential), `service_restart`, `server_remove`,
  `update_apply`. The exclusion list is part of the contract and is tested.

- `new:` `crates/sovereign-mcp/src/stdio.rs` — the stdio transport
  (`rmcp` stdin/stdout); logs go to stderr; stdout carries only JSON-RPC.
- `modify:` `crates/sovereign/src/cli.rs` — `McpCmd::Serve { stdio: bool,
  allow_mutations: bool, actor: Option<String> }`; `sovereign mcp serve
  --stdio` requires `--stdio` in V1 (HTTP is the daemon's job). `--actor`
  defaults to `operator`; an `actor:<id>:<role>` string is parsed with
  `from_str_loose` and an unknown value is a usage error, never silent
  `Anonymous`.
- `new:` `crates/sovereign/src/commands_mcp.rs` — builds
  `AppState` exactly as `commands_logs.rs` does, constructs `ToolContext`
  with `mutations_allowed` from the flag, and runs the stdio server until
  EOF/SIGINT.
- `modify:` `Cargo.toml`, `crates/sovereign/Cargo.toml` — workspace member +
  dependency; the binary size gate (25 MB) is re-measured, since `rmcp` is the
  largest addition in this plan.

**Exit criteria.** `sovereign_status` over stdio returns the same numbers as
`sovereign status --json`; `sovereign_deploy` without `--allow-mutations`
returns `code=mcp_mutations_disabled`; with it, it submits a job and the audit
actor is `operator`; a tool not in `registry()` is `unknown_tool`; every tool's
input schema rejects an unknown property (no silent typos).

---

## 4. Phase 17.2 — Streamable HTTP at `/mcp`

**Change.** The daemon serves MCP on the same TLS listener and bearer tokens as
the rest of its API. Host/Origin validation is on, because an MCP HTTP endpoint
is a classic DNS-rebinding target.

**Files**

- `modify:` `crates/sovereign/src/daemon.rs` — split the auth middleware:

```rust
async fn authenticate(state, req, next) -> Response;       // resolves Actor, inserts it
async fn require_api_action(state, req, next, action) -> Response; // authenticate + check
```

  Existing routes keep `require_api_action`; `/mcp` uses `authenticate` only.
  The per-tool check happens inside the dispatcher against the inserted
  `Actor` (with its scopes), which is the point: the tool name does not map to
  one route tier.
- `modify:` `crates/sovereign/src/daemon.rs` — mount `POST/GET/DELETE /mcp`
  (Streamable HTTP requires GET for server notifications and DELETE for
  session termination) via `rmcp`'s `StreamableHttpService`; `Mcp-Session-Id`
  handled by the transport, session map bounded (64 sessions) with idle
  expiry (30 min). A session's `ToolContext` is rebuilt per request from the
  authenticated `Actor` — never stored in the session, so a revoked token
  stops working immediately.
- `modify:` `crates/sovereign/src/daemon.rs` — startup fails closed unless:
  - `Origin` is absent (non-browser clients) or in
    `SOVEREIGN_MCP_ALLOWED_ORIGINS` (comma-separated);
  - the `Host` header is the daemon's configured host or loopback
    (`rmcp >= 1.4.0` enforces its own loopback allow-list; the daemon adds its
    public hostname);
  - the bearer token is present. MCP is never unauthenticated.
- `modify:` `crates/sovereign/src/daemon.rs` — metrics:
  `sovereign_mcp_tool_calls_total{tool, outcome}` where `tool` is the closed
  registry name set and `outcome ∈ {ok, error, refused, forbidden}`. No app
  names, no arguments.
- `modify:` `crates/sovereign/openapi.json`, `llms.txt` — `/mcp` is documented
  as a protocol endpoint (not an OpenAPI operation; the OpenAPI drift test
  lists it as excluded with a comment).

**Exit criteria.** The MCP Inspector (or `rmcp`'s client in a test) completes
`initialize` → `tools/list` → `tools/call` over HTTPS; a request with a
foreign `Origin` is rejected; a session created with token A cannot be used
with token B; deleting the session makes subsequent requests 404; a token
revoked mid-session makes the next tool call 401; `/mcp` is not counted as an
unauthenticated route.

---

## 5. Phase 17.3 — Mutations, confirmations, and idempotency

**Change.** Five mutation tools, each mapping to an existing durable job, each
with a confirmation argument and an idempotency key derived from the tool call
so a model's retry cannot deploy twice.

**Files**

- `modify:` `crates/sovereign-mcp/src/tools.rs` — mutation argument contracts:

```json
// sovereign_deploy
{"app": "api", "image_ref": "ghcr.io/acme/api:v42", "watch": false,
 "confirm": true, "idempotency_key": "<optional, caller-supplied>"}
```

  The handler submits `NewJob { kind: deploy, target_scope: app, idempotency_key:
  "mcp:" + (caller_key || tool_call_id), params }` — the same key discipline as
  doc 01. A duplicate call returns the existing job id with
  `deduplicated: true` instead of an error, which is what a retrying model
  should see.
- `modify:` `crates/sovereign-mcp/src/tools.rs` — `sovereign_rollback` maps to
  doc 07's rollback job; `sovereign_job_cancel` maps to the job state machine
  (`cancel_requested`, never a state write); `sovereign_preview_*` map to doc
  15's jobs; `sovereign_backup_create` maps to doc 10's set job.
- `modify:` `crates/sovereign-mcp/src/lib.rs` — mutation tools return a
  **plan** when `mutations_allowed` is false: the exact job that *would* be
  submitted, with `code=mcp_mutations_disabled`. This lets a read-only agent
  explain what it would do without a human flipping the flag.
- `modify:` `crates/sovereign-core/src/domain/audit.rs` — no new kind:
  mutations emit the same audit events as the CLI (`deploy.start`,
  `rollback`, `job.submit`), with the actor from the token's user. A read-only
  tool call emits no audit row (volume without security value); it emits the
  metric above.
- `modify:` `crates/sovereign-mcp/src/tools.rs` — output rules shared with the
  CLI: secrets never appear (keys only), log lines are redacted, job
  checkpoints are redacted per doc 05, `FailureReport.upstream` is truncated
  and redacted. The MCP layer never `serde_json::to_string`s an internal
  struct it did not explicitly shape.

**Exit criteria.** A model can deploy, watch the job to `succeeded`, and read
the deployment's health URL through tools alone; two `sovereign_deploy` calls
with the same idempotency key produce one job; a rollback tool call without
`confirm` is refused and no job is submitted; cancel moves a running job to
`cancel_requested` and the job settles `cancelled` at its next checkpoint;
none of the six excluded tools appears in `tools/list`.

---

## 6. Phase 17.4 — Conformance, docs, and the token rule

**Change.** The protocol surface is tested the way a client will use it, and the
scope rule from M1 is enforced where tokens are minted.

**Files**

- `new:` `crates/sovereign-mcp/tests/conformance.rs` — in-process conformance
  tests against the custom dispatcher and stdio JSON-RPC path. These are not
  `rmcp` client tests and do not establish current-spec or live daemon
  conformance. Covered cases include:
  - `initialize` returns the protocol revision implemented by this server;
  - `tools/list` returns exactly `registry()` names, with JSON Schemas;
  - `tools/call` with a missing required property → JSON-RPC error
    `-32602` carrying the schema path;
  - unknown tool → `-32602` with `unknown_tool`;
  - a mutating tool without the flag → a structured result with
    `code=mcp_mutations_disabled`;
  - a read tool with insufficient RBAC → `forbidden`;
  - target-scoped idempotency and redacted job output;
  - daemon source-level Host, Origin, token/session binding and protocol
    header checks. Live HTTP session lifecycle and token revocation tests
    remain unexecuted release qualification.
- `modify:` `crates/sovereign/src/commands_token.rs` — `token create` parses
  the requested scopes and rejects any not implied by the user's role
  (`code=scope_exceeds_role`). The HTTP login path does the same before
  `create_api_token`. Tests cover: narrowing accepted, widening rejected,
  unknown action rejected (already), empty scopes accepted.
- `new:` `docs/mcp.md` — the tool catalogue with one request/response example
  per tool, the two flags, the excluded tools and why, and the security model
  (bearer token, Host/Origin, session binding, redaction). `llms.txt` links it.
- `modify:` `crates/sovereign/llms.txt` — add the MCP section and the
  `sovereign mcp serve` command; the docs test (doc 14.4) enforces coverage.
- `modify:` `.github/workflows/ci.yml` — one job runs the MCP conformance
  tests (they need no Docker) and asserts the tool-name set against a committed
  snapshot file `crates/sovereign-mcp/tools.snapshot.json`. Adding or removing
  a tool is a reviewed diff, which is the point of a tool catalogue a model
  may call.

**Exit criteria.** A stock MCP client pointed at the daemon lists and calls
every tool; the snapshot diff is required for any tool change; a widening
token scope is rejected at mint time; `docs/mcp.md` examples run unmodified
against a local daemon (checked by a test that executes the deploy/status
examples).

---

## 7. Test family T19

| Test | Asserts |
|---|---|
| `registry_names_are_stable` | snapshot equality; every name snake_case and prefixed |
| `every_tool_has_a_schema_and_action` | no tool bypasses RBAC; schemas reject unknown fields |
| `read_tools_work_without_mutation_flag` | status/list/logs succeed read-only |
| `mutation_tools_refuse_without_flag` | structured `mcp_mutations_disabled`, no job row |
| `mutation_tools_require_confirm` | refusal names `confirm`; no job |
| `mutations_require_the_rbac_action` | readonly token forbidden even with the flag |
| `deploy_is_idempotent_across_retries` | same key → one job, `deduplicated: true` |
| `cancel_does_not_write_state` | `cancel_requested` set; worker settles |
| `logs_tool_is_bounded_and_redacted` | 1,000 lines, `truncated`, no secret value |
| `app_show_includes_failure_report` | doc 14 fields present, upstream truncated |
| `excluded_tools_are_absent` | exec, secret_set, service_restart, server_remove, update_apply |
| `stdio_stdout_is_pure_jsonrpc` | no log line on stdout across a full session |
| `http_rejects_foreign_origin` | 403, no session created |
| `session_is_bound_to_the_token` | token A session + token B → 404/401 |
| `revoked_token_stops_mid_session` | next call 401 |
| `scopes_cannot_widen_a_role` | mint rejects; UI/login path rejects |
| `tool_errors_use_typed_codes` | same code as the CLI for the same failure (doc 19) |

---

## 8. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 17.1 | crate, registry, read tools, stdio | proves the tool layer without exposing a network endpoint |
| 17.4 (token rule only) | scopes narrow at mint time | closes the authorization ambiguity before mutations exist |
| 17.2 | `/mcp` over HTTPS | the same registry, a hardened transport |
| 17.3 | mutation tools | after the transport and the token rule are tested |
| 17.4 (rest) | conformance, docs, snapshot gate | the evidence |

Read-only MCP is useful on its own (status, deployments, logs, previews) and is
the safe default for every agent that is given a token. Mutations are an
explicit operator decision, not an upgrade nobody noticed.

---

## 9. Dependency notes

- `rmcp` is the official Rust SDK for MCP; current revisions include
  Streamable HTTP. Pin `>= 1.4.0` for RUSTSEC-2026-0189 (DNS-rebinding
  allow-list in the HTTP transport). The lockfile records the exact version.
- The tool names and schemas are a public contract once shipped: the snapshot
  test exists so a rename is a deliberate, visible change.


---

## 10. Implementation status and release qualification (2026-11-24)

This section records repository state after the P17 implementation pass. It does not revise the original scope; it records incomplete exit criteria so that a source-level implementation is not mistaken for release qualification.

| Area | Current repository state | Qualification |
|---|---|---|
| Shared registry and stdio | 19 registered tools; common dispatcher; schema validation before RBAC/handler; stdio JSON-RPC path | Static source checks added; Rust tests not run in this environment |
| Tool authorization | Per-tool action; role/scope intersection; token creation rejects scope widening | Regression tests are present; Rust tests not executed here |
| Data isolation | App ownership checks on app-scoped reads/writes; scoped job visibility; opaque checkpoint/upstream details redacted | Source checks present; runtime isolation tests still required |
| Daemon HTTP | Bearer authentication, exact Origin allow-list, Host allow-list/loopback validation, body/session bounds, token-bound legacy sessions, strict post-initialize protocol header, exact live-route reconcile comparison | Implements the legacy 2025-03-26 lifecycle only; live HTTP tests not run |
| Mutations | Mutation kill switch, explicit `confirm`, target-scoped request idempotency; cancel reports actual state vs pending request | Deploy/rollback/cancel/preview paths present; live worker retry tests not run |
| Backup create | Tool returns structured `unsupported`; does not submit a job | **Incomplete:** daemon has no durable `backup.create` worker handler |
| Current MCP release | Custom transport advertises `2025-03-26`; no `rmcp` dependency in crate/lockfile | **Incomplete:** current `2026-07-28` revision is stateless, removes protocol sessions and standalone GET/DELETE, adds per-request metadata/routing headers and `server/discover`; migrate to official `rmcp` 3.x and qualify |
| Build and conformance | P17 Python static verifier and CI hook added | **Unverified:** no `cargo`, `rustc`, or `rustfmt` in implementation environment; no live MCP Inspector run |

Static qualification command: `python3 scripts/verify-runtime-p17-static.py`.

**P17 is not production-complete.** Release sign-off remains blocked on the official SDK/current-spec migration, the durable backup worker decision/implementation, and successful locked Rust workspace build, tests, formatting, Clippy, and live MCP client/HTTP boundary qualification. Do not mark G4 passed until those gates have evidence.
