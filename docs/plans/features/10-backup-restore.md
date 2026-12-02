# 10 — Backup and restore v1: a set, a drill, and an epoch guard

**Features:** F11 (backup/restore).
**Test family:** T11.
**Gate:** G2.
**Depends on:** doc 01 (restore as a job), doc 05 (backup events).

---

## 1. Current state (verified)

The mechanical path is real. The **truthfulness** of it is not.

| Thing | State | Evidence |
|---|---|---|
| State snapshot | `VACUUM INTO` a file | `use_cases/backup.rs:210` |
| Postgres app dump | `pg_dump`, copied into the sink | `commands_backup.rs:177-312`, `use_cases/backup.rs:317-443` |
| `.sov` / config / volumes | **not captured.** `.sov` is the *deploy* artifact format, not a backup artefact | `sovereign-pack/src/lib.rs:1` |
| Backup set | **none.** One artefact per row; `Backup` is `{target, location}` | `domain/backup.rs:46-59`; sink writes one `<id>.db` (`sovereign-backup/src/lib.rs:43-45`) |
| "app-scoped" backup | **byte-identical to the whole-state snapshot**; only the recorded `target` string differs | `use_cases/backup.rs:111-132,156-172` |
| Restore | **exists** — sink read, write `.db.tmp`, rename; refuses a pg dump and names the `pg_restore` command | `use_cases/backup.rs:521-606` |
| Restore onto a live DB | refused by the CLI | `commands_backup.rs:443-454` |
| `verify` | `PRAGMA integrity_check` + per-table `count(*)` — **not** a drill | `use_cases/backup.rs:690-744` |
| `BackupStatus::Verified` | documented as *"a restore-drill to scratch passed"* — **it does not** | `domain/backup.rs:20-21` |
| Epoch guard | **none** | — |
| Prune | **correct** — `DELETE FROM backup` only, then a `BACKUP_PRUNE` audit event; regression-tested | `storage-sqlite/src/backup.rs:171,181-193`; `lib.rs:1786-1789` |
| CLI | `backup create --app` · `list` · `verify` · `restore --to` · `prune --keep-last/--older-than` | `cli.rs:678-708` |

### The two things that are actually wrong

1. **`Verified` lies.** A status that says a restore drill passed, when no
   restore was ever attempted, is worse than no status. A backup that cannot be
   restored is discovered at the worst possible moment.
2. **`create --app` narrows a copy of everything.** Calling a full-database
   snapshot "the app's backup" is a documentation bug with data-loss
   consequences: an operator restoring it gets the whole host's state, including
   apps they did not mean to touch.

---

## 2. Phase 10.1 — A backup is a **set**

**Change.** One id, several artefacts, one manifest. A restore is a set
operation, not a file copy.

**Files**

- `new:` `crates/sovereign-storage-sqlite/migrations/0035_backup_set.sql`

```sql
CREATE TABLE IF NOT EXISTS backup_set (
    id             BLOB PRIMARY KEY,
    scope          TEXT NOT NULL CHECK (scope IN ('state','app','dr')),
    app_id         BLOB REFERENCES app(id) ON DELETE SET NULL,
    data_epoch     INTEGER NOT NULL,          -- the epoch this set was taken at
    state          TEXT NOT NULL CHECK (state IN ('creating','complete','verified','failed')),
    manifest_json  TEXT NOT NULL CHECK (json_valid(manifest_json)),
    created_at     INTEGER NOT NULL,
    completed_at   INTEGER,
    verified_at    INTEGER
);

CREATE TABLE IF NOT EXISTS backup_artifact (
    id          BLOB PRIMARY KEY,
    set_id      BLOB NOT NULL REFERENCES backup_set(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL CHECK (kind IN ('sqlite','pg_dump','volume','config','sov')),
    target      TEXT NOT NULL,        -- e.g. "app:api", "postgres:api", "volume:api-data"
    sink_key    TEXT NOT NULL,        -- location inside the sink
    sha256      TEXT NOT NULL CHECK (length(sha256) = 64),
    size_bytes  INTEGER NOT NULL,
    created_at  INTEGER NOT NULL,
    UNIQUE(set_id, kind, target)
);

-- The epoch guard's counter. Singleton, like proxy_route_state.
CREATE TABLE IF NOT EXISTS data_epoch (
    id     INTEGER PRIMARY KEY CHECK (id = 1),
    epoch  INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
INSERT OR IGNORE INTO data_epoch (id, epoch, updated_at) VALUES (1, 0, 0);
```

  `scope = 'dr'` is doc 18's whole-instance bundle. The value is admitted here,
  in the only place `scope` is constrained, so doc 18 adds no schema of its
  own; composing and importing a `dr` set belongs to doc 18, not to this
  document's composer.

- `modify:` `crates/sovereign-core/src/domain/backup.rs` — `BackupSet` and
  `BackupArtifact` domain types; `BackupStatus::Verified` keeps its meaning and
  now earns it (§4).
- `modify:` `crates/sovereign-core/src/use_cases/backup.rs` — compose the set:
  - `scope = state`: the SQLite snapshot + the config directory + every app's
    declared volume, plus per-app `pg_dump` artefacts;
  - `scope = app`: **only** that app's `pg_dump`, its volume, and its rows
    extracted from the state snapshot into a scratch database. A true per-app
    restore is a filtered restore, and it is implemented as one — not as "the
    whole DB, honestly labelled".
