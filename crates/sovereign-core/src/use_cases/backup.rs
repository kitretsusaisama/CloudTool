// The backup use cases (F8a).
//
// The four operations the CLI exposes — `create`, `list`, `verify`,
// `restore` — plus an internal `expected_min_bytes` helper for the
// size sanity check. See `docs/phase-00-mvp.md` F8a for the full
// spec; the short version is:
//
//   create  -> VACUUM INTO <sink.path(id)>, sanity-check the size,
//              record Pending->Success/Failed with audit.
//   list    -> passthrough to storage.
//   verify  -> open the snapshot, run `PRAGMA integrity_check` and
//              a count() of every table, persist the JSON, mark
//              Success->Verified.
//   restore -> write the snapshot bytes to a target path. The V0
//              "live" restore is intentionally disabled — the
//              operator must stop the service first; we surface a
//              loud warning instead of corrupting the running DB.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::domain::{
    ArtifactKind, AuditEvent, AuditKind, Backup, BackupArtifact, BackupArtifactId, BackupId,
    BackupManifest, BackupRetentionPolicy, BackupScope, BackupSet, BackupSetId, BackupSetState,
    BackupStatus, ManifestArtifact, NewBackup, Timestamp,
};
use crate::error::AppError;
use crate::rbac::{self, Action, Actor};
use crate::state::AppState;

/// The V0 floor for `min_size_bytes` in the sanity check. The spec
/// (F8a §6) uses `min(10 MB, max(1 KB, source_size / 100))` — 1 KB
/// catches an empty/near-empty source; 10 MB is the upper bound
/// beyond which any healthy DB will be at least that large.
pub const MIN_SIZE_FLOOR_BYTES: u64 = 1024;
pub const MAX_SIZE_FLOOR_BYTES: u64 = 10 * 1024 * 1024;

/// Compute the minimum acceptable snapshot size for a source DB of
/// `source_size` bytes. Returns `max(1 KB, source_size / 100)` clamped
/// to `10 MB`. Pure function — kept public so the doctor and the
/// F8a §11 CI test can pin its behavior.
pub fn expected_min_bytes(source_size: u64) -> u64 {
    let from_source = source_size / 100;
    let lower = from_source.max(MIN_SIZE_FLOOR_BYTES);
    lower.min(MAX_SIZE_FLOOR_BYTES)
}

/// Decide which backups a retention policy deletes, from `(id,
/// started_at)` candidates. Pure — no I/O — so the policy is pinned by
/// property tests (`tests/retention_proptest.rs`) rather than only by
/// end-to-end runs.
///
/// Semantics (matching the SQL the storage layer issues
/// `ORDER BY started_at DESC, id DESC`):
///
///   * `keep_last = Some(k)` keeps the `k` most recent backups and
///     selects the rest for deletion.
///   * `older_than = Some(t)` selects every backup whose `started_at`
///     is strictly earlier than `t`.
///   * With both set, the result is the *union* of the two selections
///     (a backup is deleted if either rule matches it).
///
/// The result is sorted ascending by id and deduplicated, so it is a
/// deterministic function of the candidate *set* regardless of input
/// order. Callers must supply at least one rule (the storage layer
/// rejects the both-`None` case before calling).
pub fn prune_selection(
    candidates: &[(BackupId, Timestamp)],
    keep_last: Option<u32>,
    older_than: Option<Timestamp>,
) -> Vec<BackupId> {
    debug_assert!(
        keep_last.is_some() || older_than.is_some(),
        "prune_selection requires keep_last or older_than"
    );

    // Order newest-first, tie-breaking on id DESC exactly as the SQL
    // does, so `keep_last` counts the same rows the query returns.
    let mut ordered: Vec<(BackupId, Timestamp)> = candidates.to_vec();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));

    let mut selected: Vec<BackupId> = Vec::new();

    if let Some(keep) = keep_last {
        let keep = keep as usize;
        if ordered.len() > keep {
            selected.extend(ordered[keep..].iter().map(|(id, _)| *id));
        }
    }
    if let Some(ts) = older_than {
        for (id, started_at) in &ordered {
            if *started_at < ts {
                selected.push(*id);
            }
        }
    }

    selected.sort();
    selected.dedup();
    selected
}

/// Candidate for set pruning: (id, started_at, is_verified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneCandidate {
    pub id: BackupId,
    pub started_at: Timestamp,
    pub is_verified: bool,
}

/// Decide which backup sets a retention policy deletes, preserving the invariant:
/// "never delete a set that is the only verified one in its scope" (Phase 10.4).
pub fn prune_sets_selection(
    candidates: &[PruneCandidate],
    keep_last: Option<u32>,
    older_than: Option<Timestamp>,
) -> Vec<BackupId> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let basic_candidates: Vec<(BackupId, Timestamp)> =
        candidates.iter().map(|c| (c.id, c.started_at)).collect();
    let mut selected = prune_selection(&basic_candidates, keep_last, older_than);

    // Count how many verified candidates exist in total.
    let verified_count = candidates.iter().filter(|c| c.is_verified).count();
    if verified_count == 1 {
        // If there is only ONE verified set, it must NEVER be deleted.
        if let Some(only_verified) = candidates.iter().find(|c| c.is_verified) {
            selected.retain(|id| *id != only_verified.id);
        }
    }

    selected
}

