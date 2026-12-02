# 05 — Delivery: outbox, triggers, encrypted channel secrets, classified failures

**Features:** F3 (outbound delivery), F13 (automations).
**Test family:** T13.
**Gate:** G3.
**Depends on:** doc 01 (the delivery job kind).

**Operator decision D4:** all four parts are in scope — every channel through
the outbox, real event→notify triggers, encrypted channel credentials, and a
retryable/permanent classification. This is a rewrite of the delivery path, not
a patch on it.

---

## 1. Current state (verified)

The adapters are good. Everything around them is missing.

| Thing | State | Evidence |
|---|---|---|
| Channel adapters | **10** — log, webhook, slack, discord, telegram, email, pagerduty, opsgenie, signal, ntfy | `crates/sovereign-notify/src/channels.rs:47,106,166,246,309,388,487,564,644,720` |
| Email | behind the `email` cargo feature, **off in the shipped binary** | `sovereign-notify/Cargo.toml:22-23`; `crates/sovereign/Cargo.toml:59` requests no features |
| **Call sites of `Notifier::deliver`** | **exactly one** — `notify channel test` | `crates/sovereign/src/commands_notify.rs:220` |
| Durability | **send happens before any row is written**; the log write afterwards is best-effort (`tracing::warn!` on failure) | `commands_notify.rs:220,224-240` |
| Failure classification | **none** — a 500 and a DNS failure are both `NotifyError::Upstream { message: String }` | `ports/notifier.rs:195-205` |
| Retry / backoff / attempt cap | **none** — one request per `send` | `channels.rs` |
| Redaction | **none.** `grep "fn redact"` across `crates/**/*.rs` returns **no matches** | — |
| **V1** channel credentials | **cleartext** in `notifier_channel.config_json` (`bot_token`, `routing_key`, `api_key`, `auth_token`, `smtp_url`) | `ports/notifier.rs:163-172`, `storage-sqlite/src/notifier.rs:23-34` |
| `event_outbox` | table exists (`0029:190-209`), **no writer**, no `dedupe_key` column | — |
| **V10** chatops notification bridge | the daemon's `notification_tx` is never connected to the poller; `run_poller` builds its own broadcast channel and drops the sender | `commands_chatops.rs:228` |
| `notify send` | **does not exist**. The only way to produce an event is `channel test` | `cli.rs:951-995` |
| Triggers | **none.** No deploy, rollback, cert, health or backup path notifies | — |

**This is the highest-leverage gap in the product.** An operator runs a
self-hosted platform; when a deploy fails at 3am the platform says nothing. The
ten adapters exist to say it, and nothing calls them.

---

## 2. Phase 05.1 — The event model

**Change.** One typed event vocabulary, produced by the use cases that already
know things happened.

**Files**

- `new:` `crates/sovereign-core/src/domain/event.rs` — `PlatformEvent`:

```rust
pub enum PlatformEvent {
    DeploySucceeded { app: String, deployment: DeploymentId, image_digest: String },
    DeployFailed    { app: String, deployment: DeploymentId, class: ErrorClass, error: String },
    RolledBack      { app: String, from: DeploymentId, to: DeploymentId, reason: String, triggered_by: String },
    HealthFailing   { app: String, failures: u32, threshold: u32 },
    HealthRecovered { app: String },
    CertExpiring    { host: String, days: i64 },
    CertIssued      { host: String, expires_at: Timestamp },
    BackupCompleted { backup_id: BackupId, size_bytes: u64 },
    BackupFailed    { target: String, error: String },
    UpdateAvailable { current: String, available: String, channel: UpdateChannel },
    UpdateApplied   { from: String, to: String },
    DrainStarted    { server: String, jobs: u32 },
}
```

Each variant carries **no secret-bearing field**. That is a design constraint,
not an accident: an event that cannot hold a secret cannot leak one.

- `modify:` `crates/sovereign-core/src/domain/mod.rs` — re-export.
- `modify:` the emitting use cases, one line each:
  - `use_cases/deploy.rs` → `DeploySucceeded` / `DeployFailed`
  - `use_cases/rollback.rs` → `RolledBack` (doc 07)
  - `use_cases/auto_rollback.rs` → `HealthFailing` / `HealthRecovered`
  - `use_cases/reconcile.rs` → `CertExpiring` / `CertIssued` (doc 09)
  - `use_cases/backup.rs` → `BackupCompleted` / `BackupFailed`
  - `use_cases/update.rs` → `UpdateAvailable` / `UpdateApplied` (doc 06)
  - `use_cases/server.rs` → `DrainStarted` (doc 11)