- `modify:` `crates/sovereign-backup/src/lib.rs` — the sink gains a byte-range
  or per-object API so a set is many objects under one prefix, not one file.
- `modify:` `crates/sovereign-core/src/ports/backup.rs` — the set methods.
- `modify:` `crates/sovereign/src/commands_backup.rs` — `backup create
  [--app <name>]` creates a set; `backup list` lists sets with their artefacts
  and state.

**Exit criteria.** A `state` set contains ≥ 3 artefacts on a host with one
postgres app; an `app` set restores that app without touching another app's
data (asserted by a restore drill that checks the other app's row count).

---

## 3. Phase 10.2 — Restore is a job with an epoch guard

**Change.** `restore` stops being a CLI file copy and becomes a durable,
refusable operation.

**Files**

- `modify:` `crates/sovereign-core/src/domain/job.rs` — `job_kind::BACKUP_RESTORE = "backup.restore"`.
- `modify:` `crates/sovereign/src/commands_backup.rs` — `restore <set-id>
  [--as-job] [--to <path>] [--force]`. Submitting a job is the default; `--to`
  keeps the existing "write it somewhere, do not install it" behaviour.
- `new:` `crates/sovereign-core/src/use_cases/restore.rs` — the steps:
  `prechecked` → `staged` → `installed` → `verified`

**The epoch guard.** `data_epoch` is incremented on every completed restore. A
set records the epoch at capture time. The rule:

```
refuse if  set.data_epoch <  data_epoch.epoch
unless     --force  (which requires a reason and is audited)
```

That single comparison is what stops the classic disaster: an operator restores
yesterday's snapshot over this afternoon's data because the *file* looked newer.

**Sub-phases**

- **10.2.1** — the guard and the refusal, with a clear message naming both
  epochs and what `--force` would discard.
- **10.2.2** — the precheck: the artefact digests recomputed before anything is
  installed. A corrupt artefact is refused at `prechecked`, before the live
  database is touched.
- **10.2.3** — the install is atomic: write beside the target, `fsync`, rename.
  A crash between `staged` and `installed` leaves a resumable job, not a
  half-written database.
- **10.2.4** — `inspect` reads `PRAGMA user_version`/schema and the epoch, and
  decides `succeeded` / `needs_operator`. There is no safe automatic re-install.

**Exit criteria.** A restore of a set captured at epoch 3 into a database at
epoch 5 is refused with both numbers in the message; `--force --reason` proceeds
and increments the epoch to 6; a corrupt artefact is refused before any write.

---

## 4. Phase 10.3 — The drill, so `Verified` is true

**Change.** `verify` does what the status already claims.

**Files**

- `modify:` `crates/sovereign-core/src/use_cases/backup.rs:690-744` — `verify`
  becomes:
  1. recompute every artefact's digest;
  2. restore the SQLite artefact into a **scratch** database (a temp path, never
     the live one);
  3. run `PRAGMA integrity_check` **on the restored copy**;
  4. compare the schema version to the running binary's expected version, and
     report a mismatch as `needs_operator` rather than `verified`;
  5. run the app's `pg_restore --list` for every `pg_dump` artefact (a listing is
     enough to prove the dump parses without needing a target server);
  6. mark `verified` **only** if all of the above pass, and record
     `verified_at`.
- `modify:` `crates/sovereign-core/src/domain/backup.rs:20-21` — the doc comment
  now describes what the code does. If a later change weakens the drill, the
  comment and the status change together.
- `modify:` `crates/sovereign/serve/…` — no; the doctor gains a `backup` check
  group (doc 13) that reports "the newest set is `complete` but not `verified`".

**Exit criteria.** A set whose SQLite artefact has one flipped byte fails
`verify` at step 1; a set produced by an older schema reports
`needs_operator`, not `verified`; a good set reaches `verified` and the doctor
reports it.

---

## 5. Phase 10.4 — Retention, sinks, and the offsite question

**Files**

- `modify:` `crates/sovereign-core/src/domain/retention.rs` — a backup retention
  policy per scope: `keep_last` (sets), `older_than` (age), and **never delete a
  set that is the only `verified` one**.
- `modify:` `crates/sovereign-storage-sqlite/src/backup.rs` — the prune driver
  reads the policy (the pure `prune_selection` already exists in
  `use_cases/backup.rs:62-96`; it grows the "do not delete the last verified
  set" rule).
- `modify:` `crates/sovereign-backup/src/lib.rs` — a second sink implementation
  for an S3-compatible endpoint, so "offsite" is a config change, not a rewrite.

**Open operator decision (not blocking 10.1–10.3).** Offsite destination and
retention horizon. The default in this plan: local sink, `keep_last = 7` daily
sets, offsite **off**. An operator who wants offsite configures a bucket; the
plan does not assume one exists.

**Exit criteria.** Prune never removes the last verified set; an S3 sink passes
the same drill as the local sink (T11 parametrised by sink).

---

## 6. What this document deliberately does not do

- Point-in-time recovery / WAL archiving. The granularity is a set.
- Cross-instance DR export/import (README §11).
- Encrypting backup artefacts at the sink. They are already inside a sink the
  operator controls; per-artefact envelope encryption is a separate feature, and
  pretending otherwise would be worse than stating it.
- A restore **into** a different Sovereign instance. A set is restore-only to
  the instance that made it.