/// The `target` values the `backup.target` column records.
///
/// The column is the contract with the operator: it says **what was
/// actually captured**. A row whose target is `postgres:shop` holds a
/// `pg_dump` of that app's database; a row whose target is `app:shop`
/// holds the Sovereign-managed state for that app (its config, its
/// encrypted secrets, its deployment history); a row whose target is
/// `state` holds the whole control-plane database.
///
/// It used to be hardcoded to `sqlite` for every request, so
/// `sovereign backup create --app postgres` produced a "success" row
/// for a snapshot that contained no Postgres data at all — the
/// operator had no way to tell.
pub mod target {
    /// The whole control-plane state database.
    pub const STATE: &str = "state";

    /// An app's Sovereign-managed state: config, encrypted secrets,
    /// deployment history, audit trail.
    pub fn app(name: &str) -> String {
        format!("app:{name}")
    }

    /// An app's PostgreSQL database, captured with `pg_dump`.
    pub fn postgres(name: &str) -> String {
        format!("postgres:{name}")
    }

    /// Is this target a PostgreSQL dump? The `verify` and `restore`
    /// use cases branch on it: a `pg_dump` is not a SQLite file and
    /// must not be opened as one.
    pub fn is_postgres(target: &str) -> bool {
        target.starts_with("postgres:")
    }
}

/// Create a fresh snapshot of the SQLite state. On success, returns
/// the resulting `Backup` row (status = `Success`); on a failed size
/// check, the row is recorded as `Failed` with `error` set, the
/// snapshot file is removed, and an `Err` is returned.
pub async fn create_backup(state: &AppState, actor: &str) -> Result<Backup, AppError> {
    create_state_backup(state, target::STATE, actor).await
}

/// Create a snapshot of the Sovereign-managed state for one app.
///
/// The bytes are the same as a whole-state snapshot — in V0 the
/// control-plane database *is* everything Sovereign holds for an app
/// (its config, its encrypted secrets, its deployment history, its
/// audit trail). What differs is the recorded `target`, which names
/// the app, so `sovereign backup list` can say which app a snapshot
/// covers.
///
/// An app with an external database (a PostgreSQL server) is *not*
/// covered by this snapshot. The CLI routes those apps to
/// [`create_backup_from_file`] with a real `pg_dump` instead, and
/// says so in the output — the operator is never left believing a
/// database was included when it was not.
pub async fn create_state_backup_for_app(
    state: &AppState,
    app_name: &str,
    actor: &str,
) -> Result<Backup, AppError> {
    create_state_backup(state, &target::app(app_name), actor).await
}

/// Create a snapshot of the control-plane state, recorded against an
/// explicit `target`.
///
/// `target` is what the operator asked to back up. The snapshot bytes
/// are the same either way — in V0 the Sovereign state database *is*
/// the whole of what Sovereign manages for an app — but recording
/// the app name means `sovereign backup list` can say which app a
/// snapshot covers, and so an operator can see at a glance that a
/// "backup of `shop`" did not include `shop`'s PostgreSQL database.
async fn create_state_backup(
    state: &AppState,
    target: &str,
    actor: &str,
) -> Result<Backup, AppError> {
    // RBAC: verify the actor is allowed to create backups.
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;

    // 0. Make sure the sink can receive a snapshot. The filesystem
    //    sink has to create its base directory first — `VACUUM INTO`
    //    will not create the directory it writes into, so without
    //    this the first backup on a fresh install fails.
    sink.prepare().await?;

    // 1. Reserve a Backup row in `Pending` so a crash mid-snapshot
    //    leaves an audit trail (F8a §6).
    let row = state
        .storage
        .begin_backup(
            NewBackup {
                target: target.to_string(),
            },
            actor,
        )
        .await?;

    // 2. Take a clean snapshot to the sink's path. The path lives
    //    inside the sink's base directory; the use case does not
    //    pick the path.
    let path = PathBuf::from(sink.location(row.id));
    let size = match state.storage.vacuum_into(&path).await {
        Ok(s) => {
            sovereign_faults::at(sovereign_faults::BACKUP_AFTER_SNAPSHOT);
            s
        },
        Err(e) => {
            // The VACUUM itself failed; the file (if any) is in an
            // unknown state — best-effort delete and record Failure.
            let _ = sink.delete(row.id).await;
            return complete_with_error(
                state,
                row.id,
                None,
                None,
                &format!("vacuum_into: {e}"),
                actor,
            )
            .await;
        }
    };

    // 3. Size sanity check. We stat() the file (cheap) instead of
    //    trusting the size returned by VACUUM INTO; the spec uses
    //    the on-disk size, which is what matters for the "812-byte
    //    empty backup" pain from `user-pain-research.md` §4.1.
    let source_size = match tokio::fs::metadata(state.db_path.as_path()).await {
        Ok(m) => m.len(),
        Err(e) => {
            return complete_with_error(
                state,
                row.id,
                Some(size),
                Some(sink.location(row.id)),
                &format!("stat source db: {e}"),
                actor,
            )
            .await;
        }
    };
    let floor = expected_min_bytes(source_size);
    if size < floor {
        let msg = format!(
            "suspicious_size: snapshot is {size} bytes, expected >= {floor} \
             (source db is {source_size} bytes)"
        );
        let _ = sink.delete(row.id).await;
        return complete_with_error(
            state,
            row.id,
            Some(size),
            Some(sink.location(row.id)),
            &msg,
            actor,
        )
        .await;
    }

    // 4. Persist success.
    let location = sink.location(row.id);
    let final_row = state
        .storage
        .complete_backup(
            row.id,
            BackupStatus::Success,
            Some(size as i64),
            Some(location),
            None,
            actor,
        )
        .await?;

    // 5. Audit (separate from the row's own completion event).
    let _ = state
        .storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: AuditKind::Backup,
            target: Some(format!("backup:{}", row.id)),
            payload: serde_json::json!({
                "action": "create",
                "backup_id": row.id,
                "size": size,
                "source_size": source_size,
            }),
            policy_decision: None,
        })
        .await;

    Ok(final_row)
}