**Why emit from the use case, not from the job handler.** The use case is where
the fact is true. A handler that emits is a handler that can be bypassed
(the CLI calls some use cases directly).

---

## 3. Phase 05.2 — Classify the failure

**Change.** Every channel answers *retryable* or *permanent*, because the outbox
cannot back off on a string.

**Files**

- `modify:` `crates/sovereign-core/src/ports/notifier.rs` — `NotifyError` gains a
  variant-level classification and a `class()` method:

| Class | Cases |
|---|---|
| `retryable` | connection refused, DNS failure, 429, 5xx, SMTP 4xx, timeout |
| `permanent` | 400/401/403/404/410, SMTP 5xx, `InvalidConfig`, `ChannelNotFound`, `ConfigParse` |
| `ambiguous` | a response lost after the request was written (a 0-byte read on a POST whose body was sent) — resolved by **not** re-sending a message; recorded as `ambiguous` and surfaced to the operator |

  The classification is attached to the **HTTP status**, which today is
  flattened into a string at `channels.rs:121-124`. Add a `status: Option<u16>`
  field so the classifier reads a number, not a prefix.
- `modify:` `crates/sovereign-notify/src/channels.rs` — every `send` returns the
  richer error. Signal/telegram/ntfy/slack/discord/pagerduty/opsgenie share the
  HTTP classification; email maps lettre's error kinds; log is always `permanent`
  on write failure (there is nothing to retry).
- `modify:` `crates/sovereign-notify/src/notifier.rs:45-82` — `DeliveryResult`
  gains `class`, and `status` stops being the only signal.

**Exit criteria.** A table-driven test asserts the class for: 429, 500, 503,
400, 401, 403, connection refused, timeout, and an SMTP 421 vs 550.

---

## 4. Phase 05.3 — Redaction, one implementation

**Change.** A payload that passes through the outbox, a delivery log, or a build
log is redacted by the same function.

**Files**

- `new:` `crates/sovereign-core/src/redact.rs`

```rust
pub fn redact(input: &str) -> String;
pub fn redact_json(value: &mut serde_json::Value);
```

Rules, in order:

| Pattern | Replacement |
|---|---|
| `age1…` recipient, `AGE-SECRET-KEY-…` | `<redacted:age-key>` |
| `ghp_…`, `github_pat_…`, `glpat-…` | `<redacted:token>` |
| `sk-…`, `xoxb-…`, `xoxp-…`, `AKIA…` | `<redacted:token>` |
| `Authorization: Bearer …`, `GenieKey …`, `PagerDuty …` | header value replaced |
| a JSON key matching `/(token|secret|password|passwd|api_key|private_key|auth)/i` | value replaced |
| URLs with `user:pass@` | userinfo removed |
| a PEM block | `<redacted:pem>` |

- `modify:` `crates/sovereign-notify/src/notifier.rs` — every outbound payload and
  every stored row passes through `redact_json`.
- `modify:` `crates/sovereign-build/src/logs.rs` — the build log capture calls
  `redact` per line (doc 04 §3.2).
- `modify:` `crates/sovereign/src/webhook.rs` — the audit payload for an inbound
  delivery is redacted (it can carry a token in a URL).

**Exit criteria.** A property test: for a generated string containing any of the
known secret shapes, `redact` never emits the original substring. A snapshot test
pins the replacement vocabulary so it does not drift.

**Honest limitation, documented.** Redaction is a defence in depth, not a
guarantee. The guarantee is Phase 05.5: a value that is *never stored* cannot be
redacted imperfectly.

---

## 5. Phase 05.4 — The outbox and its drain job

**Change.** Enqueue first, deliver second, retry with backoff, cap the queue.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0032_notifier_secret.sql`

```sql
-- V1 fix: the channel config no longer holds secret material.
ALTER TABLE notifier_channel ADD COLUMN config_secret_ref TEXT;

