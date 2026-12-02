# 03 — Webhook: durable inbox, dedupe, replay safety

**Features:** F2 (inbound webhook).
**Test family:** T8.
**Gate:** G1.
**Depends on:** doc 01 (job submit), doc 02 (git source, ancestry).

---

## 1. Current state (verified)

The **verification** half of the webhook is good. The **durability** half does
not exist.

| Thing | State | Evidence |
|---|---|---|
| HMAC-SHA256 over the raw body, constant-time | **yes** | `webhook.rs:127-146`; header read at `:377-379` |
| Fail-closed secret matrix (missing secret + `auto_deploy` → 503; undecryptable → 503) | **yes** | `webhook.rs:302-372` |
| Secret resolved from the secrets store, key `WEBHOOK_HMAC_SECRET` | **yes** | `webhook.rs:1300,1305,1331` |
| Branch filter, deploy window, `auto_deploy=false` → 202 | **yes** | `:489-529`, `:532-567`, `:453-483` |
| Route | one — `POST /webhook/{app}` | `daemon.rs:153` |
| **Delivery id read** | **no.** Only `content-type` (`:288-292`) and `x-hub-signature-256` (`:377-379`) | — |
| **Commit SHA extracted** | **no.** The parser keeps `ref` and `repository.full_name` only | `:158-185` |
| **`event_inbox` writer** | **none.** The table exists (`0029:171-186`) and no Rust code inserts | — |
| **Durable dispatch** | **no.** `tokio::spawn(async move { execute_pull(…) })` | `webhook.rs:699` (also `:965-967`, `:975`) |
| Rate limiting | in-process `HashMap`, per process — **reset by any restart** | `:42-43`, `:87-109`, applied `:423-424` |

### The `event_inbox` table already exists

`crates/sovereign-storage-sqlite/migrations/0029_orchestrator.sql:171-186`:

```sql
CREATE TABLE IF NOT EXISTS event_inbox (
    source        TEXT NOT NULL,
    external_id   TEXT NOT NULL,
    payload_hash  TEXT NOT NULL CHECK (length(payload_hash) = 64),
    job_id        BLOB REFERENCES job(id) ON DELETE SET NULL,
    seen_at       INTEGER NOT NULL,
    PRIMARY KEY (source, external_id)
);
CREATE INDEX IF NOT EXISTS idx_inbox_seen ON event_inbox(seen_at);
```

`PRIMARY KEY (source, external_id)` **is** the dedupe key. No migration is
needed for it; only a writer. The `payload_hash` CHECK demands 64 hex characters,
which is exactly a SHA-256 hex digest.

---

## 2. Phase 03.1 — The inbox writer

**Change.** Every inbound event lands in an inbox row **before** anything is
dispatched. The row is the dedupe, the audit, and the recovery record.

**Files**

- `new:` `crates/sovereign-storage-sqlite/src/event_inbox.rs` — the adapter:
  - `insert_event(source, external_id, payload_hash, now) -> Result<Inserted, AppError>`
    where `Inserted` is `New(row_id) | Duplicate { first_seen_at, job_id }`.
    Implemented as `INSERT … ON CONFLICT(source, external_id) DO NOTHING` plus a
    read of the existing row — one round trip on the happy path.
  - `attach_job(source, external_id, job_id)` — a CAS that refuses to overwrite a
    non-null `job_id`, so a second delivery cannot steal the first one's job.
  - `list_recent(limit)`, `prune_before(cutoff)`.
- `modify:` `crates/sovereign-core/src/ports/storage.rs` — the four methods.
- `modify:` `crates/sovereign-storage-sqlite/src/lib.rs` — module registration.
- `modify:` `crates/sovereign-storage-sqlite/src/retention.rs` — add `event_inbox`
  to the prune set on the existing 30-day horizon. The table otherwise grows by
  one row per push, forever.

**Exit criteria.** `insert_event` twice with the same `(source, external_id)`
returns `Duplicate` the second time and leaves one row; `attach_job` twice
returns an error the second time; prune removes only rows older than the cutoff.

---

## 3. Phase 03.2 — Read the delivery id and the commit

**Change.** The handler must know *which* delivery this is and *what commit* it
carries. Today it knows neither.

**Files**

- `modify:` `crates/sovereign/src/webhook.rs` — `handle_webhook_inner` reads, in
  order of preference:
  - `X-GitHub-Delivery` (GitHub)
  - `X-Gitea-Delivery` / `X-Gogs-Delivery` (Gitea / Gogs)
  - `X-Gitlab-Event-UUID` (GitLab)
  - `X-Sovereign-Delivery` (a generic provider)
  - **fallback:** the computed `payload_hash`, which is why the column exists

  The normalised value is `external_id`; `source` is the provider string
  (`github`, `gitea`, `gitlab`, `generic`, `pack`).

- `modify:` `crates/sovereign/src/webhook.rs` — `parse_payload` gains, in
  `WebhookPayload::GitHubPush`:
  - `commit`: the `after` field of a push event (`"0000…0"` on delete →
    `None`);
  - `before`: the `before` field, needed for ancestry and force-push detection;
  - `deleted`: `after` is all zeroes;
  - `repository.clone_url` and `repository.default_branch`, so a provider can
    verify the payload matches the configured source.

  The parser stays a **pure function of (content-type, body)**. It does not touch
  state, so it stays unit-testable without a daemon.

**Exit criteria.** Table-driven parser tests for: GitHub push, GitHub push with
`after = 0`, Gitea push, a `pack_url` body, a raw `.sov` body, malformed JSON,
and a body with no delivery header (falls back to the payload hash).