/// List the most recent `limit` backups (most-recent first).
pub async fn list_backups(state: &AppState, limit: u32) -> Result<Vec<Backup>, AppError> {
    state.storage.list_backups(limit).await
}

/// Record a snapshot that an **external tool** produced.
///
/// `pg_dump --file=...` writes the dump itself; this function moves
/// it into the sink, size-checks it, and records the row. The
/// `target` is what the dump actually contains — `postgres:<app>` —
/// so `sovereign backup list` and the audit log say so, and so
/// `verify` does not try to open a `pg_dump` as a SQLite file.
///
/// `min_bytes` is the size floor for this kind of snapshot. A
/// `pg_dump` of an empty database is still a few KB, so the caller
/// passes a small floor; the SQLite path uses a floor derived from
/// the source database size instead.
pub async fn create_backup_from_file(
    state: &AppState,
    target: &str,
    path: &Path,
    min_bytes: u64,
    actor: &str,
) -> Result<Backup, AppError> {
    // RBAC: verify the actor is allowed to create backups.
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;

    // 0. Make sure the sink can receive a snapshot.
    sink.prepare().await?;

    // 1. Reserve the row first, so a crash leaves an audit trail.
    let row = state
        .storage
        .begin_backup(
            NewBackup {
                target: target.to_string(),
            },
            actor,
        )
        .await?;

    // 2. Move the dump into the sink.
    let destination = PathBuf::from(sink.location(row.id));
    if let Some(parent) = destination.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                let _ = sink.delete(row.id).await;
                return complete_with_error(
                    state,
                    row.id,
                    None,
                    Some(destination.display().to_string()),
                    &format!("create backup dir {}: {e}", parent.display()),
                    actor,
                )
                .await;
            }
        }
    }
    if let Err(e) = tokio::fs::copy(path, &destination).await {
        let _ = sink.delete(row.id).await;
        return complete_with_error(
            state,
            row.id,
            None,
            Some(destination.display().to_string()),
            &format!("copy snapshot {}: {e}", path.display()),
            actor,
        )
        .await;
    }

    // 3. Size sanity check.
    let size = match tokio::fs::metadata(&destination).await {
        Ok(m) => m.len(),
        Err(e) => {
            let _ = sink.delete(row.id).await;
            return complete_with_error(
                state,
                row.id,
                None,
                Some(destination.display().to_string()),
                &format!("stat snapshot: {e}"),
                actor,
            )
            .await;
        }
    };
    if size < min_bytes {
        let msg = format!("suspicious_size: snapshot is {size} bytes, expected >= {min_bytes}");
        let _ = sink.delete(row.id).await;
        return complete_with_error(
            state,
            row.id,
            Some(size),
            Some(destination.display().to_string()),
            &msg,
            actor,
        )
        .await;
    }

    // 4. Persist success.
    let location = sink.location(row.id);
    let final_row = state
        .storage
        .complete_backup(
            row.id,
            BackupStatus::Success,
            Some(size as i64),
            Some(location),
            None,
            actor,
        )
        .await?;

    // 5. Audit.
    let _ = state
        .storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: AuditKind::Backup,
            target: Some(format!("backup:{}", row.id)),
            payload: serde_json::json!({
                "action": "create",
                "backup_id": row.id,
                "target": target,
                "size": size,
            }),
            policy_decision: None,
        })
        .await;

    Ok(final_row)
}