-- One event, many channels. A subscription is (topic pattern -> channel).
CREATE TABLE IF NOT EXISTS outbox_subscription (
    id          BLOB PRIMARY KEY,
    topic       TEXT NOT NULL CHECK (length(topic) BETWEEN 1 AND 96),
    channel_id  BLOB NOT NULL REFERENCES notifier_channel(id) ON DELETE CASCADE,
    min_severity TEXT NOT NULL DEFAULT 'info' CHECK (min_severity IN ('info','warning','critical')),
    enabled     INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
    created_at  INTEGER NOT NULL,
    UNIQUE(topic, channel_id)
);

-- Enqueue-side idempotency: the same fact twice is delivered once.
ALTER TABLE event_outbox ADD COLUMN dedupe_key TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS uq_outbox_dedupe
    ON event_outbox(dedupe_key)
    WHERE dedupe_key IS NOT NULL AND state IN ('pending','delivering');
```

- `new:` `crates/sovereign-storage-sqlite/src/outbox.rs` — the adapter:
  - `enqueue(topic, payload_json, dedupe_key, severity, correlation_id)` —
    `INSERT … ON CONFLICT` on the partial unique index returns `Duplicate`.
  - `claim_batch(now, limit)` — `UPDATE event_outbox SET state='delivering',
    next_try_at=now+lease … WHERE id IN (SELECT id … WHERE state='pending' AND
    next_try_at<=now ORDER BY next_try_at LIMIT ?) RETURNING *`. The claim is the
    lease; a crashed delivery returns via `next_try_at`.
  - `settle(id, outcome)` — `delivered` / back to `pending` with
    `next_try_at = now + backoff(attempts)` / `dead` at the attempt cap.
  - `pending_count()` — for the cap.
  - `prune_delivered(cutoff)` — joins the retention sweep.
- `modify:` `crates/sovereign-core/src/ports/storage.rs` — the outbox methods.
- `modify:` `crates/sovereign-notify/src/notifier.rs` — `Notifier::deliver` is no
  longer the entry point for a platform event. `Notifier::publish(event)` writes
  to the outbox; the job drains it. `deliver` survives only for
  `notify channel test`, which is an *operator asking a question*, not a platform
  event — and it stays synchronous on purpose, because the operator is waiting
  for the answer.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `DeliveryHandler`
  (`job_kind::DELIVERY = "delivery"`), scheduled every 15 s, `target_scope: None`
  so several deliveries can run concurrently. Each handler invocation claims a
  disjoint batch, so concurrency is safe without per-scope serialization.
- `modify:` `crates/sovereign/src/daemon_jobs.rs` — register the kind
  unconditionally; the handler returns early when there is nothing due.

**Backoff.** `min(30s * 2^attempts, 1h)` plus jitter, capped at 8 attempts, then
`dead` with the last error. A `dead` row is visible in `sovereign notify ...` and
counts in a metric.

**Queue-growth cap.** `MAX_PENDING_OUTBOX` (default 10,000). At the cap,
`enqueue` returns `OutboxFull`. Three call-site policies, chosen per event:

| Events | Policy at cap |
|---|---|
| `RolledBack`, `CertExpiring`, `DeployFailed` | always enqueue (reserved 10 % headroom) |
| everything else | refuse, increment `sovereign_outbox_refused_total`, log once per interval |

The queue never grows without bound, and it never silently drops a critical
event.

**Sub-phases**

- **05.4.1** — outbox + drain for `DeploySucceeded` only.
- **05.4.2** — remaining events, subscriptions, severity floor.
- **05.4.3** — cap, backoff, `dead`, metrics.
- **05.4.4** — `sovereign notify send <topic> --payload <json|->` (operator-driven
  test event through the real outbox) and `notify subscription add|list|remove`.

**Exit criteria (T13).**
- A provider outage grows the queue to exactly the cap and no further; the
  critical headroom still admits a rollback event.
- When the provider returns, the queue drains with backoff and no duplicate
  delivery (the `dedupe_key` absorbs the re-enqueue).
- A replayed event with the same `dedupe_key` is delivered exactly once.
- No secret-bearing payload lands in `event_outbox` in plaintext — asserted by a
  test that publishes an event whose payload is deliberately adversarial and
  then greps the stored JSON for the original value.

---

## 6. Phase 05.5 — **V1**: channel credentials leave the config JSON

**Change.** A channel's config holds *references*; the secret material lives in
the age vault, like every other secret in the product.

**Files**

- `modify:` `crates/sovereign-core/src/ports/notifier.rs:163-172` — the
  per-kind config structs change their secret-bearing fields from `String` to
  `SecretRef`. The public shape of `ChannelConfig` is unchanged for callers that
  never had a secret.
- `modify:` `crates/sovereign-storage-sqlite/src/notifier.rs` — the adapter
  stores `config_secret_ref` and the non-secret remainder in `config_json`. A
  read resolves the ref through `SecretsPort`, exactly as
  `resolve_webhook_secret` does (`webhook.rs:1300`).
- `modify:` `crates/sovereign/src/commands_notify.rs` — `channel add` accepts
  secrets on stdin or via a ref, **never** as a `--config` JSON literal (which
  would put the token in the shell history and the process table). A
  `--config <json>` that contains a secret-shaped key is rejected with a
  pointer to the new form.
- **Migration of existing rows.** On first read of a channel whose
  `config_json` still contains a secret, the adapter re-encrypts the value into
  the vault, rewrites the row with the ref, and appends an audit event. This is a
  **one-way, forward-only** migration performed lazily — no batch job, no
  downtime, no plaintext left behind after the first use. A `doctor` check
  reports any channel still awaiting it.

**Exit criteria.** The stored row for a Slack channel contains no `xoxb-`
prefix; `notify channel test` still works with the ref resolved at send time;
`doctor` reports 0 un-migrated channels after the first use.

---

## 7. Phase 05.6 — **V10**: connect chatops to the delivery stream

**Change.** Chatops notifications stop being a dead channel.

**Files**

- `modify:` `crates/sovereign/src/commands_chatops.rs:228` — `run_poller`
  accepts the daemon's broadcast `Receiver` instead of constructing its own.
- `modify:` `crates/sovereign/src/commands_daemon.rs` — pass
  `DaemonState.notification_tx.subscribe()` into the poller when chatops is
  enabled.
- `modify:` `crates/sovereign-chatops/src/poller.rs:119-143` — the consumer reads
  `PlatformEvent`-derived text, not a raw `String`; format once, in one place.
- `modify:` `crates/sovereign-chatops/src/poller.rs:636` — `no_runtime()` is
  replaced with the daemon's runtime so a chatops-initiated rollback probes the
  same engine the daemon does. (Today a chatops rollback and a CLI rollback can
  disagree about what is running.)

**Exit criteria.** An event published to the daemon appears in the bound Telegram
chat; the chatops poller and the daemon share one `notification_tx` (asserted by
a wiring test, since this is exactly the class of bug that a wiring test is for).

---

## 8. Phase 05.7 — Automations (F13)

**Change.** Three scheduled policies, expressed as jobs, not as new loops.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/automation.rs` (new module) —
  policies:

