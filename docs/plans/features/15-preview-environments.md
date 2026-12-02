# 15 — Preview environments: a branch gets a URL, and the URL goes away

**Features:** F19 (preview environments).
**Test family:** T17 (preview lifecycle).
**Gate:** G4.
**Depends on:** doc 01 (jobs + steps), doc 03 (webhook inbox), doc 04 (build
executor), doc 08 (container isolation), doc 09 (domain gate), doc 14
(`FailureReport` on a failed preview deploy).

---

## 1. Pre-P15 baseline snapshot (historical; verified before implementation)

> This section records the repository state before P15 began. It is retained
> as the planning baseline and is not a description of the current worktree.
> The current implementation and its remaining qualification gates are tracked
> in the P15 implementation record at the end of this document.

| Thing | State | Evidence |
|---|---|---|
| Preview concept | **absent** — no table, no CLI, no job kind | repo-wide grep |
| App identity | `app.name` is globally UNIQUE; `env` is limited to `dev/staging/prod`; status is `active/draining/archived` | `0001_init.sql:15-28` |
| Webhook parsing | **GitHub push only** — payload must carry `ref` and `repository`; a PR event is not parsed | `webhook.rs:55`, `:154`, `:2401` |
| Auto-deploy gate | per-app `auto_deploy` + `source_branch` match | `webhook.rs:485-507` |
| Secret deletion | exists — `delete_secret` | `ports/storage.rs:220` |
| RBAC actions | no preview action; `Action::ALL` is exhaustive and test-pinned | `rbac.rs:23-87` |
| Route model | one route per app hostname from `domain` rows + the current deployment's port | `reconcile.rs:111-180`; `0001_init.sql:51-60` |
| Isolation | previews must reuse doc 08's resources; today `HostConfig` has only port bindings (V9) | `runtime-docker/src/lib.rs:338-344` |

### What is actually wrong

1. **There is no safe place to run a branch.** Deploying a branch onto the base
   app destroys the version the reviewer is comparing against; running it
   locally cannot be shared. A preview is the missing middle.
2. **The webhook path only understands pushes.** A PR `opened`, `synchronize`
   or `closed` event is discarded — which is exactly the event a preview
   lifecycle is made of.
3. **A preview must be disposable by construction.** If a preview can outlive
   its PR forever, the host accumulates branches, containers, domains and
   secret copies. TTL and caps are not polish; they are the feature.

---

## 2. The shape of a preview

A preview is **three rows and one job family**:

| Row | Purpose |
|---|---|
| `preview_environment` | the lifecycle record: source branch/commit, shadow app, hostname, status, TTL |
| `app` (kind = `preview`) | the deployable identity. Reusing the app row means the deploy use case, the deploy lease, the route reconciler and the secret store all work unchanged |
| `domain` | the public hostname, exactly like a primary app's |

The **base app is never modified**. Its deployments, routes and secrets are
read only to seed the preview.

`preview.up` is a *convergent* job: its params name the preview id, and it
re-reads `preview_environment` at every checkpoint. A PR `synchronize` during a
live build only updates `commit_sha`; the running job notices at its next step
and rebuilds. This is why two pushes in five seconds produce one build, not
two jobs fighting over `uq_job_live_scope`.

---

## 3. Phase 15.1 — The model, the policy, and the name grammar

**Change.** Two tables, one app column, and a tested naming function. No
effects yet.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0040_preview_environment.sql`

```sql
-- Shadow apps reuse the app row; `kind` keeps them out of the default list.
ALTER TABLE app ADD COLUMN kind TEXT NOT NULL DEFAULT 'primary'
    CHECK (kind IN ('primary','preview'));