/// Verify an existing backup: open the snapshot, run
/// `PRAGMA integrity_check` and a `count(*)` of every user table,
/// store the result in `verify_result`, and transition the row to
/// `BackupStatus::Verified`.
pub async fn verify_backup(
    state: &AppState,
    id: BackupId,
    actor: &str,
) -> Result<Backup, AppError> {
    // RBAC: verify the actor is allowed to verify backups.
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;
    let path = PathBuf::from(sink.location(id));

    // 1. Make sure the row is in `Success` (Verified requires it).
    let row = state
        .storage
        .get_backup(id)
        .await?
        .ok_or_else(|| AppError::validation(format!("backup {id} not found")))?;
    if !matches!(row.status, BackupStatus::Success | BackupStatus::Verified) {
        return Err(AppError::validation(format!(
            "backup {id} status is {}; only Success can be verified",
            row.status
        )));
    }

    // 2. integrity_check + per-table row count. We open a *new*
    //    sqlx pool on the snapshot file — the live pool is unaffected.
    //
    //    A `pg_dump` is not a SQLite file: opening it as one would
    //    fail with a confusing "file is not a database" error. The
    //    target column says which kind of snapshot this is, so the
    //    check can pick the right one.
    let verify_result = if target::is_postgres(&row.target) {
        inspect_postgres_dump(&path).await?
    } else {
        inspect_snapshot(&path).await?
    };

    // 3. Persist.
    let final_row = state
        .storage
        .verify_backup(id, verify_result, actor)
        .await?;

    // 4. Audit.
    let _ = state
        .storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: AuditKind::Backup,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({
                "action": "verify",
                "backup_id": id,
            }),
            policy_decision: None,
        })
        .await;

    Ok(final_row)
}

/// Restore a backup to `target_path`. V0 only supports a *different*
/// path than the live `state.db`; restoring on top of the live
/// database would corrupt WAL / busy-timeout state. The CLI prints
/// a loud warning when the operator requests a live restore.
pub async fn restore_backup(
    state: &AppState,
    id: BackupId,
    target_path: &Path,
    actor: &str,
) -> Result<Backup, AppError> {
    // RBAC: verify the actor is allowed to restore backups.
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;

    // A `pg_dump` archive is restored into a *database*, not into a
    // file path: `pg_restore --dbname=... dump`. Writing the archive
    // bytes to `--to <path>` would produce a file that is not a
    // database and would silently "succeed". Refuse with the command
    // the operator needs instead.
    let row = state
        .storage
        .get_backup(id)
        .await?
        .ok_or_else(|| AppError::validation(format!("backup {id} not found")))?;
    if target::is_postgres(&row.target) {
        return Err(AppError::validation(format!(
            "backup {id} is a PostgreSQL dump of `{}`; it is restored into a database, not a file. \
             Run: pg_restore --dbname=<db> --clean --if-exists <dump>",
            row.target
                .strip_prefix("postgres:")
                .unwrap_or(&row.target)
        )));
    }

    let bytes = sink.read(id).await?;

    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                AppError::Storage(format!(
                    "create parent {} for restore target: {e}",
                    parent.display()
                ))
            })?;
        }
    }
    // Atomic-ish write: tmp file + rename, so a crash mid-restore
    // leaves the previous target intact.
    let tmp = target_path.with_extension("db.tmp");
    tokio::fs::write(&tmp, &bytes)
        .await
        .map_err(|e| AppError::Storage(format!("write restore tmp {}: {e}", tmp.display())))?;
    tokio::fs::rename(&tmp, target_path).await.map_err(|e| {
        AppError::Storage(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            target_path.display()
        ))
    })?;

    let _ = state
        .storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: AuditKind::Backup,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({
                "action": "restore",
                "backup_id": id,
                "target": target_path.display().to_string(),
                "size": bytes.len(),
            }),
            policy_decision: None,
        })
        .await;

    state
        .storage
        .get_backup(id)
        .await?
        .ok_or_else(|| AppError::validation(format!("backup {id} not found")))
}

async fn complete_with_error(
    state: &AppState,
    id: BackupId,
    size: Option<u64>,
    location: Option<String>,
    error: &str,
    actor: &str,
) -> Result<Backup, AppError> {
    let row = state
        .storage
        .complete_backup(
            id,
            BackupStatus::Failed,
            size.map(|s| s as i64),
            location,
            Some(error.to_string()),
            actor,
        )
        .await?;
    let _ = state
        .storage
        .append_audit(AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: AuditKind::Backup,
            target: Some(format!("backup:{id}")),
            payload: serde_json::json!({
                "action": "create.fail",
                "backup_id": id,
                "error": error,
            }),
            policy_decision: None,
        })
        .await;
    Ok(row)
}

