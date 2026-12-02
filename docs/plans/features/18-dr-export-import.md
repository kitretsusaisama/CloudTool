# 18 — Disaster recovery: a whole-host bundle, and an import that refuses to lie

**Features:** F22 (DR export/import).
**Test family:** T20 (DR round-trip + refusal matrix).
**Gate:** G4.
**Depends on:** doc 10 (backup set, `data_epoch`), doc 14 (failure reporting),
doc 19 (typed codes, upgrade refusal), doc 20 (bundle size and export budget).

> **Implementation status (2026-11-24):** P18.1–P18.3 source implementation is
> present in this worktree: `sovereign-dr` owns an encrypted file-backed bundle
> format with pre-exposure verification; `sovereign dr export|inspect|import`
> is wired to the storage/backup/key/volume interfaces; import is fresh-target
> only, validates the restored DB without applying migrations, re-wraps the
> portable master identity under the target-local passphrase, appends a
> post-hoc `BACKUP_RESTORE` event to the staged DB, and publishes the DB last.
> P18.4 operator runbook and the two-host `scripts/dr-drill.sh` are included.
> The script requires an operator to destroy the disposable source host through
> the cloud provider control plane; it does not provision/destroy infrastructure.
>
> **Source verification (2026-11-24):** P18 static verifier passes 80/80 checks;
> inherited P12–P17 static verifiers and P12 SQLite exercises also pass. The
> export/import volume path now has regression tests for nested directories and
> directory/file path aliases, and exporter entry count matches the importer's
> 100,000-entry bound. These Rust tests are added but have NOT been executed.
>
> **Not yet production-qualified:** this environment has no Rust toolchain, so
> `cargo fmt`, `cargo check`, `cargo test`, Clippy, and `dr_roundtrip` could not be
> executed. The two-host drill, daemon startup, secret decryption, app route
> reconciliation, live backup consistency, and measured RPO/RTO are also NOT
> RUN. Static source checks and inherited phase verifiers are evidence of
> source-level contracts only, not end-to-end acceptance. Keep G4 open until the
> runtime gates and real cross-host drill pass on disposable hosts.

---

## 1. Current state (verified)

| Thing | State | Evidence |
|---|---|---|
| Whole-state export | **absent** | repo-wide grep |
| `.sov` | a **deploy** artefact (tar.zst with image/binary/app.yaml) — not a backup | `sovereign-pack/src/lib.rs:6-8` |
| State snapshot | `VACUUM INTO` a SQLite file | `use_cases/backup.rs:210` |
| Backup sink | per-file snapshots, `<id>.db`; no multi-object set yet (doc 10) | `sovereign-backup/src/lib.rs:27-45` |
| Restore | sink read → write `.db.tmp` → rename; refuses a live DB | `use_cases/backup.rs:521-606`; `commands_backup.rs:443-454` |
| Master key | age X25519 identity, **wrapped with Argon2id** under the login passphrase; public `wrap`/`unwrap` helpers | `sovereign-secrets-age/src/wrapped.rs:76`, `:118`; `lib.rs:140-180` |
| Master key path | one resolver shared by login and consumers (`SOVEREIGN_MASTER_KEY_PATH` override) | `connect.rs:138-142`; `commands_login.rs:46-65` |
| Data paths | DB in the data dir; backups next to it; daemon config `/etc/sovereign/sovereign.toml` (or `--config`) | `connect.rs:37-44`; `config.rs:27` |
| Secret ciphertext | in `secret` rows, encrypted with the master key | `ports/secrets.rs:1-20` |
| Epoch guard | planned in doc 10 (`data_epoch` singleton) | doc 10 §2 |
| KDF parameters | Argon2id 64 MiB / 3 / 1, documented for interactive unlock | `wrapped.rs:9-31` |

### What is actually wrong

1. **There is no way to move a Sovereign host.** Copying the SQLite file
   restores pointers to secrets whose key was left behind; copying the key file
   without the database restores nothing. A host that dies loses every app's
   encrypted configuration even though the ciphertext was backed up.
2. **The pieces exist and are not composable by an operator.** `VACUUM INTO`,
   the wrapped-key format, the backup sink and the restore path are all real;
   what is missing is one artefact that binds them and one importer that checks
   what it is about to overwrite.
