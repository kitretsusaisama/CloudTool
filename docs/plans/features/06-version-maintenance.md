# 06 — Version maintenance: fix what is broken, then make it a policy

**Features:** F4 (self-update, channel policy, evidence).
**Test family:** part of T6 + a dedicated trust suite.
**Gate:** G2.
**Depends on:** doc 01 (the `self_update` job kind).

**Operator decision D5:** channels `stable` + `rc` + `nightly`, persisted per
host; **manual apply**; a scheduled check **reports** and never applies.

---

## 1. Current state (verified)

Update is the most *complete* of the owed features — and it carries four live
defects that make it unsafe to rely on.

| Thing | State | Evidence |
|---|---|---|
| `update check\|apply\|rollback\|history` | **all four exist** | `cli.rs:1169-1213`, `commands_update.rs` |
| Cosign verification in the apply path | **wired and fail-closed** — public-key or keyless, pinned identity/issuer | `http_update.rs:49,62,166-173,212`; `verify.rs:68-95,187-203,216-248` |
| Atomic swap | yes, with a backup of the previous binary | `http_update.rs:235-240` |
| Post-update doctor | yes — spawns the **new** binary as `doctor --level basic --format json`; on failure it rolls back and exits | `commands_update.rs:244-278`, `:184-214` |
| Channel persistence | **none** — per invocation only | `UpdateChannel` at `ports/update.rs:9-24`; "V0 supports `Stable` only" |
| Version pinning | **none** | — |
| Scheduled check | **none.** No update job kind exists | `domain/job.rs:259-270` |
| Rollback evidence | **none** — no reason, no "rolled back from" | `0004_update_history.sql` |
| Fleet version view | **none** | — |
| **V4** target triple | CLI derives `{arch}-{os}-{env}` → `x86_64-linux-gnu`; release manifests use `x86_64-unknown-linux-musl` → **the artifact lookup cannot match** | `commands_update.rs:372-386` vs `ports/update.rs:117` |
| **V5** unreachable manifest | treated as "no update available", **exit 0** | `commands_update.rs:44-52` |
| **V6** rolled-back rows | `list_updates` filters `WHERE rolled_back_at IS NULL`, so a rolled-back update **disappears from history** | `storage-sqlite/src/lib.rs:928` |
| **V11** mock verification | `MockUpdate::fetch` verifies **nothing** | `mock_update.rs:57-81` |

### What is *not* still wrong

The earlier master plan's claim that "nothing verifies the cosign signature" is
**stale**. `HttpUpdate::new` constructs `CosignCli::from_env()`
(`http_update.rs:49`) and `fetch` refuses an unsigned artifact
(`UpdateError::UnsignedArtifact`, `:166-173`). What remains is a *second-order*
weakness: the SHA-256 is compared against `artifact.binary_sha256`, a field of
the same manifest being trusted (`:193-199`). Cosign is what makes that
meaningful; if cosign is misconfigured, the SHA check becomes self-referential.

---

## 2. Phase 06.1 — Fix the four live defects first

Do not build a policy engine on top of an update path that cannot find its own
artifact.

### 06.1.1 — **V4**: the target triple

**Files**

- `modify:` `crates/sovereign/src/commands_update.rs:372-386` — replace the
  hand-built `{arch}-{os}-{env}` with the **Rust target triple the binary was
  compiled for**, exposed at build time:
  - `build.rs` emits `cargo:rustc-env=SOVEREIGN_TARGET_TRIPLE={TARGET}`;
  - the CLI reads `env!("SOVEREIGN_TARGET_TRIPLE")`.
- `modify:` `crates/sovereign-core/src/ports/update.rs:117` — the manifest's
  artifact key stays the Rust triple; add a unit test that the CLI's lookup key
  equals the key the release workflow publishes (`cargo-dist` targets in the
  workspace `Cargo.toml`).
- `modify:` `.github/workflows/release.yml` — a job that asserts the published
  manifest key set equals the `cargo-dist` target set. This is the test that
  would have caught V4 in the first place.

**Exit criteria.** `update check` against a real release manifest resolves an
artifact for every published target; a doctest/unit test pins the triple string.

### 06.1.2 — **V5**: an unreachable manifest is not "up to date"

**Files**