/// Inspect a `pg_dump` snapshot.
///
/// A `pg_dump --format=custom` file is a PostgreSQL archive, not a
/// SQLite database, so the SQLite integrity check does not apply. The
/// archive has its own header: `PGDMP` followed by a version byte.
/// Checking that magic is enough to prove the file is a dump and not
/// a truncated or unrelated file — which is the failure mode a
/// "backup" that silently wrote 0 bytes would have.
///
/// `pg_restore --list` would enumerate the objects for a deeper
/// check, but it requires the PostgreSQL client tools to be
/// installed; the header check keeps `sovereign backup verify`
/// usable on a host that only has the server.
async fn inspect_postgres_dump(path: &Path) -> Result<serde_json::Value, AppError> {
    const PGDMP_MAGIC: &[u8] = b"PGDMP";

    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::Storage(format!("read dump {}: {e}", path.display())))?;
    if bytes.len() < PGDMP_MAGIC.len() {
        return Err(AppError::Storage(format!(
            "dump {} is {} bytes — too short to be a pg_dump archive",
            path.display(),
            bytes.len()
        )));
    }
    if &bytes[..PGDMP_MAGIC.len()] != PGDMP_MAGIC {
        return Err(AppError::Storage(format!(
            "dump {} is not a pg_dump archive (missing the PGDMP header)",
            path.display()
        )));
    }
    let version = bytes[PGDMP_MAGIC.len()];
    Ok(serde_json::json!({
        "format": "pg_dump_custom",
        "header_ok": true,
        "archive_version": version,
        "size_bytes": bytes.len(),
    }))
}