3. **A restored DB that is newer than the binary is a time bomb.** Doc 10's
   epoch guard covers stale restores into a live host; DR adds the other
   direction: an older binary importing a newer schema must refuse **before**
   writing anything.

---

## 2. The `.sovdr` bundle

One file, age-passphrase-encrypted, containing a tar.zst payload:

```
sovdr (age scrypt recipient, passphrase from env/prompt)
└── payload.tar.zst
    ├── manifest.json
    ├── state.db                  # VACUUM INTO, the only SQLite file
    ├── master.key                # bare AGE-SECRET-KEY-1… (inside the encrypted payload)
    ├── config/sovereign.toml     # optional; the exact daemon config used
    ├── backups/…                 # optional; sink snapshots by id
    └── volumes/<app>/…           # optional; declared volumes, tar per app
```

**Why encrypt the whole bundle, not only the key.** The state DB is not
plaintext-free: audit payloads, app names, hostnames, user emails and password
hashes are all in it. Encrypting the outer container with `age`'s passphrase
recipient (scrypt) protects every member with one authentication tag, and the
master key inside is only decrypted after the container's MAC verifies.

**Why the master key is bare inside.** The bundle is already encrypted under the
export passphrase; wrapping the key again under the same passphrase adds no
confidentiality and makes `inspect` unable to prove key presence without
unwrapping twice. On **import**, the bare key is re-wrapped under the *local*
passphrase before it touches disk — the export passphrase never becomes the
host's passphrase.

**Manifest** (schema `sovereign-dr/1`):

```json
{
  "schema": "sovereign-dr/1",
  "created_at": 1767225600,
  "source": {"version": "0.9.2", "protocol": 3, "target": "x86_64-unknown-linux-musl"},
  "schema_version": 42,                 // migration head of the source DB
  "data_epoch": 17,
  "live": false,                        // true when the daemon was running
  "members": [
    {"path": "state.db", "kind": "state", "sha256": "…", "size": 8355840},
    {"path": "master.key", "kind": "master_key", "sha256": "…", "size": 74},
    {"path": "config/sovereign.toml", "kind": "config", "sha256": "…", "size": 412}
  ],
  "inventory": {"apps": 4, "domains": 6, "servers": 2, "jobs": 1830},
  "notes": ["live export; volumes may be mid-write"]
}
```

`sha256` is per member; the age container authenticates the whole payload, so a
modified manifest cannot survive the outer MAC either. Both checks are
performed: outer MAC, then member hashes.

---

## 3. Phase 18.1 — A format crate with no side effects

**Change.** `sovereign-dr` reads and writes the bundle; it knows nothing about
SQLite, Docker or the CLI.

**Files**

- `new:` `crates/sovereign-dr/Cargo.toml` — `serde`, `serde_json`, `sha2`,
  `tar`, `zstd` (same versions as `sovereign-pack`), `age`, `secrecy`,
  `thiserror`, `tempfile`, `tracing`.
- `new:` `crates/sovereign-dr/src/lib.rs`

```rust
pub struct Member { pub path: String, pub kind: MemberKind, pub sha256: String,
                    pub size: u64 }
pub struct Manifest { /* the JSON above */ }

pub fn write_bundle(out: &Path, passphrase: &SecretString,
                    members: &[(MemberSpec, Box<dyn Read + Send>)>)
    -> Result<Manifest, DrError>;
pub fn open_bundle(path: &Path, passphrase: &SecretString)
    -> Result<OpenedBundle, DrError>;      // verifies MAC + manifest hashes
pub struct OpenedBundle { pub manifest: Manifest, /* member readers */ }
```

  - `write_bundle` streams each member through sha256 into a temp tar.zst, then
    age-encrypts to a temp `.sovdr`, then renames. A crash leaves no partial
    final path.
  - `open_bundle` decrypts, verifies the tar is well-formed, rejects `..`
    path traversal and absolute paths, verifies every declared member's hash,
    and rejects a member not in the manifest (no unlisted extraction).
  - The manifest is read **before** any member is handed out, so a caller can
    refuse an incompatible bundle without extracting `state.db`.