| Policy | Effect |
|---|---|
| `notify.schedule` | publish a `PlatformEvent`-shaped digest (deployments, failures, certs) on a cron |
| `prune.scheduled` | extend the existing retention sweep with per-table horizons, configured rather than compiled in |
| `cert.watch` | a second, tighter sweep that publishes `CertExpiring` at 30/14/7/3/1 days |

- `modify:` `crates/sovereign/src/daemon_jobs.rs` — `AutomationHandler`
  (`job_kind::AUTOMATION = "automation"`) plus a `schedule` row per policy.
- `new:` `crates/sovereign/src/commands_automation.rs` — `sovereign automation
  add|list|remove|run-now`; each writes a `schedule` row (`0029:125-155`
  already supports both `cron_text` and `interval_secs`, with `catchup`).

**Why not a new scheduler.** `schedule` already has `cron_text`,
`interval_secs`, `catchup: skip|once`, `enabled`, and `next_run_at` with
idempotency key `schedule:<id>:<slot>` (`domain/job.rs:654`). A second scheduler
would be a second source of truth about what ran.

**Exit criteria.** A cron policy fires once per slot; a daemon that was down over
a slot produces at most one catch-up run (`catchup = once`); enabling and
disabling takes effect on the next tick without a restart.

---

## 9. What this document deliberately does not do

- A second chatops platform. Telegram stays the only adapter.
- Per-user notification preferences. Subscriptions are per channel, not per user.
- An outbound webhook **provider protocol** (signing, versioning). The `webhook`
  channel posts JSON; a signed-delivery protocol is a separate feature.
- In-app notification UI. The TUI/web UI read the outbox state through the
  dashboard DTO; they do not get a new pane here.