- `modify:` `crates/sovereign/src/commands_update.rs:44-52` — a fetch failure is
  a **failure**: exit non-zero, print the error, and set a distinct exit code
  (`AppExit::Unavailable`), so a monitoring loop can tell "no update" from "I
  could not ask". The current behaviour makes a broken network look like a
  healthy, patched host.
- `modify:` `crates/sovereign/src/exit.rs` — add the code and its doc.

**Exit criteria.** With `SOVEREIGN_UPDATE_MANIFEST` pointing at a closed port,
`update check` exits non-zero and says why.

### 06.1.3 — **V6**: history must show the rollback

**Files**

- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs:928` — `list_updates`
  stops filtering. Add `list_rolled_back_updates` only if a caller needs it; the
  default list shows everything with its `rolled_back_at`.
- `modify:` `crates/sovereign/src/commands_update.rs:329` and `cli.rs:1208-1212`
  — `update history` renders a `rolled_back` column; `--include-rolled-back`
  becomes unnecessary and is not added.

**Exit criteria.** An applied-then-rolled-back update appears in history with its
rollback timestamp.

### 06.1.4 — **V11**: the mock must not bypass trust

**Files**

- `modify:` `crates/sovereign-update/src/mock_update.rs:57-81` — `MockUpdate`
  gains a `Verifier` field and calls it, exactly as `HttpUpdate` does. A test
  double that skips the security check is a test suite that asserts a property
  the production path does not have.
- `modify:` `crates/sovereign-update/tests/update_trust.rs` — a case where the
  mock serves an unsigned artifact and the apply **fails**.

**Exit criteria.** No `UpdatePort` implementation in the tree returns artifact
bytes that were not verified.

---

## 3. Phase 06.2 — Policy: channel, pin, apply policy

**Change.** The host remembers what it is allowed to follow.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0033_update_policy.sql`

```sql
CREATE TABLE IF NOT EXISTS host_update_policy (
    id            INTEGER PRIMARY KEY CHECK (id = 1),   -- singleton, like proxy_route_state
    channel       TEXT NOT NULL DEFAULT 'stable' CHECK (channel IN ('stable','rc','nightly')),
    pinned_version TEXT,          -- NULL = follow the channel
    apply_policy  TEXT NOT NULL DEFAULT 'on_request'
                  CHECK (apply_policy IN ('never','on_request','auto')),
    check_interval_secs INTEGER NOT NULL DEFAULT 86400,
    updated_at    INTEGER NOT NULL,
    updated_by    TEXT NOT NULL
);

-- Evidence: a host that rolled back must not look like a host that never updated.
ALTER TABLE update_history ADD COLUMN rolled_back_from TEXT;
ALTER TABLE update_history ADD COLUMN rollback_reason TEXT;
ALTER TABLE update_history ADD COLUMN rolled_back_by TEXT;
```

- `modify:` `crates/sovereign-core/src/ports/update.rs` — the policy is part of
  the port's read surface (`policy()` / `set_policy()`), not a CLI-local setting.
- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — the adapter, with the
  same singleton pattern as `proxy_route_state` (`0027`).
- `modify:` `crates/sovereign/src/commands_update.rs` — `update policy set|show`,
  `update pin <version>`, `update unpin`.
- `modify:` `crates/sovereign/src/commands_update.rs:97-235` — `apply` **refuses**
  a target outside the host's channel, and refuses a version older than the
  pinned one unless `--force` is given with an audit reason.

**`apply_policy = auto` is parsed but returns a clear "not permitted in this
release" error** (D5). The field exists so the schema does not need a migration
when it is enabled; the daemon never swaps its own binary unattended. Encoding
an unimplemented policy as a runtime refusal, rather than as an absent field, is
what makes the decision auditable later.

**Exit criteria.** `policy set --channel rc` persists and survives a restart;
`apply --channel stable` on an `rc` host is refused; the singleton refuses a
second row.

---

## 4. Phase 06.3 — The update becomes a job

**Change.** A foreground CLI call that swaps a binary is the one operation that
must not die half-done.

**Files**

- `modify:` `crates/sovereign-core/src/domain/job.rs` — `job_kind::SELF_UPDATE = "self_update"`.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `SelfUpdateHandler` with
  checkpointed steps:

