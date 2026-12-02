# 11 — Fleet: an agent that can enroll, prove it is alive, and execute

**Features:** F12 (fleet).
**Test family:** T12.
**Gate:** G3.
**Depends on:** doc 01 (deploy as a job), doc 05 (`server.*` events), doc 12
(a VM that exists).

---

## 1. Baseline audit snapshot (before P11 implementation)

The following table records the repository state before the P11 implementation
work. It is historical evidence, not a statement of current state; see section
11 for the current qualification and remaining production gates.

| Thing | State | Evidence |
|---|---|---|
| `server` table + FSM | **real** — `Provisioning → Healthy → Unreachable → Draining → Drained → Removed`, transition-tested | `domain/server.rs:36-89`; `0001_init.sql:76-89`; `0015_servers_cloud.sql:19-54` |
| `sovereign server add` | writes a row and an audit event; **calls no cloud, issues no credential** | `commands_server.rs:123-218`; `use_cases/server.rs:43-82` |
| Join token issuance | `issue_join_token` exists and is correct (32 random bytes, base64url, single-use, TTL) — **only tests call it** | `use_cases/server.rs:148-176`; call sites at `:853-862` |
| Join token storage | **plaintext** in `join_token.token` (V2) | `0019_join_token.sql:6-12`; `storage-sqlite/src/ssh_key.rs:90-104` |
| `POST /agent/enroll` | validates + consumes a token that nothing issues, returns `"V1.0 stub"` | `daemon.rs:464-522` |
| `sovereign agent enroll` | writes the token to `agent.token`; **never contacts the control plane** | `agent.rs:59-91` |
| `sovereign agent start` | logs and exits | `agent.rs:97-110` |
| `POST /agent/heartbeat` | authenticates by `X-Sovereign-Agent-Key` = SSH **public-key fingerprint**, updates `last_seen`/`agent_version` | `daemon.rs:399-462`; `storage-sqlite/src/server.rs:271-292` |
| Heartbeat → status | **never writes status.** A server that enrolled stays `Provisioning`; a dead one stays `Healthy` | heartbeat SQL at `server.rs:277-278` |
| Unreachable sweeper | **none.** Nothing sets `ServerStatus::Unreachable` outside tests | repo-wide grep |
| Job claim / command channel | **none.** The agent-facing router has exactly two routes | `daemon.rs:128-131` |
| Remote job affinity | none. `NewJob` has no server field | `domain/job.rs:408-423` |
| `sovereign server drain` | the use case exists; **no CLI command** | `use_cases/server.rs:88-108`; `cli.rs:537-553` |
| `sovereign server logs` | prints "requires the SSH agent handler (V1.5)" | `commands_server.rs:220-234` |
| `agent://<token>@host` spec | token is parsed into `_token` and **discarded** | `commands_server.rs:173-187` |

### What is actually wrong

1. **There is no enrollment path, not even a stub one.** `server add` does not
   issue a token; `issue_join_token` has no production caller. The enroll
   endpoint therefore rejects every token a user could obtain, and the agent
   CLI never calls it. The three pieces exist in three files and have never
   met.
2. **The agent credential is a public value.** `X-Sovereign-Agent-Key` carries
   a fingerprint — SHA-256 of a **public** key (`ports/storage.rs:568-571`).
   Anyone who learns the fingerprint (it is in `server add` output, logs, and
   authorized_keys) authenticates as that server. This is V2 and it is worse
   than the table in the README says: even a hashed-at-rest `join_token` would
   not fix it, because the *presented* secret is not secret.
3. **A dead box is indistinguishable from a live one.** `status` is written
   only by operator actions. Every fleet decision — should this deploy go
   there, is this rollback safe — reads a column that nothing maintains.
4. **Nothing dispatches.** The engine's handler registry runs in the control
   plane's process only (`commands_daemon.rs:281-346`). A job can be submitted
   for a remote app, but no component can execute it there.

---

## 2. The architecture decision

**The control plane owns the job; the agent executes a command and reports an
outcome.** The agent does not claim leases against the control plane's SQLite,
and it does not run a second job database.

Rejected alternative: expose `JobPort::claim_job` over HTTP so agents hold
leases. It looks symmetric with the engine, but fencing over HTTP proves
nothing on its own — a partitioned agent can hold a live-looking lease and
still be unreachable, while the fence is only useful if the *storage* is the
arbiter. The engine already has a durable state for "I asked for an effect but
do not know the outcome": the job itself, with `inspect`. So the remote path is
a **handler** like any other:

```
job (control plane)  ──handler──▶  agent_command row  ──poll──▶  agent
      ▲                                   │                      │
      └────────── settlement ◀────────────┴────── ack ───────────┘
```

- `agent_command` is written *before* dispatch (I1).
- Its id is derived from `(job_id, fencing_token)`, so a retried attempt
  reuses the row instead of issuing a second effect.
- The agent persists a local execution marker before starting and after
  finishing, so a crash mid-effect is *observable* (`ambiguous`), never
  silently retried.
- A stale agent's ack carries an old fence and is refused by the same CAS the
  engine already uses (I5).

The agent still "pulls work" — its command queue is the pull surface. What it
does not do is pretend to arbitrate leases it cannot durably adjudicate.

---

## 3. Phase 11.1 — A credential that is actually secret (V2)

