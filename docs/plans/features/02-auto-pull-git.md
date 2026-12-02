# 02 — Auto-pull: git source model, webhook enqueue, poll fallback

**Features:** F1 (auto-pull), the git half of the write path.
**Test family:** T8 (shared with doc 03).
**Gate:** G1.
**Depends on:** doc 01 (a deploy must be a job before a webhook can enqueue one).

**Operator decision D1:** webhook **and** poll. The webhook is the fast path; the
poll is the fallback for a remote that cannot reach the host.

**Operator decision D2:** both build models per app. `pull` resolves an image by
**digest**; `build` runs an on-host build (doc 04).

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| `sovereign-git` public API | `clone`, `checkout`, `ls_remote`, `latest_commit` — **no `fetch`/`pull`** | `crates/sovereign-git/src/lib.rs:75,118,127,160` |
| `sovereign-git` used by the binary | **no.** No crate depends on it; `Cargo.lock:4086` has zero dependents | `crates/sovereign/Cargo.toml:49,55,59` (update, cloud, notify only) |
| Git persistence | columns only: `app.git_repo` (`0001_init.sql:20`), `app.source_repo`, `app.source_branch` (`0007_app_deploy_mode.sql:6-7`, recreated `0008:22-23`). **No commit tracking, no ref state** | — |
| `deploy_mode: pull` | deploys `app.image_ref` as pinned at app-create time — no git source, no "newer commit" rule | `webhook.rs:594-599` → `dispatch_pull` |
| `deploy_mode: build` | **records a failed deployment.** No executor | `webhook.rs:768-789` → `queue_record_failure` |
| Webhook → deploy | fire-and-forget `tokio::spawn` (`webhook.rs:699`), lost on restart | doc 03 |
| Digest resolution | none. A tag is deployed as a tag | — |

### The crate's own status line, verbatim

`crates/sovereign-git/src/lib.rs:7-11`:

> STATUS: not yet wired into the binary. The `build` deploy mode has no executor
> in V0 … nothing in `crates/sovereign` depends on it yet, and `sovereign deploy`
> will not clone a repository.

That comment is the plan's starting point. Phase 02.0 makes it false.

---

## 2. Phase 02.0 — Wire the crate, and fix what makes it unsafe to wire

**Change.** Make `sovereign-git` a real dependency and remove the three things
that make it unsafe to call from a daemon.

### 02.0.1 — the dependency

**Files**