| Checkpoint | Meaning |
|---|---|
| `fetched` | artifact downloaded to staging, digest verified, cosign verified |
| `staged` | binary written to `<exe>.new`, permissions set, fsync'd |
| `swapped` | atomic rename performed; the previous binary kept as `<exe>.old` |
| `doctor_passed` | the **new** binary ran `doctor --level basic` successfully |

- `modify:` `crates/sovereign/src/commands_update.rs` — `apply` submits the job
  and returns. `--wait` delegates to job-wait.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `inspect`, which is **not**
  `run`: it compares the running binary's version to the recorded `to_version`
  and to `<exe>.old`. `swapped` + wrong version ⇒ `needs_operator`; there is no
  safe automatic re-swap of a running control plane.
- `modify:` `crates/sovereign-core/src/use_cases/update.rs` — the residue
  reconcile (`commands_update.rs:123`) moves into the handler's first step, so a
  crash between `staged` and `swapped` is cleaned up by the retry rather than by
  a human reading a `.new` file.

**Sub-phases**

- **06.3.1** — submit + steps + checkpointing, `--no-swap` preserved for staging
  only.
- **06.3.2** — resume semantics: a job that finds `<exe>.new` already at the
  target digest skips `fetched`; one that finds the swap already done proceeds to
  `doctor_passed` instead of swapping twice.
- **06.3.3** — the daemon restart problem, stated honestly: swapping the binary
  of a **running** daemon does not take effect until it restarts. The handler
  therefore finishes with a recorded `restart_required` flag rather than
  pretending. `sovereign update apply --wait` exits `AppExit::Partial` with
  *"applied; restart required"*.

**Exit criteria.** Killing the daemon mid-`staged` and restarting resumes to a
correct end state; `sovereign job status <id>` reports `restart_required`
honestly; the previous binary is recoverable at `<exe>.old`.

---

## 5. Phase 06.4 — Scheduled check, report-only

**Change.** A fleet stops drifting one host at a time.

**Files**

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `UpdateCheckHandler`
  (`job_kind::UPDATE_CHECK = "update.check"`), scheduled from
  `host_update_policy.check_interval_secs` (default 24 h, floor 1 h).
- `modify:` `crates/sovereign-core/src/use_cases/update.rs` — a check **publishes
  a `PlatformEvent::UpdateAvailable`** (doc 05) and writes a row; it never
  stages a binary. With `apply_policy = on_request` the event is the whole
  effect.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — a check that cannot reach the
  manifest settles `failed_retryable` (the engine backs off); it must not settle
  `succeeded` with "up to date" (the server-side form of V5).

**Exit criteria.** With a newer release published, a scheduled check emits one
`UpdateAvailable` event per version (not per tick — the dedupe key is
`update:<version>:<channel>`); a manifest outage produces a retryable failure,
never a false "up to date".

---

## 6. Phase 06.5 — Rollback evidence and the fleet view

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/update.rs` — the rollback record
  writes `rolled_back_from`, `rollback_reason`, `rolled_back_by`. `rollback`
  gains `--reason` (required for a non-interactive invocation) and attributes
  the actor.
- `modify:` `crates/sovereign/src/commands_update.rs:283-305` — the ignored
  `--manifest` flag is removed; the command reads the recorded row instead.
- `modify:` `crates/sovereign-proto/src/lib.rs` — `ServerSummary` gains
  `version`, `channel`, `pinned_version`, `behind: bool`.
- `modify:` `crates/sovereign/src/daemon.rs` — populate them from the heartbeat's
  `agent_version` (`daemon.rs:454`) joined with each host's policy.
- `new:` `crates/sovereign/src/commands_server.rs` — `sovereign server versions`
  (doc 11 owns the server table; this reads it).

**Exit criteria.** `sovereign update history` shows, for a rolled-back update,
what it rolled back from and why; `sovereign server versions` prints each host's
version, channel and whether it is behind the published release.

---

## 7. What this document deliberately does not do

- Unattended auto-apply (D5).
- Delta/patch updates. Whole-binary replacement stays.
- A/B boot slots (systemd `TryExec`/boot counting). The `<exe>.old` file plus the
  post-update doctor is the v1 safety net.
- Downgrading below the recorded schema version. A forward-only migration means a
  binary that wrote a schema cannot be rolled back past it; `rollback` refuses
  with that reason rather than corrupting the database.