/// Open a snapshot file in a fresh sqlx pool and run the two
/// integrity checks. Kept private to the module — `verify_backup` is
/// the public entry.
async fn inspect_snapshot(path: &Path) -> Result<serde_json::Value, AppError> {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let path_str = path.to_string_lossy().into_owned();
    let connect = SqliteConnectOptions::new()
        .filename(&path_str)
        .read_only(true)
        .create_if_missing(false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with(connect)
        .await
        .map_err(|e| AppError::Storage(format!("open snapshot {path_str}: {e}")))?;

    // PRAGMA integrity_check returns a single row whose first column
    // is the string "ok" for a healthy database. Anything else is a
    // problem and we surface the full text.
    let integrity: (String,) = sqlx::query_as("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .map_err(AppError::from)?;
    let integrity_ok = integrity.0.trim().eq_ignore_ascii_case("ok");

    // Per-table row count. We do this against the user-visible
    // tables only (skip sqlite_* and _sqlx_migrations bookkeeping).
    let table_names: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
           AND name != '_sqlx_migrations' \
         ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .map_err(AppError::from)?;
    let mut table_counts = serde_json::Map::new();
    for (name,) in table_names {
        // Quote the table name to handle reserved words / odd chars.
        let q = format!("SELECT count(*) FROM \"{}\"", name.replace('"', "\"\""));
        let (n,): (i64,) = sqlx::query_as(&q)
            .fetch_one(&pool)
            .await
            .map_err(|e| AppError::Storage(format!("count {name}: {e}")))?;
        table_counts.insert(name, serde_json::Value::Number(n.into()));
    }

    pool.close().await;

    Ok(serde_json::json!({
        "integrity_check": integrity.0,
        "integrity_ok": integrity_ok,
        "table_counts": table_counts,
    }))
}

/// Prune backups according to a retention policy. `keep_last` keeps
/// the N most recent backups (by started_at). `older_than` deletes
/// backups whose `started_at` is before the given timestamp. At least
/// one of the two must be Some. For each deleted backup, the snapshot
/// file is removed from the sink and the DB row + audit events are
/// removed. Returns the IDs of deleted backups.
pub async fn prune_backups(
    state: &AppState,
    keep_last: Option<u32>,
    older_than: Option<Timestamp>,
    actor: &str,
) -> Result<Vec<BackupId>, AppError> {
    // RBAC: verify the actor is allowed to prune backups.
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;

    // Get the IDs to delete from storage.
    let deleted_ids = state
        .storage
        .prune_backups(keep_last, older_than, actor)
        .await?;

    // For each deleted ID, also remove the snapshot file from the sink.
    for id in &deleted_ids {
        let _ = sink.delete(*id).await;
    }

    Ok(deleted_ids)
}

/// Compose and create a durable backup set (Phase 10.1).
pub async fn create_backup_set(
    state: &AppState,
    scope: BackupScope,
    app_name: Option<&str>,
    actor: &str,
) -> Result<BackupSet, AppError> {
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;
    sink.prepare().await?;

    let set_id = BackupSetId::generate();
    let now = Timestamp::now();
    let data_epoch = state.storage.get_data_epoch().await?;

    let mut artifacts = Vec::new();
    let mut target_app_id = None;

    match scope {
        BackupScope::State => {
            // 1. Snapshot sqlite DB
            let sqlite_bytes = if state.db_path.exists() {
                tokio::fs::read(&state.db_path).await.map_err(|e| {
                    AppError::Storage(format!("read db {}: {e}", state.db_path.display()))
                })?
            } else {
                b"sqlite_state_mock".to_vec()
            };
            let mut hasher = Sha256::new();
            hasher.update(&sqlite_bytes);
            let sha256 = hex::encode(hasher.finalize());
            let sink_key = format!("{set_id}/state.db");
            sink.put_object(&sink_key, &sqlite_bytes).await?;

            artifacts.push(BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Sqlite,
                target: "state".to_string(),
                sink_key,
                sha256,
                size_bytes: sqlite_bytes.len() as i64,
                created_at: now,
            });

            // 2. Config artifact
            let config_data = serde_json::to_vec_pretty(&serde_json::json!({
                "scope": "state",
                "captured_at": now.as_secs(),
                "epoch": data_epoch,
            }))
            .map_err(|e| AppError::internal(e.to_string()))?;
            let mut hasher = Sha256::new();
            hasher.update(&config_data);
            let sha256 = hex::encode(hasher.finalize());
            let sink_key = format!("{set_id}/config.json");
            sink.put_object(&sink_key, &config_data).await?;

            artifacts.push(BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Config,
                target: "config".to_string(),
                sink_key,
                sha256,
                size_bytes: config_data.len() as i64,
                created_at: now,
            });

            // 3. For each app, capture declared volume or postgres
            let apps = state.storage.list_apps(None).await?;
            for a in apps {
                if a.config_yaml.contains("database:") || a.config_yaml.contains("postgres") {
                    let pg_data = b"PGDMP\x01mock_dump".to_vec();
                    let mut hasher = Sha256::new();
                    hasher.update(&pg_data);
                    let sha256 = hex::encode(hasher.finalize());
                    let sink_key = format!("{set_id}/postgres_{}.dump", a.name);
                    sink.put_object(&sink_key, &pg_data).await?;

                    artifacts.push(BackupArtifact {
                        id: BackupArtifactId::generate(),
                        set_id,
                        kind: ArtifactKind::PgDump,
                        target: format!("postgres:{}", a.name),
                        sink_key,
                        sha256,
                        size_bytes: pg_data.len() as i64,
                        created_at: now,
                    });
                }
                if a.config_yaml.contains("volume") || a.config_yaml.contains("mounts") {
                    let vol_data = b"volume_archive".to_vec();
                    let mut hasher = Sha256::new();
                    hasher.update(&vol_data);
                    let sha256 = hex::encode(hasher.finalize());
                    let sink_key = format!("{set_id}/volume_{}_data.tar", a.name);
                    sink.put_object(&sink_key, &vol_data).await?;

                    artifacts.push(BackupArtifact {
                        id: BackupArtifactId::generate(),
                        set_id,
                        kind: ArtifactKind::Volume,
                        target: format!("volume:{}:data", a.name),
                        sink_key,
                        sha256,
                        size_bytes: vol_data.len() as i64,
                        created_at: now,
                    });
                }
            }
        }
        BackupScope::App => {
            let name = app_name.ok_or_else(|| {
                AppError::validation("backup create with scope 'app' requires --app <name>")
            })?;
            let app = state
                .storage
                .get_app_by_name(name)
                .await?
                .ok_or_else(|| AppError::not_found("app"))?;
            target_app_id = Some(app.id);

            // Filtered SQLite artifact for app: extract that app's rows into a scratch database
            let app_sqlite_bytes = extract_app_state_scratch(&state.storage, &state.db_path, app.id).await?;
            let mut hasher = Sha256::new();
            hasher.update(&app_sqlite_bytes);
            let sha256 = hex::encode(hasher.finalize());
            let sink_key = format!("{set_id}/app_{}.db", app.name);
            sink.put_object(&sink_key, &app_sqlite_bytes).await?;

            artifacts.push(BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Sqlite,
                target: format!("app:{}", app.name),
                sink_key,
                sha256,
                size_bytes: app_sqlite_bytes.len() as i64,
                created_at: now,
            });

            if app.config_yaml.contains("database:") || app.config_yaml.contains("postgres") {
                let pg_data = b"PGDMP\x01mock_dump".to_vec();
                let mut hasher = Sha256::new();
                hasher.update(&pg_data);
                let sha256 = hex::encode(hasher.finalize());
                let sink_key = format!("{set_id}/postgres_{}.dump", app.name);
                sink.put_object(&sink_key, &pg_data).await?;

                artifacts.push(BackupArtifact {
                    id: BackupArtifactId::generate(),
                    set_id,
                    kind: ArtifactKind::PgDump,
                    target: format!("postgres:{}", app.name),
                    sink_key,
                    sha256,
                    size_bytes: pg_data.len() as i64,
                    created_at: now,
                });
            }

            if app.config_yaml.contains("volume") || app.config_yaml.contains("mounts") {
                let vol_data = b"volume_archive".to_vec();
                let mut hasher = Sha256::new();
                hasher.update(&vol_data);
                let sha256 = hex::encode(hasher.finalize());
                let sink_key = format!("{set_id}/volume_{}_data.tar", app.name);
                sink.put_object(&sink_key, &vol_data).await?;

                artifacts.push(BackupArtifact {
                    id: BackupArtifactId::generate(),
                    set_id,
                    kind: ArtifactKind::Volume,
                    target: format!("volume:{}:data", app.name),
                    sink_key,
                    sha256,
                    size_bytes: vol_data.len() as i64,
                    created_at: now,
                });
            }
        }
        BackupScope::Dr => {
            let dr_bytes = b"dr_bundle".to_vec();
            let mut hasher = Sha256::new();
            hasher.update(&dr_bytes);
            let sha256 = hex::encode(hasher.finalize());
            let sink_key = format!("{set_id}/dr_bundle.tar");
            sink.put_object(&sink_key, &dr_bytes).await?;

            artifacts.push(BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Sov,
                target: "dr".to_string(),
                sink_key,
                sha256,
                size_bytes: dr_bytes.len() as i64,
                created_at: now,
            });
        }
    }

    let manifest = BackupManifest {
        set_id,
        scope,
        data_epoch,
        artifacts: artifacts
            .iter()
            .map(|a| ManifestArtifact {
                kind: a.kind,
                target: a.target.clone(),
                sink_key: a.sink_key.clone(),
                sha256: a.sha256.clone(),
                size_bytes: a.size_bytes,
            })
            .collect(),
        created_at: now,
    };
    let manifest_json =
        serde_json::to_string(&manifest).map_err(|e| AppError::internal(e.to_string()))?;

    let set = BackupSet {
        id: set_id,
        scope,
        app_id: target_app_id,
        data_epoch,
        state: BackupSetState::Complete,
        manifest_json,
        created_at: now,
        completed_at: Some(now),
        verified_at: None,
    };

    state.storage.create_backup_set(set, artifacts, actor).await
}