- `modify:` `crates/sovereign/Cargo.toml` — add `sovereign-git = { path = "../sovereign-git" }`
- `modify:` `crates/sovereign-git/src/lib.rs:1-11` — delete the STATUS comment and
  replace it with the one-line contract ("wraps the system `git` binary; every
  call is bounded and non-interactive").

### 02.0.2 — **V8**: stop mutating the process environment

**Defect.** `clone` and `ls_remote` call `std::env::set_var("GIT_SSH_COMMAND", …)`
(`lib.rs:81`, `:132`). That is a process-global write. Two concurrent clones —
which auto-pull makes routine — race, and one of them uses the other's key. It
is also `unsafe` in the 2024 edition's model and will not survive the next
edition bump.

**Files**

- `modify:` `crates/sovereign-git/src/lib.rs` — `git_cmd` gains a
  `ssh_key_path: Option<&Path>` parameter and sets the variable **on the
  `Command`**, not on the process:
  `cmd.env("GIT_SSH_COMMAND", …)`. Delete both `set_var` calls.
- `modify:` `crates/sovereign-git/src/lib.rs` — drop the dead `repo_url` branch at
  `:46-50` (it is a no-op: `if … { }`).
- `new:` a unit test in the same file asserting two concurrent `git_cmd` calls
  with different keys do not observe each other's `GIT_SSH_COMMAND`. A pure
  `Command`-inspection test is enough; it does not need a real remote.

### 02.0.3 — bound every call

**Files**

- `modify:` `crates/sovereign-git/src/lib.rs` — `git_cmd` gains
  - a **timeout** (`DEFAULT_TIMEOUT = 120s` for clone, `30s` for `ls-remote`/
    `rev-parse`), enforced by spawning and reaping on expiry;
  - a **stdout/stderr size cap** (8 MiB combined), because `ls-remote` against a
    pathological remote can stream unboundedly;
  - `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never` so a credential prompt in
    a daemon becomes a fast failure, not a hung child process holding a job;
  - `-c core.hooksPath=/dev/null` and `-c core.fsmonitor=false` — a cloned repo
    must never be able to run a hook in the daemon's context.
- `modify:` `crates/sovereign-git/src/lib.rs` — `clone` keeps `--depth 1
  --branch`; add `--single-branch --no-tags`, and reject a branch name that is
  not a valid ref (`git check-ref-format`, run through the same bounded path)
  **before** it reaches argv.

### 02.0.4 — add the missing verb

**Files**

- `modify:` `crates/sovereign-git/src/lib.rs` — new
  `pub fn fetch_checkout(path: &Path, commit: &str, key: Option<&[u8]>) -> Result<(), GitError>`.
  For an existing clone: `git fetch --depth 1 origin <commit>`, then
  `git checkout --detach FETCH_HEAD`. This is the poll path and the
  "webhook named a commit we have not seen" path. `clone` alone cannot serve
  them: re-cloning per commit throws away the disk layout and makes the deploy
  idempotency key meaningless.
- `modify:` `crates/sovereign-git/src/lib.rs` — new
  `pub fn resolve_commit(path: &Path, refspec: &str) -> Result<String, GitError>`
  (`git rev-parse <refspec>^{commit}`), so a branch name is resolved to a SHA
  exactly once, at the edge.

**Exit criteria.** `cargo test -p sovereign-git` green; a unit test asserts the
`Command` carries `GIT_TERMINAL_PROMPT=0`, a timeout, and a per-call
`GIT_SSH_COMMAND`; no `set_var` remains in the crate.

---

## 3. Phase 02.1 — Persist the source

**Change.** An app can declare where its code lives, and the daemon remembers
what it last saw and last deployed.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0030_git_source.sql`

```sql
CREATE TABLE IF NOT EXISTS git_source (
    app_id               BLOB PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
    repo_url             TEXT NOT NULL,
    ref                  TEXT NOT NULL DEFAULT 'refs/heads/main',
    key_secret_ref       TEXT,              -- secrets-store key, never the key
    subpath              TEXT,              -- monorepo root, e.g. "services/api"
    auto_pull            INTEGER NOT NULL DEFAULT 0 CHECK (auto_pull IN (0,1)),
    poll_interval_secs   INTEGER,           -- NULL = no poll
    last_observed_commit TEXT,
    last_deployed_commit TEXT,
    force_push_redeploys INTEGER NOT NULL DEFAULT 0 CHECK (force_push_redeploys IN (0,1)),
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_git_source_poll
    ON git_source(app_id) WHERE poll_interval_secs IS NOT NULL;

-- What exact bytes ran. A tag can be repushed; a digest cannot.
ALTER TABLE deployment ADD COLUMN image_digest TEXT;
```

- `modify:` `crates/sovereign-core/src/domain/app.rs` — `GitSource` domain type
  next to `SourceConfig` (`:118-136`). `key_secret_ref` is an opaque ref; the
  key itself is resolved through `SecretsPort` at use time and dropped.
- `modify:` `crates/sovereign-core/src/ports/storage.rs` — `get_git_source`,
  `upsert_git_source`, `delete_git_source`, `list_pollable_sources`,
  `record_observed_commit`, `record_deployed_commit` (the last two are CAS on
  the previous value so an out-of-order writer is refused, not silently applied).
- `new:` `crates/sovereign-storage-sqlite/src/git_source.rs` — the adapter.
- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — module registration.

**Exit criteria.** A round-trip test for each storage method; the CAS test
asserts that recording an *older* observed commit than the stored one is
refused.

---

## 4. Phase 02.2 — `sovereign source`

**Change.** The operator surface. `sync` **observes only** — it never deploys.
That separation is what lets an operator ask "what would auto-pull do?" without
doing it.

**Files**

- `new:` `crates/sovereign/src/commands_source.rs`

```
sovereign source add <app> <repo-url>
    [--ref refs/heads/main] [--key-secret <name>] [--subpath <dir>]
    [--auto-pull] [--poll <seconds>] [--force-push-redeploys]
sovereign source list [<app>]
sovereign source sync <app>          # fetch + report observed commit; no deploy
sovereign source remove <app>
```

- `modify:` `crates/sovereign/src/cli.rs` — `Cmd::Source { cmd }` + `SourceCmd`.
- `modify:` `crates/sovereign/src/commands.rs` — dispatch arm; `add`/`remove`
  enter the `--dry-run` gate, `list`/`sync` do not (sync mutates nothing —
  document that in the gate comment, as `job list` does at `commands.rs:108-112`).
- `modify:` `crates/sovereign/llms.txt` — the `sovereign source` section.

**Exit criteria.** `source add` stores the row and never dereferences the key;
`source sync` prints `{ref, observed_commit, deployed_commit, would_deploy}` and
writes only `last_observed_commit`; `--dry-run source add` prints the intent and
writes nothing.

---

## 5. Phase 02.3 — Auto-pull enqueue

**Change.** The webhook enqueues a **job**, not a `tokio::spawn`.

**Files**

- `modify:` `crates/sovereign/src/webhook.rs` — `dispatch_pull` submits
  `NewJob { kind: job_kind::DEPLOY, target_scope: Job::app_scope(app.id),
  idempotency_key: "deploy:<app_id>:<commit>", params: {commit, repo, source:"webhook"} }`
  and returns the job id. Delete the `tokio::spawn` at `:699`.
- `modify:` `crates/sovereign/src/webhook.rs` — the payload parser (`:158-185`)
  must extract the **commit SHA** and the delivery id. Today it keeps only `ref`
  and `repository.full_name`. See doc 03 §3, which owns the payload change; this
  document consumes `commit`.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `DeployHandler` (doc 01
  §01.2.3) resolves the `git_source` row, calls `fetch_checkout(commit)`, then
  routes to pull-by-digest or on-host build.

**Sub-phases**

- **02.3.1 — ordering.** Before enqueueing: if `commit` is an ancestor of (or
  equal to) `last_deployed_commit`, record the inbox row as `skipped_stale` and
  enqueue nothing. Compute ancestry with `git merge-base --is-ancestor` through
  the bounded path; never by comparing strings.
- **02.3.2 — force push.** A commit that is **not** a descendant of the deployed
  commit is a force push. Deploy it only when
  `git_source.force_push_redeploys = 1`; otherwise record `skipped_force_push`
  and notify. The decision is recorded in the job params, so "why did this
  deploy?" is answerable from the row.
- **02.3.3 — deleted ref.** A `PushEvent` with `deleted: true` enqueues nothing
  and records `skipped_deleted_ref`.
- **02.3.4 — monorepo.** `git_source.subpath` is passed to the deploy as the
  build context root / the `.sov` root. A `build` with no subpath builds the
  repository root; this is stated, not inferred.

**Exit criteria (T8, shared with doc 03).** A push to the configured branch
produces exactly one `deploy` job; the same delivery id twice produces one job;
an older commit produces none; a force push produces none unless opted in.

---

## 6. Phase 02.4 — Pull mode resolves a digest

**Change.** A `pull` deploy never runs a tag. It resolves the tag to a digest
**at deploy time**, records it, and pulls by digest.

Why: a tag can be repushed between the webhook arriving and the deploy running.
That window is the entire reason digests exist.

**Files**

- `modify:` `crates/sovereign-core/src/ports/runtime.rs` — add
  `async fn pull_image(&self, image_ref: &str) -> Result<ImageDigest, AppError>`
  and `async fn inspect_image_digest(&self, image_ref: &str) -> Result<Option<ImageDigest>, AppError>`.
- `modify:` `crates/sovereign-runtime-docker/src/lib.rs` — implement both via the
  engine API: create the image, then read `RepoDigests` from the inspect. Using
  the engine rather than a registry HTTP client means registry credentials,
  mirrors and proxies are the engine's problem, not ours.
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — in the `pull`
  branch, resolve → record `deployment.image_digest` → create the container from
  `name@sha256:…`. A resolution failure is `retryable` (registry blip), not
  `permanent`.
- `modify:` `crates/sovereign-storage-sqlite/src/deployment.rs` — bind the new
  `image_digest` column.

**Exit criteria.** A deploy of `app:latest` records a `sha256:` digest that
differs after the tag is repushed, and the container is created from the digest,
not the tag. Asserted in T6.

---

## 7. Phase 02.5 — Poll fallback (D1)

**Change.** For a remote with no webhook — a bare repo over SSH, a self-hosted
Gitea behind a firewall — the daemon polls.

**Files**

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `GitPollHandler`
  (`job_kind::GIT_POLL = "git.poll"`). It iterates
  `storage.list_pollable_sources()`, calls `ls_remote` once per **distinct
  repo_url** (not once per app — two apps on one repo must not double the remote
  traffic), compares the ref's SHA to `last_observed_commit`, and on a change
  enqueues the same `deploy` job the webhook would.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — register the kind **only if**
  at least one pollable source exists at startup; otherwise the schedule would
  fire a job every interval that has nothing to do. Because sources can be added
  after startup, the kind is registered unconditionally and the **handler**
  returns early when the list is empty. One of the two, not both — pick the
  handler-returns-early form; an unregistered kind is still claimed.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — cadence: the GCD of the
  configured `poll_interval_secs`, floored at 30 s and capped at 300 s, so the
  schedule table does not grow a row per app.
- `modify:` `crates/sovereign-git/src/lib.rs` — `ls_remote` is already bounded
  (02.0.3). A down remote returns `GitError::CommandFailed`, which the handler
  maps to `JobFailure::retryable` — **not** a hot loop, because the engine's
  backoff owns the retry (`orchestrator.rs:1255`).

**Sub-phases**

- **02.5.1** — observe and enqueue; no dedupe (the deploy idempotency key
  `deploy:<app>:<commit>` already dedupes).
- **02.5.2** — record `last_observed_commit` **after** a successful enqueue, so a
  crash between the two produces a duplicate submit that the idempotency key
  absorbs, rather than a missed commit.

**Exit criteria.** With polling on, a new commit yields exactly one deploy job;
a remote that is down yields one `failed_retryable` job per interval with
backoff, not a storm; two apps on one repo produce two deploys but one
`ls-remote`.

---

## 8. What this document deliberately does not do

- The build executor. Doc 04.
- The inbox schema and dedupe. Doc 03 — this document assumes the inbox row is
  written before the job is enqueued.
- Git submodules and LFS. Both are rejected with a clear error rather than half
  supported.
- A `git push` from Sovereign. Auto-pull is one-directional.