- `new:` `crates/sovereign-dr/tests/format.rs` — round-trip; wrong passphrase
  (`DrError::WrongPassphrase`, no member access); tampered member hash; a tar
  member with `../escape`; a missing manifest; a bundle with an unknown
  `schema`; a manifest declaring a member that is not present.
- No plan edit is needed for the scope value: doc 10's `0035_backup_set.sql`
  already admits `scope IN ('state','app','dr')`. Implementation only has to
  insert the `dr` rows; there is no new migration here either.
- `modify:` `Cargo.toml` — workspace member + path dependency in
  `crates/sovereign/Cargo.toml`. The binary-size gate is re-measured: `age` and
  `zstd` already ship; the new code is small.

**Exit criteria.** A 10 MB member round-trips byte-identically; a one-byte
tamper in the tar fails `open_bundle` before yielding any member; a wrong
passphrase is distinguishable from a corrupt bundle in the error code; the
crate has no dependency on `sovereign-storage-sqlite` or `sovereign-backup`.

---

## 4. Phase 18.2 — `dr export`

**Change.** One command that captures the state, the key, and (optionally) the
config, sink backups and volumes, records a `backup_set(scope='dr')`, and
warns honestly when the host was live.

**Files**

- `new:` `crates/sovereign/src/commands_dr.rs` — `export`:
  1. Resolve paths: DB (`connect::default_db_path` or `--db`), master key
     (`connect::master_key_path` or `--master-key-path`), config
     (`--config` or `/etc/sovereign/sovereign.toml` if it exists), backup dir
     (`connect::default_backup_dir` or `--backup-dir`), volumes from each
     app's declared mounts (doc 10's manifest once it lands; until then from
     `app.yaml`'s declared volumes).
  2. **Live guard.** Two independent signals: a TCP connect to the daemon's
     configured listen address (`config.rs`, 1 s timeout) and the `job` table
     for any `queued|running|awaiting_approval` row. If either indicates
     activity, refuse with `code=dr_host_live` and name the jobs;
     `--allow-live` proceeds with `"live": true` and the warning in the
     manifest. (There is no pid/lock file today; the probe plus the job scan
     is the honest available signal.)
  3. Snapshot the DB with `StoragePort::vacuum_into` into a temp file (the
     existing method — not a raw file copy; WAL must be checkpointed).
  4. Read the master key: `AgeSecrets::try_load_existing` with the current
     passphrase; `None` → the bundle omits `master.key`, records
     `"key_present": false`, and export **fails** unless `--no-key` is
     explicit. A DR bundle that silently cannot decrypt secrets is worse than
     no bundle.
  5. Optional members: `--include-config`, `--include-backups`
     (each `backup` row's sink bytes), `--include-volumes`
     (each declared volume, tarred per app, with a size cap
     `SOVEREIGN_DR_MAX_VOLUME_MB`, default 4096; exceed → refuse and name the
     volume).
  6. Free-space precheck: bundle estimate × 2 (temp + final) against the
     output filesystem; refuse with `code=disk_full` before writing.
  7. Call `sovereign_dr::write_bundle`; then insert a `backup_set` row with
     `scope='dr'`, `data_epoch` = current epoch, `state='complete'`,
     `manifest_json` = the bundle manifest, and one `backup_artifact` per
     member with `sink_key = "<bundle path>#<member path>"`. Audit
     `BACKUP_CREATE` with `{kind:"dr", path, members, live}`.
- `modify:` `crates/sovereign/src/cli.rs` — `DrCmd::Export { out, db,
  master_key_path, config, backup_dir, include_config, include_backups,
  include_volumes, allow_live, no_key }`.
- `modify:` `crates/sovereign/src/commands.rs` — `dr export` is mutating
  (writes a file + rows); `--dry-run` prints the resolved members and sizes,
  and performs no snapshot.
- `modify:` `crates/sovereign-core/src/use_cases/backup.rs` — expose the
  epoch bump used by doc 10.2; export does **not** bump the epoch (a backup is
  a read of the current epoch), and the manifest records the exact value.
- `modify:` `crates/sovereign/openapi.json` — no route; the CLI command is
  documented in `llms.txt`.
- `modify:` `crates/sovereign/src/llms.txt` — `dr export|inspect|import` and
  the `.sovdr` summary.

**Exit criteria.** A stopped host exports in one command and the bundle
contains `state.db` + `master.key` + manifest; a host with a running job
refuses without `--allow-live`; `--allow-live` records `"live": true` and the
job ids in the audit; a missing master key fails unless `--no-key`; the
`backup_set` row and one artifact per member exist with matching hashes;
interrupting the export leaves no `.sovdr` at the output path.

---

## 5. Phase 18.3 — `dr inspect` and `dr import`

**Change.** Inspect proves what the bundle is without extracting. Import writes
only to a fresh target and refuses everything it cannot prove compatible.

**Files**

- `modify:` `crates/sovereign/src/commands_dr.rs` — `inspect <file>`:
  passphrase from `SOVEREIGN_DR_PASSPHRASE` or prompt; prints schema, source
  version/protocol, schema_version, data_epoch, live flag, member table with
  sizes/hashes, inventory; exit 0. A tampered bundle exits
  `AppExit::Upstream` (4) with `code=dr_tampered`.
- `modify:` `crates/sovereign/src/commands_dr.rs` — `import <file>`:

  **Preconditions, in order, before any write:**
  1. The target DB path (`--db`) must **not exist or be an empty file**. A
     non-empty DB is refused with `code=dr_target_not_fresh`; DR is not a
     restore-over-live operation (doc 10's live-DB refusal is the precedent).
  2. `SOVEREIGN_DR_PASSPHRASE` (or prompt), then `open_bundle`; a wrong
     passphrase or tamper writes nothing.
  3. `manifest.schema_version` ≤ the binary's maximum known migration →
     otherwise `code=schema_too_new` and a message naming the required binary.
  4. `manifest.data_epoch` is an integer; a target that somehow has an epoch
     (it is fresh, so `0`) accepts any source epoch. The epoch is recorded on
     import, and **every external route/backup state is treated as stale**:
     doc 10's epoch guard applies, reconciliation rebuilds routes.
  5. The bundle's `state.db` member hash verifies before extraction.

  **Writes:**
  1. Extract `state.db` to `<db>.tmp`, fsync, rename.
  2. If `master.key` is present, require the **local** passphrase
     (`SOVEREIGN_PASSPHRASE` or prompt), re-wrap the bare key with
     `sovereign_secrets_age::wrapped::wrap(local_passphrase, key)` and write it
     atomically to `--master-key-path` (default
     `connect::master_key_path`), mode 0600 on Unix. The export passphrase is
     never written anywhere.
  3. `--include-config` → copy to `--config-root` (default
     `/etc/sovereign/`), refusing to overwrite unless `--force-config`.
  4. `--include-backups` → write each snapshot into `--backup-dir` under its
     id; `backup` rows in the restored DB may reference them, so a missing
     member is an error, not a warning.
  5. `--include-volumes` → extract under `--volumes-root`, per app, with the
     same traversal checks as the format crate; refuse if a target directory
     exists and is non-empty unless `--force-volumes`.
  6. Open the restored DB with `SqliteState::open` (runs no migration; the
     schema must already be at or below head) and append
     `BACKUP_RESTORE` with `{kind:"dr", source:"<bundle manifest hash>"}` and
     actor `system`. This is the **first** write after extraction, and it is
     the only audit row that can be written post-hoc — document that the
     restore itself cannot be audited before the DB exists.
  7. Print a checklist: apps restored, key written, routes expected,
     `sovereign daemon start` next.

- `modify:` `crates/sovereign/src/cli.rs` — `DrCmd::Inspect { file }`,
  `DrCmd::Import { file, db, master_key_path, config_root, backup_dir,
  volumes_root, force_config, force_volumes, dry_run }`.
- `modify:` `crates/sovereign/src/commands.rs` — `dr import` is mutating;
  `--dry-run` opens + verifies + prints the write plan and writes nothing.
- `modify:` `crates/sovereign-core/src/domain/audit.rs` — reuse
  `BACKUP_CREATE`/`BACKUP_RESTORE`; no new family. Payload distinguishes
  `kind:"dr"`.

**Exit criteria.** An export from host A imports into an empty directory on
host B, starts a daemon, and lists every app with its URL after reconciliation;
an app secret encrypted on A decrypts on B (the key was re-wrapped under B's
passphrase); importing over a non-empty DB refuses before writing; a bundle
from a newer schema refuses with `schema_too_new`; a tampered bundle refuses
with `dr_tampered`; the restore audit row exists; `dr import --dry-run` leaves
the target directory byte-identical.

---

## 6. Phase 18.4 — The drill, the budgets, and the docs

**Change.** A round-trip test that a reviewer can run, a size/time budget, and
the operator documentation.

**Files**

- `new:` `crates/sovereign/tests/dr_roundtrip.rs` — builds a fixture host
  (SQLite with two apps, one domain, one secret, one backup row, one running
  job), exports with `--no-secrets-key` and with a key, imports into a temp
  dir, starts no daemon, asserts: app/domain/secret counts, the secret
  decrypts with the imported key, the epoch is the source epoch, the job rows
  exist and are **not** claimed by an engine (import never resumes work
  automatically), and a second import refuses.
- `new:` `scripts/dr-drill.sh` — the host-level version: export a disposable
  CX22, destroy it, import on a fresh one, `sovereign doctor --level basic`,
  deploy one app, assert `/health`. Part of the G4 evidence, run before a
  release.
- `modify:` `docs/plans/features/13-observability-release.md` — the soak script
  gains a weekly DR round-trip and records the bundle size/duration in
  `docs/release-evidence.md`.
- `new:` `docs/disaster-recovery.md` — the runbook: what is in the bundle,
  what is not (external DNS, Caddy's certificate cache, Docker images, logs),
  the quiesce rule, the RPO/RTO the export supports (RPO = export interval;
  RTO = import + reconcile + image pulls), the passphrase handling, and the
  refusal table with codes.
- `modify:` `README.md`, `crates/sovereign/llms.txt` — point at the runbook.

**Exit criteria.** `dr_roundtrip` passes in CI on Linux; the drill script
completes on two fresh hosts in under 30 minutes; the runbook's refusal table
matches the typed codes in the implementation (a test greps one against the
other).

---

## 7. Test family T20

| Test | Asserts |
|---|---|
| `bundle_roundtrips_bytes` | every member byte-identical after open |
| `bundle_rejects_wrong_passphrase` | no member yielded; distinct code |
| `bundle_rejects_tamper` | outer MAC and member hash both checked |
| `bundle_rejects_traversal_member` | `../`, absolute, symlink members refused |
| `bundle_rejects_unknown_schema` | `schema` mismatch fails before extraction |
| `export_refuses_a_live_host` | running job → `dr_host_live`, no file |
| `export_allow_live_records_it` | manifest `live:true`, audit lists jobs |
| `export_requires_a_key_or_no_key` | missing key fails; `--no-key` records absence |
| `export_records_a_backup_set` | scope `dr`, one artifact per member, hashes |
| `export_is_atomic` | interrupted export leaves no `.sovdr` |
| `import_requires_a_fresh_target` | non-empty DB refused, byte-identical |
| `import_rewraps_the_key_locally` | key unwraps with local passphrase only |
| `import_refuses_newer_schema` | `schema_too_new`; target untouched |
| `import_applies_the_epoch` | epoch recorded; routes rebuilt, no stale backup trusted |
| `import_does_not_resume_jobs` | jobs present, `queued`, no worker claims |
| `import_writes_the_restore_audit` | one `BACKUP_RESTORE` row, actor `system` |
| `import_dry_run_is_byte_identical` | target dir unchanged |
| `backups_members_are_required` | a `backup` row referencing a missing member fails |

---

## 8. Sequencing inside the slice

| Sub-phase | Commit | Why this order |
|---|---|---|
| 18.1 | format crate + tests | a verified container before any snapshot code writes into it (the `'dr'` scope value is already admitted by doc 10's `0035`) |
| 18.2 | export + live guard + backup set row | export is the producer the drill needs |
| 18.3 | inspect + import + refusal matrix | import is the dangerous half; every refusal is tested before the happy path is wired to a CLI |
| 18.4 | round-trip, drill, runbook | the evidence and the operator contract |

**Out of scope, explicitly:** live migration (copying a running host with
double-writes), incremental DR, cross-version import of a bundle from a newer
binary, and automatic import on boot. DR is a deliberate operator action with
a quiesce rule, not a replication protocol.