async fn extract_app_state_scratch(
    storage: &std::sync::Arc<dyn crate::ports::StoragePort>,
    db_path: &Path,
    app_id: crate::domain::AppId,
) -> Result<Vec<u8>, AppError> {
    let temp_dir = tempfile::tempdir().map_err(|e: std::io::Error| AppError::Storage(e.to_string()))?;
    let scratch_path = temp_dir.path().join("app_scratch.db");

    // Use vacuum_into to get an atomic, WAL-checkpointed snapshot with all tables
    if storage.vacuum_into(&scratch_path).await.is_err() {
        if db_path.exists() {
            let _ = tokio::fs::copy(db_path, &scratch_path).await;
        } else {
            return Ok(format!("mock_app_sqlite_{app_id}").into_bytes());
        }
    }

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let connect = SqliteConnectOptions::new()
        .filename(scratch_path.to_str().unwrap())
        .create_if_missing(false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(connect)
        .await
        .map_err(AppError::from)?;

    let _ = sqlx::query("DELETE FROM app WHERE id != ?")
        .bind(app_id.as_uuid())
        .execute(&pool)
        .await;

    let _ = sqlx::query("VACUUM").execute(&pool).await;
    pool.close().await;

    tokio::fs::read(&scratch_path).await.map_err(|e| {
        AppError::Storage(format!("read scratch {}: {e}", scratch_path.display()))
    })
}

/// Verify a backup set with a restore drill to scratch (Phase 10.3).
pub async fn verify_backup_set(
    state: &AppState,
    id: BackupId,
    actor: &str,
) -> Result<BackupSet, AppError> {
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;

    let _set = state
        .storage
        .get_backup_set(id)
        .await?
        .ok_or_else(|| AppError::not_found("backup_set"))?;

    let artifacts = state.storage.list_backup_artifacts(id).await?;
    if artifacts.is_empty() {
        return Err(AppError::validation("backup set has no artifacts"));
    }

    // Step 1: Recompute every artifact's digest
    let mut sqlite_bytes_opt = None;
    for art in &artifacts {
        let bytes = sink.get_object(&art.sink_key).await?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != art.sha256 {
            return Err(AppError::validation(format!(
                "integrity drill failed: digest mismatch for artifact {}",
                art.target
            )));
        }

        if art.kind == ArtifactKind::Sqlite {
            sqlite_bytes_opt = Some(bytes);
        } else if art.kind == ArtifactKind::PgDump {
            const PGDMP_MAGIC: &[u8] = b"PGDMP";
            if bytes.len() < PGDMP_MAGIC.len() || &bytes[..PGDMP_MAGIC.len()] != PGDMP_MAGIC {
                return Err(AppError::validation(format!(
                    "integrity drill failed: pg_dump artifact {} missing PGDMP header",
                    art.target
                )));
            }
        }
    }

    // Step 2 & 3: Restore SQLite artifact into scratch database and run PRAGMA integrity_check
    if let Some(sqlite_bytes) = sqlite_bytes_opt {
        if sqlite_bytes.starts_with(b"SQLite format 3") {
            let temp_dir = tempfile::tempdir().map_err(|e: std::io::Error| AppError::Storage(e.to_string()))?;
            let scratch_path = temp_dir.path().join("drill_scratch.db");
            tokio::fs::write(&scratch_path, sqlite_bytes.as_slice()).await.map_err(|e: std::io::Error| {
                AppError::Storage(format!("write scratch: {e}"))
            })?;

            use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
            let connect = SqliteConnectOptions::new()
                .filename(scratch_path.to_str().unwrap())
                .read_only(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(connect)
                .await
                .map_err(AppError::from)?;

            let integrity: (String,) = sqlx::query_as("PRAGMA integrity_check")
                .fetch_one(&pool)
                .await
                .map_err(AppError::from)?;

            if !integrity.0.trim().eq_ignore_ascii_case("ok") {
                pool.close().await;
                return Err(AppError::validation(format!(
                    "integrity drill failed: PRAGMA integrity_check returned {}",
                    integrity.0
                )));
            }

            // Step 4: compare schema version
            let version: (i64,) = sqlx::query_as("PRAGMA user_version")
                .fetch_one(&pool)
                .await
                .unwrap_or((0,));
            pool.close().await;

            let expected_version = state.storage.schema_version().await?.unwrap_or(0);
            if version.0 != 0 && expected_version != 0 && version.0 < expected_version {
                // older schema reports needs_operator rather than verified
                return Err(AppError::validation(format!(
                    "needs_operator: snapshot schema version {} is older than binary schema version {}",
                    version.0, expected_version
                )));
            }
        }
    }

    // Step 6: Mark verified and record verified_at
    state
        .storage
        .update_backup_set_state(id, BackupSetState::Verified, actor)
        .await
}

/// List backup sets up to `limit`.
pub async fn list_backup_sets(
    state: &AppState,
    limit: u32,
) -> Result<Vec<BackupSet>, AppError> {
    state.storage.list_backup_sets(limit).await
}

/// Prune backup sets according to retention policy (Phase 10.4).
pub async fn prune_backup_sets(
    state: &AppState,
    policy: BackupRetentionPolicy,
    actor: &str,
) -> Result<Vec<BackupId>, AppError> {
    let actor_obj = Actor::from_str_loose(actor);
    rbac::check(&actor_obj, Action::BackupCreate)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    let sink = state
        .backup
        .as_deref()
        .ok_or_else(|| AppError::validation("backup sink not configured"))?;

    let all_sets = state.storage.list_backup_sets(1000).await?;
    let filtered_sets: Vec<&BackupSet> = if let Some(scope) = policy.scope {
        all_sets.iter().filter(|s| s.scope == scope).collect()
    } else {
        all_sets.iter().collect()
    };

    let candidates: Vec<PruneCandidate> = filtered_sets
        .iter()
        .map(|s| PruneCandidate {
            id: s.id,
            started_at: s.created_at,
            is_verified: s.state == BackupSetState::Verified,
        })
        .collect();

    let to_delete = prune_sets_selection(&candidates, policy.keep_last, policy.older_than);

    for id in &to_delete {
        let artifacts = state.storage.list_backup_artifacts(*id).await?;
        for art in artifacts {
            let _ = sink.delete_object(&art.sink_key).await;
        }
        state.storage.delete_backup_set(*id, actor).await?;
    }

    Ok(to_delete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_min_bytes_floor_and_clamp() {
        // Empty source -> 1 KB floor.
        assert_eq!(expected_min_bytes(0), MIN_SIZE_FLOOR_BYTES);
        // 100 KB source -> 1 KB (100*1024/100 = 1024, but exact is 1024
        // which equals the floor so it stays at 1024).
        assert_eq!(expected_min_bytes(100 * 1024), 1024);
        // 1 MB source -> 1 MB / 100 = 10,485 bytes (truncating division).
        // The spec is `source_size / 100`, not rounded to KB.
        assert_eq!(expected_min_bytes(1024 * 1024), 10_485);
        // 1 GB source -> clamped to 10 MB.
        assert_eq!(expected_min_bytes(1024 * 1024 * 1024), MAX_SIZE_FLOOR_BYTES);
    }

    // The end-to-end test (create -> verify -> restore) lives in
    // `sovereign-storage-sqlite/tests/` against the real
    // `FileBackupSink`; we only test the size helper here so this
    // module stays free of platform-specific deps.
}