---

## 4. Phase 03.3 — Inbox first, job second, response third

**Change.** The handler's order of operations becomes a contract:

```
1. authenticate          (unchanged, fail-closed)
2. read delivery id      (03.2)
3. INSERT event_inbox    ── duplicate? → 202 {"status":"duplicate"}, done
4. evaluate policy       (auto_deploy, window, branch, ancestry)
                           └ declined → record outcome, 202, done
5. submit the job        (durable)
6. attach_job            (CAS)
7. 202 {"status":"accepted","job_id":…}
```

**Files**

- `modify:` `crates/sovereign/src/webhook.rs` — replace the `tokio::spawn`
  (`:699`, `:965-967`, `:975`) with the sequence above. Every early return
  writes a terminal state, so "what did we do with this delivery?" is always
  answerable.
- `modify:` `crates/sovereign/src/webhook.rs` — the outcome vocabulary recorded
  in the audit event and returned to the caller:

| Outcome | HTTP | Meaning |
|---|---|---|
| `duplicate` | 202 | same delivery id already seen |
| `accepted` | 202 | job enqueued, `job_id` present |
| `disabled` | 202 | `auto_deploy = false` |
| `branch_mismatch` | 202 | push is not to the configured ref |
| `out_of_window` | 202 | outside `auto_deploy_window` |
| `skipped_stale` | 202 | commit is not newer than `last_deployed_commit` |
| `skipped_force_push` | 202 | non-descendant commit, opt-in off |
| `skipped_deleted_ref` | 202 | `after = 0` |
| `unauthorized` | 401/503 | signature missing or wrong |
| `rate_limited` | 429 | hourly cap exceeded |

**Sub-phases**

- **03.3.1** — `duplicate` and `accepted` only. No ordering yet.
- **03.3.2** — `skipped_stale` / `skipped_force_push` / `skipped_deleted_ref`,
  using `git_source.last_deployed_commit` and `merge-base --is-ancestor`
  (doc 02 §5).
- **03.3.3** — the **response is sent after the inbox row is committed**. A 202
  that the caller received but the database never recorded is the one failure
  mode that silently loses a push; the ordering here is what prevents it.

**Exit criteria (T8).**

| Case | Asserted |
|---|---|
| same delivery id twice | one inbox row, one job, second response `duplicate` |
| same payload, different delivery id | two inbox rows; the job idempotency key still yields one job |
| replayed signature, new delivery id | accepted as a new delivery — the signature proves authenticity, not freshness; dedupe is the delivery id's job |
| out-of-order commit | `skipped_stale`, no job |
| force push | `skipped_force_push` unless opted in |
| deleted ref | `skipped_deleted_ref`, no job |
| monorepo subpath | one job, `subpath` present in params |
| daemon restart between inbox write and job submit | on restart the row is `pending` with no `job_id`; a reconciliation pass (below) re-drives it |

- **03.3.4 — inbox reconciliation.** A `webhook.replay` sweep (or a clause in
  `retention.prune`'s sibling) finds inbox rows older than 60 s with no
  `job_id` and a non-terminal outcome, and re-runs step 5. This is the only
  thing that closes the crash window in the row above; without it the ordering
  guarantee is "usually".

---

## 5. Phase 03.4 — Rate limiting that survives a restart

**Change.** The hourly cap becomes a count over the inbox, not a process-local
map.

**Files**

- `modify:` `crates/sovereign/src/webhook.rs` — replace
  `RATE_LIMITER: LazyLock<RateLimiter>` (`:217`) for the **webhook** path with
  `storage.count_inbox_since(app_source_id, now - 1h)`. Keep the in-memory
  `RateLimiter` for enroll and login, where a restart-reset is acceptable and a
  database round trip per unauthenticated request is not.
- `modify:` `crates/sovereign-storage-sqlite/src/event_inbox.rs` — the counting
  query, indexed on `seen_at` (already present: `idx_inbox_seen`).

**Why this is a security fix, not a refinement.** `max_auto_deploys_per_hour`
exists to stop a compromised or misconfigured remote from turning the host into
a deploy loop. A cap that resets on restart is a cap an attacker can reset.

**Exit criteria.** N+1 deliveries within the window yield N jobs and one 429;
restarting the daemon does not reset the count.

---

## 6. Phase 03.5 — Route group and contract

**Files**

- `modify:` `crates/sovereign/src/daemon.rs` — the webhook route moves into its
  own group with an explicit body-size limit (the default JSON extractor limit
  is 2 MiB; a `.sov` upload needs more, a JSON push needs much less — set them
  separately rather than raising one global limit).
- `modify:` `crates/sovereign/openapi.json` — the route and the response
  vocabulary from §4.
- `modify:` `crates/sovereign/llms.txt` — the webhook section, including that
  every delivery is recorded and queryable.

**Exit criteria.** The OpenAPI drift test stays green (routes are enumerated
from the router); a body over the limit yields 413, not a parse error.

---

## 7. What this document deliberately does not do

- The build executor. Doc 04.
- Outbound notification on a webhook outcome. Doc 05 triggers.
- GitLab/Gitea as first-class providers beyond header normalisation — the
  payload parser handles GitHub push; a Gitea payload that differs is a
  documented `generic` path with the fields a generic provider can supply.
- A webhook signature scheme other than HMAC-SHA256. If a provider requires
  one, it is added with its own verification function beside `verify_hmac`.