**Change.** Enrollment and heartbeat authenticate with a bearer **secret**
whose hash is all the control plane stores.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0034_fleet_credential.sql`

```sql
-- One credential per server per kind. `secret_hash` is SHA-256 hex of the
-- raw secret; the secret itself is printed once and never stored.
CREATE TABLE IF NOT EXISTS server_credential (
    id            BLOB PRIMARY KEY,
    server_id     BLOB NOT NULL REFERENCES server(id) ON DELETE CASCADE,
    kind          TEXT NOT NULL CHECK (kind IN ('enroll','agent')),
    secret_hash   TEXT NOT NULL CHECK (length(secret_hash) = 64),
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER,               -- enroll credentials only
    consumed_at   INTEGER,               -- enroll: single use
    revoked_at    INTEGER,
    last_used_at  INTEGER,
    agent_version TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_server_credential_hash
    ON server_credential (secret_hash);
CREATE INDEX IF NOT EXISTS idx_server_credential_server
    ON server_credential (server_id, kind) WHERE revoked_at IS NULL;

-- `join_token` is dead after this migration. Revoke every unconsumed row so
-- a token printed by an older binary cannot enroll anything.
UPDATE join_token
   SET consumed_at = CAST(strftime('%s','now') AS INTEGER)
 WHERE consumed_at IS NULL;

-- The protocol the agent speaks. `Server` is read through `FromRow`, so the
-- field needs a column, not a side table lookup on every read.
ALTER TABLE server ADD COLUMN protocol_version INTEGER NOT NULL DEFAULT 1;
```

- `modify:` `crates/sovereign-core/src/domain/server.rs` — `ServerCredential`
  type; `credential_kind` constants.
- `modify:` `crates/sovereign-core/src/ports/storage.rs` — `create_credential`,
  `get_credential_by_hash`, `consume_enroll_credential`,
  `revoke_credentials(server_id, kind)`, `touch_credential`.
- `modify:` `crates/sovereign-storage-sqlite/src/server.rs` — the implementations.
  The lookup is a single indexed equality on `secret_hash`; the comparison
  happens in SQL, so there is no timing-unsafe Rust comparison to get wrong.
- `modify:` `crates/sovereign-core/src/use_cases/server.rs` — `issue_join_token`
  is replaced by `issue_enroll_credential`, which returns the raw secret once
  and stores only its hash.
- `delete:` `join_token` methods from `StoragePort` and the adapter
  (`create_join_token`, `get_join_token`, `consume_join_token`) once nothing
  references them; the table stays for upgrade compatibility.

**Exit criteria.** A `server_credential` row contains no value that can be
replayed; enrolling with a credential whose hash is present succeeds and with
any other value fails; a test asserts `join_token` has zero unconsumed rows
after the migration.

---

## 4. Phase 11.2 — Enrollment is a handshake both sides perform

**Change.** `server add` issues a one-time enroll credential, prints it once,
and the agent spends it over HTTPS.

**Files**

- `modify:` `crates/sovereign/src/commands_server.rs`
  - `server add` calls `register_server` **and** `issue_enroll_credential`,
    then prints `{hostname, server_id, enroll_url, enroll_token, expires_at}`.
    The token goes to stdout once; it is never written to the audit payload or
    the `server` row.
  - the `agent://<token>@host` form: the inline token is removed from the
    grammar. Use `agent://host`; supply the one-time credential at the worker
    through the hidden `sovereign agent enroll --url <URL>` prompt, or a
    private `--token-file` with mode 0600. Never place it in argv or shell history.
- `modify:` `crates/sovereign/src/agent.rs`
  - `enroll` **posts** `{token, agent_version, hostname, protocol}` to
    `{url}/api/v1/agent/enroll`, stores the returned agent secret at
    `agent.token` with mode `0600`, and writes `agent.toml` with the control
    plane URL and `server_id`.
  - `start` reads it, and refuses to run unless token/config files are private,
    regular, single-link files. Private files are atomically replaced inside a
    non-symlink 0700 agent home; execution markers are private as well.
- `modify:` `crates/sovereign/src/daemon.rs` — `agent_enroll`:
  - hash the presented token, look up an unconsumed `enroll` credential
    (`expires_at > now`), mark it consumed;
  - mint an `agent` credential, return
    `{server_id, agent_token, api_base, protocol: 1}`;
  - atomically transition eligible servers to `Healthy` in the same storage
    transaction as credential consumption, credential insertion and audit;
  - refuse with `409` when the server is `Drained`/`Removed`.
- `modify:` `crates/sovereign/src/daemon.rs` — `agent_heartbeat` and every new
  agent route use `Authorization: Bearer <agent secret>`; the fingerprint
  header, if still sent, is **telemetry only** and is never looked up as an
  identity.

**Exit criteria.** `server add` → copy token to the box → `agent enroll` →
`agent start` produces a `Healthy` row with `last_heartbeat_at` advancing, and
a second enroll with the same token returns `409`. A request with a valid
fingerprint but no bearer secret returns `401`.

---

## 5. Phase 11.3 — Heartbeats, version handshake, unreachable sweeper

**Change.** `status` becomes a fact the daemon maintains, and a version skew is
detected before it becomes a protocol error mid-deploy.

**Files**

- `modify:` `crates/sovereign/src/daemon.rs` — heartbeat body gains
  `{version, protocol, running_commands: [{id, started_at}], load: {...}}`.
  The control plane records `agent_version`, `protocol`, and the running-command
  list (used by 11.4's inspection; it is *evidence*, not authority).
- `modify:` `crates/sovereign-storage-sqlite/src/server.rs` — `heartbeat` also
  writes the status transition `Provisioning|Unreachable → Healthy`
  (the FSM permits both). The write is conditional on the current status so a
  heartbeat cannot resurrect a `Draining` server.
- `new:` `crates/sovereign/src/daemon_jobs.rs` — `FleetSweepHandler`
  (`job_kind::FLEET_SWEEP = "fleet.sweep"`, every 60 s):
  - `Healthy` with `last_heartbeat_at < now − 3 × interval` → `Unreachable`;
  - appends a `SERVER_UNREACHABLE` audit event and emits `server.unreachable`
    through the outbox (doc 05);
  - never touches `Draining`/`Drained`; never removes a server.
- `modify:` `crates/sovereign-core/src/domain/job.rs` — the `fleet.sweep`
  constant.
- `modify:` `crates/sovereign-core/src/domain/server.rs` — a `protocol_version`
  field on `Server` (backed by the column above) and
  `PROTOCOL_VERSION: u32 = 1`.

**Version rule.** The agent's `CARGO_PKG_VERSION` is informational; `protocol`
is the gate. A heartbeat with a different **major** protocol is recorded and
the server is flagged `version_mismatch`; a command is then refused with a
typed error instead of being dispatched to an agent that will misinterpret it.
Same-major skew is allowed.

**Exit criteria.** Kill an agent; within four sweep intervals its row is
`Unreachable` and one audit event exists. Restart it; the next heartbeat flips
it back to `Healthy` with one transition, not a storm. A protocol-2 agent
enrolls but cannot be sent a job.

---

## 6. Phase 11.4 — The command channel

**Change.** Work reaches a worker: a durable command row, a pull endpoint, a
local execution marker, an ack, and an inspection path for the interval where
nobody knows whether the effect landed.

### 11.4.1 Schema and domain

- `modify:` `0034_fleet_credential.sql` (same migration — it is one coherent
  unit) adds:

```sql
ALTER TABLE job ADD COLUMN target_server BLOB REFERENCES server(id);

CREATE TABLE IF NOT EXISTS agent_command (
    id             BLOB PRIMARY KEY,        -- uuidv5(namespace, "<job_id>:<fence>")
    server_id      BLOB NOT NULL REFERENCES server(id),
    job_id         BLOB NOT NULL,
    fencing_token  INTEGER NOT NULL,
    kind           TEXT NOT NULL,
    params_json    TEXT NOT NULL CHECK (json_valid(params_json)),
    state          TEXT NOT NULL CHECK (state IN
                     ('pending','dispatched','acked','failed','expired')),
    created_at     INTEGER NOT NULL,
    dispatched_at  INTEGER,
    acked_at       INTEGER,
    error_class    TEXT CHECK (error_class IS NULL OR error_class IN
                     ('retryable','permanent','ambiguous','needs_operator')),
    error          TEXT CHECK (error IS NULL OR length(error) <= 2000),
    result_json    TEXT CHECK (result_json IS NULL OR json_valid(result_json)),
    UNIQUE (job_id, fencing_token)
);

CREATE INDEX IF NOT EXISTS idx_agent_command_pending
    ON agent_command (server_id, state, created_at)
    WHERE state IN ('pending','dispatched');
```

- `modify:` `crates/sovereign-core/src/domain/job.rs` — `NewJob.target_server:
  Option<ServerId>`; `job_kind::DEPLOY_REMOTE`, `ROLLBACK_REMOTE`,
  `APP_STOP`, `APP_DESCRIBE`, `LOG_FETCH`.
- `new:` `crates/sovereign-core/src/domain/agent_command.rs` — the command type
  and the deterministic-id function.
- `modify:` `crates/sovereign-core/src/ports/jobs.rs` — `enqueue_command`,
  `pending_commands(server_id, limit)`, `mark_dispatched`, `record_ack`,
  `get_command`, `expire_commands`.
- `modify:` `crates/sovereign-storage-sqlite/src/jobs.rs` — the SQL. Every
  mutation is CAS on `(id, state)`; a duplicate `enqueue_command` for the same
  `(job_id, fence)` returns the existing row.

### 11.4.2 Agent HTTP surface

All routes in the agent-facing group (`daemon.rs:128-131`), bearer-authenticated
by 11.1, rate-limited per server:

| Route | Semantics |
|---|---|
| `GET /api/v1/agent/commands?limit=8` | long-poll ≤ 25 s; returns `pending` commands for this server and marks them `dispatched`; `204` on timeout |
| `POST /api/v1/agent/commands/{id}/ack` | body `{fencing_token, state, error_class?, error?, result?}`; refused with `409 stale` when the fence is not current, `404` when the command is not this server's |
| `GET /api/v1/agent/commands/{id}` | the command row **including `state` and `result`**, so a reconnecting agent can answer "did I do this?" |

The job's fence is the authority: `record_ack` re-reads `job.fencing_token` and
the command's fence in the same transaction that writes the ack.

### 11.4.3 Control-plane handler

- `new:` `crates/sovereign/src/daemon_jobs.rs` — `RemoteDeployHandler` (and
  `RemoteRollbackHandler`), implementing `JobHandler`:

```
run(ctx):
  step in params.steps           # resolved | built | started | healthy | promoted
  cmd = enqueue_command(job, fence, step)      # idempotent on (job, fence)
  loop until deadline or ctx.cancel:
     if acked:  validate result -> next checkpoint at step
     if failed: Settlement per error_class (retryable adds backoff)
     sleep 1s, ctx.renew_lease() every lease/2
  -> Settlement::ambiguous("command <id> dispatched, no ack")

inspect(ctx):
  cmd = get_command(...)
  acked   -> settle succeeded with cmd.result
  failed  -> settle as recorded
  pending/dispatched -> ask the agent GET /commands/{id}
        agent says "done"    -> record ack from its answer, settle
        agent says "never ran" -> re-dispatch the same command id
        agent unreachable    -> stay ambiguous; do not reissue
```

The last branch is the whole point: **an unreachable agent is not evidence the
effect did not happen.** A deploy that may have swapped traffic is parked, not
retried blindly.

- `modify:` `crates/sovereign/src/commands_deploy.rs` — a deploy with
  `--server <hostname>` (or an app pinned to a server) submits the job with
  `target_server`; `target_server = None` stays the local engine path.

### 11.4.4 Agent executor

- `modify:` `crates/sovereign/src/agent.rs` — `start` becomes a loop:
  1. open the local runtime (`RuntimePort` from the worker's Docker/Podman
     socket);
  2. heartbeat every 30 s with `running_commands`;
  3. long-poll commands; for each:
     - write `executed/<command_id>.json` `{"phase":"started"}` **before** the
       effect;
     - run the step through the same use case the control plane uses
       (`pull_image`/`create_container`/health probe);
     - rewrite the marker `{"phase":"finished","result":…}`;
     - ack;
  4. on start, any marker left in `started` is acked as `ambiguous` — the agent
     says "I may have done this", and inspection decides.
- `modify:` `crates/sovereign/src/commands_agent.rs` — `agent status`
  (enrolled? heartbeating? commands in flight?), `agent drain` (finish current
  commands, stop polling).

**Exit criteria.** A command dispatched to a running agent is executed once and
acked; a command dispatched to an agent that dies before acking settles the job
`ambiguous`; when the agent returns and reports "never ran", the same command
id is re-dispatched and the job completes; when it reports "done", the job
settles without repeating the effect. A stale ack is refused.

---

## 7. Phase 11.5 — Drain, decommission, and a fleet you can read

**Change.** Taking a box out of service is a command, and the fleet's versions
are visible.

**Files**

- `modify:` `crates/sovereign/src/cli.rs` — `ServerCmd::Drain { hostname }`,
  `ServerCmd::Undrain { hostname }`, `ServerCmd::Versions`.
- `modify:` `crates/sovereign/src/commands_server.rs`
  - `drain`: `drain_server` (exists), then mark `expire_commands` for that
    server so nothing new is dispatched; in-flight commands are allowed to ack.
  - `undrain`: `Draining → Healthy` (FSM edge exists).
  - `versions`: table of `hostname | status | agent_version | protocol |
    control_plane_version | mismatch`.
  - `remove`: refuse unless `Drained` or `Unreachable` (already enforced in the
    use case) **and** revoke the agent credential first.
  - `logs`: replace the stub with `LOG_FETCH` commands over the channel when a
    server is `Healthy`; keep an explicit "unavailable while Unreachable"
    error otherwise.
- `modify:` `crates/sovereign-core/src/use_cases/server.rs` — `undrain_server`;
  `decommission_server(store, id, actor)` = revoke credentials → expire
  commands → `remove_server`.
- `modify:` `crates/sovereign/src/daemon.rs` — the scheduler that picks a
  target server refuses `Draining`/`Drained`/`Unreachable`/`version_mismatch`.

**Exit criteria.** `server drain w2` stops new dispatches to `w2` and completes
in-flight ones; `server remove w2` after drain revokes the credential, and the
agent's next heartbeat is `401`; `server versions` shows the real skew.

---

## 8. Test family T12

| Test | Asserts |
|---|---|
| `an_enroll_credential_is_single_use_and_expires` | second spend is `409`; an expired one is `401` |
| `a_fingerprint_alone_authenticates_nothing` | valid fingerprint, no bearer → `401` |
| `a_heartbeat_flips_unreachable_back_to_healthy_once` | one transition, one audit event |
| `the_sweeper_marks_a_silent_agent_unreachable` | `3 × interval` boundary; no early flip |
| `a_partitioned_agent_leaves_the_job_ambiguous` | no ack, deadline reached → `ambiguous`, not `failed` |
| `an_inspection_never_reissues_a_possibly_landed_effect` | agent says "done" → settles; unreachable → stays parked |
| `a_stale_agent_ack_is_refused` | old fence → `409`, row untouched |
| `a_drained_server_receives_no_new_command` | `drain` then dispatch → refused |

All run against the in-memory SQLite adapter and an in-process agent test
double; the two-real-hosts demo is a G3 manual gate, not a unit test.

---

## 9. What this slice deliberately does not do

- No remote execution of arbitrary job kinds. The remote vocabulary is the
  five kinds in 11.4.1; an unknown kind on the agent settles
  `needs_operator` rather than guessing.
- No multi-control-plane consensus. One control plane owns the job table; the
  fleet scales workers, not writers.
- No SSH transport. SSH remains provisioning/break-glass (doc 12); the agent
  channel is HTTPS with a bearer credential.

---

## 10. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 11.1 | credential table + hashing | everything below authenticates against it |
| 11.2 | enroll handshake + agent CLI POST | produces the first `Healthy` row |
| 11.3 | heartbeat transitions + sweeper + protocol | makes `status` trustworthy |
| 11.4 | command channel + remote handlers + agent loop | the actual work |
| 11.5 | drain/undrain/versions/decommission | lifecycle polish on a working channel |


## 11. Current implementation qualification (2026-11-21)

The repository contains the credential exchange, heartbeat/command HTTP routes,
agent polling loop, and fleet sweep primitives. This P11 security increment
adds atomic enroll-token exchange in SQLite, protocol-aware heartbeat storage
and command gating, hidden token entry, private atomic local credential/config
storage, marker-path confinement, UUID validation, and a fail-closed remote
executor. The agent intentionally refuses all remote command kinds until a
real worker `RuntimePort` adapter and end-to-end effects/compensation tests are
integrated. Therefore Phase 11 is **not production complete**: command execution,
long-polling, full inspect/recovery, rate limits per authenticated server,
complete drain/decommission lifecycle, and G3 multi-host qualification remain
acceptance gates.


## 12. Continued hardening increment (2026-11-21)

The follow-on P11 increment closes a lost-ack recovery gap without claiming
that remote execution is implemented:

- A `finished` execution marker now persists the returned result as well as
  success/error metadata. This gives a restarted worker enough local evidence
  to reconstruct the acknowledgement it attempted to send.
- Startup recovery inspects `GET /commands/{id}` before sending an ack. A
  command already terminal in the control plane is marked locally confirmed;
  an active command receives the ack reconstructed from its durable marker;
  a fence mismatch is quarantined as stale. The agent never re-executes a
  command merely because the ack response may have been lost.
- Marker filenames must match the embedded UUID, unknown marker phases fail
  closed, and marker recovery is sorted deterministically.
- `sovereign agent undrain` safely removes only an owner-private regular drain
  marker. This complements, but does not replace, the operator-side
  `sovereign server undrain` transition. Because the drained agent process exits
  its polling loop, the operator must also clear the local latch and restart
  the service before the host resumes receiving commands.
- Server drain/undrain now fail closed if the command database cannot expire
  queued-but-undispatched commands. Dispatched commands are deliberately not
  expired: an effect may already have landed and its acknowledgement must
  remain admissible.
- Remote `server logs` now reports unavailable instead of returning fabricated
  placeholder log content. The `LOG_FETCH` command remains unavailable until
  a real executor is integrated.
- Server removal checks that it is already drained or unreachable, expires
  undispatched commands, and refuses removal while any dispatched command is
  unsettled. It revokes bearer credentials only after that check succeeds and
  before attempting cloud instance destruction. A failed cloud destroy
  therefore leaves an auditable row but cannot leave a still-authenticated
  agent.

Additional tests cover finished-marker result retention, local undrain, symlink
rejection, and unknown marker phases. Static invariants now cover the recovery,
undrain, truthful log behavior, credential-revocation ordering, and the guard
that blocks removal while dispatched commands remain unsettled. See
`docs/runtime/P11-validation-report.md` for the exact qualification status.

**Still not complete:** remote `RuntimePort` command execution, broker/agent
recovery integration, command long-polling and dispatch rate limits,
server-side in-flight command settlement before final removal, full drain
workflow automation, and G3 multi-host Linux qualification. This increment
must not be interpreted as production fleet readiness.


## 13. Worker runtime execution increment (2026-11-21)

This increment integrates the fleet agent with the host's configured Docker/Podman
`RuntimePort` for a deliberately narrow typed command set. It does not claim a
complete remote deployment pipeline.

Enabled operations:

- `app.describe`: accepts exactly `app_id` and `deployment_id` UUIDs, derives
the canonical `sovereign-<app_id>-<deployment_id>` name, and returns runtime
state only. Arbitrary container identifiers are never accepted.
- `log.fetch`: accepts the same UUID pair plus a bounded tail (`1..=500`), an
optional non-negative Unix timestamp, and an optional bounded substring filter.
It is non-following, caps individual lines at 16 KiB and the aggregate result
at 256 KiB, and reports truncation explicitly.
- `app.stop`: accepts the UUID pair and a timeout of `1..=300` seconds. It
inspects before stopping, avoids repeating a stop when the container is already
stopped, and inspects again before acknowledging success.

All operations connect through `connect_runtime()` at execution time, so Docker/
Podman daemon reconnection does not require an agent-process restart. Runtime
errors are returned as failed command outcomes; no synthetic success is
created. The command parameters use deny-unknown-fields schemas and are capped
at 16 KiB before deserialization.

`deploy.remote`, `rollback.remote`, arbitrary shell/exec, and unknown command
kinds remain rejected. The control-plane deploy/rollback handlers still need a
complete typed step protocol, image resolution/build contract, health-check,
proxy promotion, and compensation/inspect implementation. The CLI `server logs`
command also still needs a command producer/settlement handler to expose the
new `log.fetch` worker operation end-to-end.

Unit tests were added for canonical-name derivation, filtered non-follow logs,
stop verification, already-stopped idempotency, UTF-8-safe truncation, malformed
parameters, and rejection of deploy/unknown command kinds. Static invariants and
prior P09/P10/P11 SQLite exercises pass. Rust compilation and execution of the
new tests remain unverified in environments without Cargo/rustc.

**Qualification:** this is a real but intentionally restricted worker executor;
Phase 11 remains **not production complete** until deploy/rollback orchestration,
command producers for operator-facing APIs, full rate limiting, and two-host G3
qualification are complete.


## 14. Remote operator operations and recoverable command delivery (2026-11-21)

This increment connects the supported worker operations to durable control-plane
jobs and closes a lost-poll-response hole in the command queue. It remains a
restricted operation surface; it is not the full remote deployment pipeline.

### 14.1 Operator command producers

- `sovereign server logs <hostname> --app-id <UUID> --deployment-id <UUID>
  --lines <1..=500>` submits a durable `log.fetch` job.
- `sovereign server stop <hostname> --app-id <UUID> --deployment-id <UUID>
  --timeout-seconds <1..=300>` submits a durable `app.stop` job.
- Both producers require an `Agent` or `Canary` server in `Healthy` state,
  require the deployment to exist and be `Healthy`, require the deployment's
  `app_id` to match the explicit app UUID, and verify that the deployment's
  originating job has `target_server` equal to the requested host. Missing
  origin evidence is a refusal, not a best-effort fallback.
- A normal fenced engine job is persisted first. Its registered remote-command
  handler derives the command UUID from `(job_id, fencing_token)`, enqueues
  exactly that typed command, and waits for a terminal agent acknowledgement.
  An ambiguous persistence/acknowledgement outcome is parked for inspection;
  the handler does not mint another command identity to make the timeout go
  away.
- The `app.describe`, `app.stop`, and `log.fetch` handlers are registered. The
  operator-facing producers delivered here are `server logs` and `server stop`;
  `app.describe` remains an internal typed operation without a public producer.

### 14.2 Lost poll response and delivery lease

Migration `0048_agent_command_delivery_lease.sql` adds
`delivery_lease_until` and `delivery_count` to `agent_command`.

- The poll query returns `pending` commands and `dispatched` commands whose
  delivery lease has expired. The handler uses an atomic compare-and-set claim,
  preserving the original command UUID and fencing token on redelivery.
- The current HTTP poll route sets a 30-second delivery lease. A competing
  poller cannot claim the same command before expiry; after expiry it can
  redeliver the same durable command row. A successful terminal ack clears the
  delivery lease.
- The agent creates its `started` execution marker with exclusive file
  creation (`O_CREAT|O_EXCL`, mode `0600`, no-follow). If a redelivered command
  already has a marker with the same command UUID and fence, the agent refuses
  to execute the side effect again. A mismatched or unsafe marker fails closed.
- An interrupted worker is recovered through marker inspection at agent
  startup. A `started` marker remains an ambiguous outcome; a `finished` marker
  carries the recorded result and can reconstruct the acknowledgement.

This is **at-least-once HTTP delivery with a durable local execution-start
barrier**, not a claim of universal exactly-once effects. The guarantee depends
on preserving the agent's private marker state across process restarts. Loss,
rollback, cloning, or replacement of that state requires operator recovery;
external runtime effects are never inferred from a missing local marker alone.

### 14.3 Engine lease ownership

The remote-command handler renews its engine job lease while waiting for the
agent. If renewal is stale, absent, or storage-ambiguous after a command has
been persisted, the handler stops waiting and reports an ambiguous outcome.
It does not continue polling as though it still owns the job. This prevents a
slow remote operation from silently outliving the handler's engine lease and
being reissued under a successor fence.

The handler's wait budget for `app.stop` is derived from the validated
`timeout_seconds` plus 30 seconds for transport/ack settlement. The durable job
deadline and CLI observation timeout add further bounded margins, so the
supported 300-second stop maximum is not abandoned after the former fixed
45-second handler timeout or 90-second job deadline.

### 14.4 Current acceptance boundary

The source-level and SQLite contract checks exercise the command producer
contracts, origin-host authorization, command-fence identity, delivery-lease
expiry, same-ID redelivery, marker exclusivity, and the engine-lease renewal
path. These checks do not replace Rust compilation or the real two-host G3
test family.

Still outstanding: run rustfmt, Clippy, all Rust unit/integration tests, and the
full Linux multi-host fault matrix; qualify concurrent agent-process behavior
and state-volume loss; complete remote deploy/rollback orchestration; add
operator-facing `app.describe`/inspection workflows; and test long-running
commands under a realistic agent restart/partition. P11 remains **not
production complete** until those gates pass.


## 15. Per-server agent process fencing (2026-11-21)

This increment adds a process-ownership lease so a copied bearer credential
cannot be used by two independently started agent instances to concurrently
poll or settle commands. It is a control-plane fence, not a proof that an
external runtime side effect can be revoked after it has started.

### 15.1 Local and remote ownership

- The agent opens `agent.lock` beneath its private state directory with
  `O_NOFOLLOW|O_CLOEXEC`, requires a regular single-link `0600` file, and
  holds a non-blocking exclusive kernel `flock` for its process lifetime.
- Each agent process generates a fresh random instance UUID and claims
  `/api/v1/agent/session` before marker recovery or command polling. The
  control plane stores the active UUID, monotonically increasing epoch, and
  lease expiry on the server row. The lease is 180 seconds in the HTTP
  contract; heartbeats renew it every 30 seconds.
- A live different instance cannot claim the same server. A takeover after
  expiry increments the epoch, including when the same instance UUID is
  presented again after expiry. This prevents expired-session resurrection.
- Heartbeats, command polls, command inspection and acknowledgements carry the
  instance UUID and epoch. Poll claims and ack writes check the session inside
  the SQLite write transaction; a stale process cannot claim or settle work
  after a successor's epoch is committed.
- Draining hosts may renew/recover and acknowledge already-dispatched work,
  but new command claims remain restricted to Healthy hosts.
- The session is released on normal exit. A crash leaves the lease to expire;
  a successor can then take over and receive a higher epoch.

### 15.2 Verification added

- Migration `0049_agent_instance_lease.sql` adds the server-side identity,
  epoch and expiry fields plus a partial lookup index.
- Storage methods implement claim, renew, verify and release with bounded TTLs
  and compare-and-set identity checks. Non-SQLite storage adapters fail closed
  until they implement the same contract.
- Command poll claims obtain SQLite's write reservation before reading due
  commands and update delivery lease, dispatch count and state atomically.
- Command acknowledgement obtains the write reservation before the session
  check, job-fence check and terminal-state CAS. This serializes acknowledgement
  settlement against a newer session takeover.
- Regression tests cover one-live-instance admission, lease renewal, takeover,
  same-UUID epoch renewal after expiry, stale release/ack rejection, and same-ID
  command redelivery to the successor instance.
- The local flock is an additional guard for processes sharing one state
  directory; non-Unix builds fail closed until an equivalent OS lock exists.
  It does not replace server-side fencing across separate hosts.
- The lease is authoritative only within the same transactional database. This
  SQLite implementation qualifies a single control-plane writer, not multiple
  independent control-plane replicas with separate SQLite files. A future HA
  control plane must place the lease and command claim/ack transactions in one
  shared strongly consistent store (for example a serializable PostgreSQL
  primary) or provide an equivalent consensus-backed fencing service.

### 15.3 Limits and acceptance boundary

The session fence prevents new control-plane operations from an old epoch. It
cannot retroactively cancel a Docker/Podman operation already accepted by an
agent before that agent learned it had been fenced. The currently enabled
operations are deliberately narrow (`app.describe`, bounded `log.fetch`, and
verified idempotent `app.stop`); deploy/rollback remain disabled. For future
non-idempotent effects, the runtime adapter must bind an operation-specific
fence/idempotency key into the durable effect protocol, not rely solely on an
HTTP session check.

Static source invariants and standalone SQLite contract exercises pass for this
increment. Rust compilation, Rust tests, Clippy, and real multi-host Linux
qualification remain unexecuted in this environment. P11 remains **not
production complete** pending those gates, deploy/rollback orchestration, and
operator-facing inspection of arbitrary pending/ambiguous command rows. Runtime
workload inspection through `server inspect` is added in section 16.


## 16. Operator-facing remote runtime inspection (2026-11-21)

This increment exposes the already-registered typed `app.describe` worker
operation through the `sovereign server inspect` CLI. The operation is
persisted as an ordinary durable job, is targeted to the named healthy Agent
or Canary, and is settled through the existing session-fenced command channel.

Example:

```text
sovereign server inspect worker-01 --app-id <APP_UUID> --deployment-id <DEPLOYMENT_UUID>
```

The producer reuses the same host-origin proof as `server logs` and
`server stop`: the deployment must exist, belong to the supplied app, and its
originating job must target the requested server. Missing origin evidence is a
refusal. Read-only inspect and log requests may target `Starting`, `Healthy`,
or `Failed` deployments so an operator can diagnose a failed deployment;
`app.stop` remains restricted to `Healthy` deployments. `Pending`, `Building`,
`Pushing`, and `RolledBack` records are not accepted by these remote operation
producers because they do not establish a live runtime object under the current
contract.

The operation returns observed runtime state from Docker/Podman via
`RuntimePort`; it does not change deployment database status or assert health.
A `running` result is not equivalent to an application health check. The
control plane must continue to distinguish container liveness, app health, and
traffic promotion. `--dry-run` previews inspect/log dispatch without creating a
job or contacting the worker, because these commands persist an audit/job row
and perform remote I/O even though their runtime effects are read-only.

Deploy and rollback remain disabled. Their worker command protocol still
requires operation idempotency, durable deployment identity, image resolution,
container spec transfer without disclosing secrets, health-check evidence,
proxy promotion, and compensation/inspect semantics. The existing legacy
`RemoteDeployHandler` and `RemoteRollbackHandler` are not an acceptable basis
for enabling those effects until they use the current fenced delivery/session
contract and a tested saga.

## 17. Durable remote deployment saga (P11.13–P11.20, 2026-11-21)

The remote deployment path now has a durable, immutable, generation-fenced saga record and append-only event ledger (migration `0050`). The typed spec binds app, deployment, target server, creating job fence, requested image, app port, health path/timeout and blue-green strategy. SQLite rejects secret/environment/mount fields, mutable image tags at `image_pulled`, missing container identity at `container_created`, incomplete health proof at `health_verified`, and unproven compensation.

The current operator-facing remote deploy handler creates/reuses the deployment row and saga intent, then parks before any agent effect. This is deliberate. The present worker executor has no deploy/create/start handler, there is no authenticated artifact/secret transfer, and remote proxy promotion still lacks an activation/receipt protocol. Remote promotion is therefore blocked in the domain state graph and SQLite triggers; a numeric proxy generation is not a remote route receipt. `rollback.remote` remains fail-closed.

A 60-second bounded recovery job parks sagas older than 120 seconds in `needs_operator`; it does not retry unknown effects or claim compensation. A future implementation must add exact-host effect inspection, idempotent operation keys, a remote upstream prepare/commit/readback receipt, authenticated secret delivery, and evidence-backed compensation before opening the remaining transitions.

See [`docs/runtime/P11-deployment-saga.md`](../../runtime/P11-deployment-saga.md) for the exact phase assessment, evidence contracts, and 16-case Linux G3 acceptance matrix. Static source/SQLite checks pass, but Rust compilation/tests/Clippy and live multi-host G3 were not run; P11 remains **not production complete**.



## 18. Nginx remote-upstream candidate parity (P11.23, 2026-11-22)

Nginx now renders the same typed remote-upstream intent into a read-only mTLS candidate format. This closes the adapter-level candidate-builder asymmetry with Caddy; it does not close the deployment or promotion protocol. The Nginx builder validates the remote descriptor, verifies installed identity fingerprints, uses no-follow bounded file reads, zeroizes the key after hashing, and emits explicit upstream TLS verification/SNI/client-certificate directives. Its config is returned as `RemoteRouteConfigFormat::NginxHttpSnippetV1` and does not touch the live vhosts file.

Remote activation remains disabled. The candidate has not been tested against the exact production Nginx build or a real remote agent certificate; there is no Nginx version/module preflight, authoritative remote descriptor factory, remote generation commit/readback receipt, external health probe or rollback proof. Rust tests and Linux G3 qualification remain outstanding until executed with the pinned toolchain and target hosts.


## 19. Step-scoped command identity and worker deploy primitives (P11.25a/b, 2026-11-22)

P11.25a adds the durable identity substrate required before the remote deployment executor can emit multiple side-effect commands from one job attempt. Before this increment, the `agent_command` natural key was `(job_id, fencing_token)`, which made a job fence capable of representing only one command. That is insufficient for an ordered deployment sequence such as image pull, container create, container start, health verification, and later compensation.

Migration `0051_agent_command_step_key.sql` rebuilds the command table with `step_key` and the unique key `(job_id, fencing_token, step_key)`. Existing rows are preserved byte-for-byte for their IDs and assigned the explicit `legacy` namespace. The historical `derive_command_id(job_id, fencing_token)` function retains its original UUIDv5 input, and `derive_step_command_id` maps `legacy` to that original identity so deployed command rows and local execution markers remain addressable.

New step keys are 1–64 lowercase ASCII characters, start and end with an alphanumeric character, and otherwise permit only `.`, `_`, and `-`. The storage adapter validates both the canonical step key and its UUIDv5 command ID before insert. Enqueue is idempotent per `(job_id, fencing_token, step_key)`; an existing key cannot be rebound to another server, kind, step or parameter payload. Remote command handlers now support an explicit `step_key` independent of command kind through `new_with_step_key`; the compatibility constructor uses command kind as the step key for existing one-command operations. This lets a workflow distinguish multiple steps that intentionally use the same command kind.

Agent execution markers now bind the command UUID and fence to the step key, command kind, and SHA-256 digest of the exact `params_json` bytes. The marker retains those fields across the `started` → `finished` replacement. A redelivery that reuses a marker but changes the step, kind, or parameter digest is rejected before any runtime operation. The agent still never replays a command whose local effect marker already exists.

### Verification in this environment

- Migration 0051 was applied to a SQLite database containing pre-existing command rows; historical command IDs and rows survived in the `legacy` namespace.
- The SQLite exercise verified two different steps under one job fence, duplicate-step rejection, and invalid step-key rejection.
- P11.25a static contracts verify deterministic step identity, explicit step/kind separation, legacy compatibility, parameter immutability, and marker binding (15 source contracts). P11.25b adds 27 worker deploy source contracts.
- Full Rust formatting, compilation, tests, and Clippy remain unverified because `cargo`, `rustc`, and `rustfmt` are unavailable in this environment.

### Deliberate boundary

P11.25a is the durable command-identity foundation. P11.25b adds four typed worker-side operations: digest-pinned image pull, ownership-bound container create/adoption, exact-ID start/readback, and bounded health verification. Each handler verifies the canonical deployment-spec digest and the authenticated command server/fence; generated receipts carry deployment identity, fence, step and spec hash. Runtime calls have explicit deadlines, and a timeout after a mutating call is treated as ambiguous rather than proof of failure. The create handler only adopts an exact-label, exact-image container in `created` or `running` state, and all published ports must be one nonzero loopback binding.

This still does **not** enable deployment. The control-plane `deploy.remote` handler remains parked before agent-side effects and does not enqueue these step commands. The worker command handlers are not yet connected to a durable saga-step dispatcher with per-effect persisted receipts, authoritative reinspection after lost acknowledgements, or compensation. The current command spec also does not carry a caller-approved runtime resource profile, so resource-limit policy must be integrated before production dispatch. Proxy activation, traffic promotion, rollback, crash recovery and Linux G3 qualification remain blockers. Do not infer that P11.25 or P11 is production complete from these worker-side primitives.