CREATE TABLE IF NOT EXISTS preview_policy (
    app_id          BLOB PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
    enabled         INTEGER NOT NULL DEFAULT 0,
    domain_suffix   TEXT NOT NULL,          -- "previews.example.com"
    max_live        INTEGER NOT NULL DEFAULT 3 CHECK (max_live BETWEEN 1 AND 20),
    ttl_hours       INTEGER NOT NULL DEFAULT 72 CHECK (ttl_hours BETWEEN 1 AND 720),
    with_secrets    INTEGER NOT NULL DEFAULT 0,
    updated_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS preview_environment (
    id              BLOB PRIMARY KEY,
    base_app_id     BLOB NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    shadow_app_id   BLOB REFERENCES app(id) ON DELETE SET NULL,
    source          TEXT NOT NULL CHECK (source IN ('webhook','cli')),
    repo            TEXT,
    pr_number       INTEGER,
    branch          TEXT NOT NULL,
    commit_sha      TEXT,
    hostname        TEXT NOT NULL UNIQUE,
    status          TEXT NOT NULL CHECK (status IN (
                        'pending','building','live','failed','destroying','destroyed'
                    )),
    image_ref       TEXT,
    url             TEXT,
    job_id          BLOB REFERENCES job(id) ON DELETE SET NULL,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    expires_at      INTEGER
);

-- One open preview per branch; destroyed rows do not block a re-open.
CREATE UNIQUE INDEX IF NOT EXISTS uq_preview_open_branch
    ON preview_environment (base_app_id, branch)
    WHERE status IN ('pending','building','live','failed','destroying');

CREATE UNIQUE INDEX IF NOT EXISTS uq_preview_shadow_app
    ON preview_environment (shadow_app_id)
    WHERE shadow_app_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_preview_expiry
    ON preview_environment (expires_at)
    WHERE status IN ('pending','building','live','failed');
```

  `domain_suffix` is NOT NULL on purpose: a preview without a hostname is a
  local container the operator cannot share, and the policy that enables
  previews must come with the DNS suffix it may mint under. Verification is
  performed **once per suffix** (a `domain` row for `*.suffix` or the suffix
  itself, doc 09); a preview hostname inherits it, so opening a PR never
  requires a DNS round-trip.

- `modify:` `crates/sovereign-core/src/domain/app.rs` — `AppKind { Primary,
  Preview }`; `App.kind`; `NewApp.kind` defaults to `Primary`. Every existing
  constructor compiles unchanged.
- `new:` `crates/sovereign-core/src/domain/preview.rs` — `PreviewEnvironment`,
  `PreviewStatus`, `PreviewPolicy`, and the naming grammar:

```rust
/// `<base>-pr-<n>` for a PR; `<base>-pr-<slug>-<hash4>` for a branch.
/// Total length ≤ 63; the base is truncated, never the suffix, because
/// the suffix is what disambiguates two long-named apps.
pub fn preview_app_name(base: &str, branch: &str, pr: Option<u32>) -> String
pub fn preview_hostname(app_name: &str, suffix: &str) -> Result<String, AppError>
```

  `preview_hostname` rejects a suffix that is not a DNS suffix, a name that
  would exceed 253 bytes, or a hostname that collides with an existing
  `domain` row (the caller checks uniqueness; the function checks grammar).
  Both functions have table-driven tests, including a 63-byte base and a
  branch with `/` and Unicode.
- `modify:` `crates/sovereign-core/src/ports/storage.rs` — preview methods:
  `create_preview`, `get_preview`, `find_open_preview(base, branch)`,
  `list_previews(base: Option<AppId>)`, `set_preview_status`,
  `set_preview_job`, `update_preview_commit`, `set_preview_policy`,
  `get_preview_policy`, `list_apps_by_kind`.
- `modify:` `crates/sovereign-storage-sqlite/src/app.rs` — filter
  `list_apps` to `kind='primary'` unless `ListAppsFilter { include_previews:
  true }`; the `sovereign app list` CLI gains `--all`. A shadow app must not
  appear in the dashboard's app inventory by accident.
- `modify:` `crates/sovereign-core/src/domain/app.rs` — `App::new` rejects
  `AppKind::Preview` from the public `app create` path; kind is set only by the
  preview use case.

**Exit criteria.** `sovereign app list` on a host with three previews shows
one app; `app list --all` shows four; the 63-byte and Unicode naming tables
pass; the migration applies to a populated 0039 database without rewriting
`app` (it is a plain `ALTER TABLE ADD COLUMN`, not a rebuild).

---

## 4. Phase 15.2 — `preview.up` / `preview.down`, convergent and idempotent

**Change.** The lifecycle is two job kinds and one use case. Every effect is a
checkpoint; a crash at any point resumes against the preview row.

**Files**

- `new:` `crates/sovereign-core/src/use_cases/preview.rs`

  `Up` steps (checkpoints, same convention as doc 01):

| Step | Action | Checkpoint |
|---|---|---|
| `admitted` | policy exists, cap not exceeded, branch is open, source mode is preview-capable | `{preview_id, base_app_id}` |
| `shadow` | create (or reuse) the shadow app; copy `config_yaml`, `health_path`, framework; `kind='preview'`; env `dev` | `{shadow_app_id}` |
| `secrets` | when `with_secrets`: copy values via `SecretPort`, never logging them | `{copied: [keys]}` |
| `built` | build (doc 04) or resolve the base image digest; image is tagged `preview-<preview-id>:<sha12>` | `{image_ref, commit_sha}` |
| `deployed` | run the deploy steps (doc 01) against the shadow app | `{deployment_id, host_port}` |
| `routed` | ensure the `domain` row and route; URL recorded | `{hostname, url}` |
| `live` | status `live`, `expires_at` set | — |

  `Down` steps: `draining` (stop/remove containers via the runtime, set the
  shadow app `draining`), `unrouted` (remove domain + route), `secrets`
  (`delete_secret` for every copied key), `archived` (shadow app `archived`,
  preview `destroyed`). The shadow app row and its deployment history stay;
  only the copies disappear.

  **Convergence rule.** Both jobs read `preview_environment.status` first:
  `Up` on a `destroying`/`destroyed` row performs `Down` and settles
  `succeeded` (the desired state is gone, not an error). `Down` on a `live`
  row performs teardown; `Down` on an already `destroyed` row settles
  `succeeded` with no effect. A `synchronize` that changes `commit_sha`
  mid-flight is picked up at the `built` checkpoint; the job does not need a
  second submission.

  Failure: `Up` writes a `FailureReport` (doc 14) with
  `step ∈ {shadow, secrets, built, deployed, routed}` and sets preview status
  `failed`; the shadow app is left for inspection and the reaper destroys it
  after TTL. A failed preview never touches the base app.

- `modify:` `crates/sovereign-core/src/domain/job.rs` — `kind::PREVIEW_UP`,
  `PREVIEW_DOWN`, `PREVIEW_REAP`.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `PreviewHandler`
  implements `run`/`inspect`; registration is unconditional. `inspect` reads
  the shadow app's deployment and the runtime (does the container exist?) and
  never re-runs an up.
- `modify:` `crates/sovereign-core/src/use_cases/deploy.rs` — expose the step
  machine from doc 01 as a callable (`DeploySteps::advance`) so the preview
  use case runs the same code, not a copy. This is the only change to deploy.
- `modify:` `crates/sovereign-core/src/rbac.rs` — `Action::PreviewCreate`,
  `Action::PreviewDestroy`; update `Action::ALL` and the exact-role tests.
  `preview list` is gated by `AppList`.
- `modify:` `crates/sovereign/src/daemon.rs` — job kinds are claimed
  automatically once registered; no route is added in this phase.

**Exit criteria.** `preview create` on a host with one postgres app and one
static app produces a live preview URL; the base app's row count and deployment
count are unchanged; killing the daemon between `built` and `deployed` and
restarting resumes without a second container; `preview destroy` then
`preview list` shows `destroyed` and no route remains; the shadow app's secret
rows are gone.

---

## 5. Phase 15.3 — PR events open and close previews

**Change.** The webhook parser learns `pull_request`; dispatch maps PR actions
onto the lifecycle. Push handling is untouched.

**Files**

- `modify:` `crates/sovereign/src/webhook.rs` — `WebhookEvent` becomes:

```rust
pub enum WebhookEvent {
    Push(GithubPush),
    PullRequest { action: PullRequestAction, number: u32, repo: String,
                  head_branch: String, head_sha: String, base_branch: String },
}

pub enum PullRequestAction { Opened, Reopened, Synchronize, Closed }
```

  Parsing is a pure function with fixtures for each action; an unknown action
  is *accepted and ignored* (202, audit `webhook.ignored`) — GitHub sends many
  actions (`labeled`, `edited`, …) and none of them are an error. HMAC
  verification (doc 03) happens before parsing, unchanged. The `X-GitHub-Event`
  header selects the parser; a `pull_request` body delivered with a `push`
  header is a parse failure, not a fallback.
- `modify:` `crates/sovereign/src/webhook.rs` — repository → base app lookup
  uses doc 02's `git_source` (repo + base branch), and requires
  `preview_policy.enabled`. A PR for a repo that no app watches is accepted and
  ignored. A PR into a non-preview app is accepted and ignored with an audit
  reason.
- `modify:` `crates/sovereign/src/webhook.rs` — dispatch:
  - `opened|reopened`: create the preview row (idempotent on
    `(base_app_id, branch)`), `expires_at = now + ttl_hours`, submit
    `preview.up` with idempotency key `preview-up:<id>:<sha>`.
  - `synchronize`: update `commit_sha`; if no live job for the scope, submit
    `preview.up` with the new sha; if one is live, the row update is enough
    (convergence rule above). Record an inbox row per delivery so a replay is
    deduped.
  - `closed`: set status `destroying`, submit `preview.down` with key
    `preview-down:<id>`; if an up job is live, the up job performs the down at
    its next checkpoint and the down submission is deduped/settled as already
    converged.
- `modify:` `crates/sovereign/src/commands_app.rs` — `app list` hides previews
  by default (`--all` includes them), so the PR flow does not flood the list.

**Exit criteria.** A signed `pull_request.opened` for a watched repo creates a
preview within one job tick; `synchronize` with two rapid pushes yields one
new deployment of the shadow app; `closed` removes the route within one tick
of the job claiming; a replayed delivery creates no second preview (inbox
dedupe); an unsigned PR event is rejected 401 and creates nothing.

---

## 6. Phase 15.4 — TTL, caps, reaping, and the CLI

**Change.** Previews are guaranteed to disappear. The reaper is a scheduled
job that *enqueues* downs, never performs effects itself.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/preview.rs` —
  `reap_due(now)` returns the ids to destroy: expired (`expires_at <= now`),
  and over-cap (keep the `max_live` newest by `created_at`, destroy the rest,
  oldest first). It also fails previews stuck in `pending|building` past
  `2 × DEFAULT_HEALTH_TIMEOUT + 10 min` with `code=preview.stuck`, because a
  job that vanished must not pin a branch forever.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `PreviewReapHandler`;
  schedule `preview.reap` every 15 minutes (recorded in `schedule`, next to
  `retention.prune`), batch size 32. The handler enqueues `preview.down`
  jobs; it does not delete rows.
- `modify:` `crates/sovereign/src/cli.rs` — `PreviewCmd`:

| Command | Behaviour |
|---|---|
| `preview enable <app> --domain-suffix <s> [--max-live N] [--ttl-hours H] [--with-secrets]` | upsert policy; verifies the suffix grammar; does not create anything |
| `preview disable <app> [--destroy-now]` | stops new previews; with `--destroy-now`, enqueues down for every open preview |
| `preview create <app> [--branch B] [--commit SHA] [--hostname H] [--with-secrets] [--ttl-hours H]` | source `cli`; branch defaults to the current git branch; hostname defaults to the grammar |
| `preview list [--app <app>] [--json]` | id, branch, commit, status, url, expires_at, job id |
| `preview destroy <id\|branch> [--app <app>]` | enqueues down; prints the job id |

  Every mutating command appears in `dry_run_plan` (doc 14.4) with its
  canonical request.
- `new:` `crates/sovereign/src/commands_preview.rs` — the handler; shares
  the output envelope and `FailureReport` rendering with `deploy`.
- `modify:` `crates/sovereign/src/llms.txt`, `openapi.json` — the five preview
  commands and the preview DTOs; the drift tests enforce both.

**Exit criteria.** A preview created with `--ttl-hours 1` is destroyed by the
reaper within 15 minutes of expiry; creating a fourth live preview on a
`max-live 3` app destroys the oldest; disabling with `--destroy-now` empties
the list; `preview list` shows the failure report for a failed up; no preview
row survives with status `live` and `expires_at IS NULL`.

---

## 7. Test family T17

| Test | Asserts |
|---|---|
| `preview_app_name_is_a_dns_label` | 63-byte truncation, branch slugging, PR suffix, collision-free hash |
| `preview_hostname_rejects_bad_suffixes` | `..`, uppercase, > 253 bytes, existing domain |
| `up_creates_shadow_app_and_domain` | app kind preview, domain row, route, URL |
| `up_leaves_the_base_app_untouched` | base deployments, routes, secrets unchanged |
| `up_is_resumable_after_kill` | crash between `built` and `deployed`; one container, one deployment |
| `synchronize_mid_build_rebuilds_once` | two pushes during `built` → one new deployment at the final sha |
| `down_removes_route_secrets_and_containers` | no route, no secret rows, containers gone, rows archived |
| `down_on_a_destroyed_preview_is_success` | second down settles, no effect |
| `webhook_pr_opens_preview` | signed event → preview row + job |
| `webhook_unknown_action_is_ignored` | 202, audit reason, no row |
| `webhook_replay_is_deduped` | same delivery id → one preview, one job |
| `reaper_destroys_expired_before_cap` | expiry beats cap; oldest over-cap goes first |
| `reaper_does_not_touch_the_base_app` | counts before/after |
| `app_list_hides_previews` | default vs `--all` |
| `preview_rbac_is_exact` | create/destroy denied without the action; list needs AppList |
| `secrets_are_copied_only_with_the_flag` | default policy copies none; `--with-secrets` copies and destroy deletes |

---

## 8. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 15.1 | migration + domain + naming | the row is the source of truth; nothing else can land first |
| 15.2 | up/down jobs + RBAC | proves the lifecycle without webhooks |
| 15.4 | TTL/reaper + CLI | guarantees disappearance before the automatic entry point exists |
| 15.3 | PR events | the convenience on top of a lifecycle that already cleans up after itself |

15.3 is last on purpose: an automatic preview opener without a working reaper
is a resource leak with a cron attached.

## Implementation record — P15 source increment

The P15 source increment is present in the repository. The implementation adds
structured failure persistence, per-preview secret consent, a distinct built
commit checkpoint, an atomic live-publication compare-and-set, guarded lifecycle
transitions in which `destroying`/`destroyed` cannot be revived by synchronize
or build retries, atomic capacity admission, verified inherited domain routing
with a same-statement teardown fence, PR webhook delivery hashing/job
attachment, branch-specific Git/OCI builds, CLI policy/create/list/destroy
flows, finite-TTL enforcement, and scheduled reaping. The reaper preserves a
global expiry-first order, recovers stale `destroying` rows only after their
prior job is terminal, and uses the previous job ID in retry idempotency keys
so an enqueue/link crash cannot create duplicate teardown jobs.

The Rust test suite and live acceptance remain separate qualification gates.
Do not treat the static/SQLite source verifiers as proof of Rust compilation,
GitHub delivery behavior against GitHub, live OCI builds, Caddy routing, or a
24-hour soak. The release record is `docs/runtime/P15-source-implementation-record.md`.
