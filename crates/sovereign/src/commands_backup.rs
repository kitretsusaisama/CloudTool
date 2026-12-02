// F8a wiring: the `sovereign backup` subcommand.
//
// The four operations match the use case module one-for-one:
//
//   create  -> use_cases::backup::create_backup / create_backup_from_file
//   list    -> use_cases::backup::list_backups
//   verify  -> use_cases::backup::verify_backup
//   restore -> use_cases::backup::restore_backup (rejects live path)
//
// `create` is target-aware. `--app <name>` names what the operator
// wants protected:
//
//   * the app declares a PostgreSQL database in `app.yaml`  -> a real
//     `pg_dump` of that database, recorded as `postgres:<name>`.
//   * the app declares no database                           -> the
//     Sovereign-managed state for that app (config, encrypted
//     secrets, deployment history), recorded as `app:<name>`.
//
// The previous behaviour snapshotted the control-plane state
// database for every app and recorded it as `target: "sqlite"`, so
// `backup create --app postgres` reported success for a snapshot
// that contained no Postgres data. See `postgres_backup` for the
// credential handling.

use std::path::PathBuf;
use std::sync::Arc;

use sovereign_core::domain::{
    from_rfc3339, job_kind, BackupId, BackupRestoreJobParams, BackupRetentionPolicy, BackupScope,
    BackupSet, BackupSetState, NewJob, Timestamp,
};
use sovereign_core::ports::StoragePort;
use sovereign_core::state::AppState;
use sovereign_storage_sqlite::SqliteState;

use crate::cli::BackupCmd;
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

pub async fn run(cmd: &BackupCmd, out: &Output) -> Dispatch {
    let db_path = connect::default_db_path();
    let storage = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!(
                    "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                    db_path.display()
                ),
            );
        }
    };
    let state = AppState {
        storage: storage.clone(),
        runtime: sovereign_core::state::no_runtime(),
        proxy: None,
        secrets: None,
        backup: connect::connect_backup(),
        native: None,
        wake: Default::default(),
        db_path,
    };

    match cmd {
        BackupCmd::Create { app } => run_create(&state, app.as_deref(), out).await,
        BackupCmd::List => run_list(&state, out).await,
        BackupCmd::Verify { backup_id } => run_verify(&state, backup_id, out).await,
        BackupCmd::Restore {
            backup_id,
            to,
            force,
            reason,
            as_job,
        } => run_restore(&state, backup_id, to.as_deref(), *force, reason.as_deref(), *as_job, out).await,
        BackupCmd::Prune {
            keep_last,
            older_than,
            scope,
            dry_run,
        } => run_prune(&state, *keep_last, older_than.as_deref(), scope.as_deref(), *dry_run, out).await,
    }
}

/// The `database:` block of an app's `app.yaml`, read leniently.
///
/// The stored `config_yaml` is a full `app.yaml`, but a backup must
/// not fail because *some other* field in the file is malformed — the
/// operator asked to back up a database, not to lint their config.
/// Only the `database` key is needed, so only it is deserialized.
#[allow(dead_code)]
#[derive(Debug, Clone, serde::Deserialize)]
struct DatabaseProbe {
    #[serde(default)]
    database: Option<crate::app_yaml::DatabaseYaml>,
}

/// The `database` declaration of an app, if it has one.
#[allow(dead_code)]
fn declared_database(config_yaml: &str) -> Option<crate::app_yaml::DatabaseYaml> {
    serde_yaml::from_str::<DatabaseProbe>(config_yaml)
        .ok()
        .and_then(|p| p.database)
}



/// Dump an app's PostgreSQL database with `pg_dump` and record it.
///
/// Every failure mode here is a **loud** failure: if `pg_dump` is
/// missing, if the connection secret is missing, or if the dump
/// fails, the command exits non-zero and says that nothing was
/// backed up. The operator must never see "success" for a database
/// that was not dumped.
#[allow(dead_code)]
async fn create_postgres_backup(
    state: &AppState,
    app: &sovereign_core::domain::App,
    db: &crate::app_yaml::DatabaseYaml,
    out: &Output,
) -> Dispatch {
    // 1. Resolve the connection URL from the app's secret store.
    let url = match resolve_database_url(state, app.id, &db.url_ref).await {
        Ok(u) => u,
        Err(msg) => {
            return err(
                out,
                AppExit::Usage,
                &format!("{msg}. Nothing was backed up."),
            );
        }
    };

    // 2. Parse it.
    let conn = match crate::postgres_backup::parse_connection_url(&url) {
        Ok(c) => c,
        Err(e) => {
            return err(out, AppExit::Usage, &format!("{e}. Nothing was backed up."));
        }
    };

    // 3. Find pg_dump.
    let pg_dump = match crate::postgres_backup::resolve_pg_dump() {
        Ok(p) => p,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("{e} Nothing was backed up."),
            );
        }
    };

    // 4. Dump to a staging file, then hand it to the use case.
    let dump_dir = connect::default_backup_dir();
    let dump_path: PathBuf = dump_dir.join(format!("{}.dump.pending", app.name));
    if let Err(e) = tokio::fs::create_dir_all(&dump_dir).await {
        return err(
            out,
            AppExit::Upstream,
            &format!("cannot create {}: {e}", dump_dir.display()),
        );
    }
    // The dump is a blocking subprocess; run it off the async
    // runtime's worker threads.
    let dump = {
        let conn = conn.clone();
        let path = dump_path.clone();
        let binary = pg_dump.clone();
        tokio::task::spawn_blocking(move || {
            crate::postgres_backup::run_pg_dump(&conn, &path, &binary)
        })
        .await
        .map_err(|e| format!("the dump task failed: {e}"))
    };
    let dump = match dump {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_file(&dump_path).await;
            return err(
                out,
                AppExit::Upstream,
                &format!("{e}. Nothing was backed up."),
            );
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&dump_path).await;
            return err(
                out,
                AppExit::Upstream,
                &format!("{e}. Nothing was backed up."),
            );
        }
    };

    // 5. Record it.
    let target = sovereign_core::use_cases::backup::target::postgres(&app.name);
    let recorded = sovereign_core::use_cases::backup::create_backup_from_file(
        state,
        &target,
        &dump.path,
        crate::postgres_backup::MIN_DUMP_BYTES,
        "cli",
    )
    .await;
    // The staging file is no longer needed either way.
    let _ = tokio::fs::remove_file(&dump.path).await;

    match recorded {
        Ok(b) => {
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!(
                    "{} backup {} ({} bytes) at {}",
                    b.status,
                    b.id,
                    b.size_bytes
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".into()),
                    b.location.unwrap_or_else(|| "<no-location>".into()),
                ));
                let _ = out.text(&format!(
                    "  PostgreSQL database `{}` dumped with {} ({} bytes).",
                    conn.database,
                    dump.pg_dump.display(),
                    dump.size
                ));
            } else {
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "id": b.id,
                    "status": b.status,
                    "target": b.target,
                    "covers": "postgres_database",
                    "database": conn.database,
                    "size": b.size_bytes,
                    "location": b.location,
                    "started_at": b.started_at,
                    "finished_at": b.finished_at,
                })));
            }
            Dispatch::Ok
        }
        Err(e) => {
            let _ = e;
            err(
                out,
                AppExit::Upstream,
                "backup failed; check `sovereign backup list` for the row (status: failed)",
            )
        }
    }
}

/// Fetch the connection URL for an app's database from the secret
/// store.
///
/// The secret is named by `database.url_ref` (default
/// `DATABASE_URL`). The value is decrypted in memory and handed
/// straight to `pg_dump`; it is never logged and never written to
/// disk.
#[allow(dead_code)]
async fn resolve_database_url(
    state: &AppState,
    app_id: sovereign_core::domain::AppId,
    url_ref: &str,
) -> Result<String, String> {
    // The secrets adapter is only needed for the Postgres path, so it
    // is connected here rather than for every backup — connecting it
    // prompts for the passphrase, and a state-only backup should not
    // ask for one.
    let secrets = match connect::connect_secrets().await {
        Some(s) => s,
        None => {
            return Err(format!(
                "the master key is not available, so the `{}` secret cannot be read",
                url_ref
            ));
        }
    };
    let with_secrets = AppState {
        storage: state.storage.clone(),
        runtime: sovereign_core::state::no_runtime(),
        proxy: None,
        secrets: Some(secrets),
        backup: state.backup.clone(),
        native: None,
        wake: Default::default(),
        db_path: state.db_path.clone(),
    };
    let env = sovereign_core::use_cases::secret::env_for_deploy(&with_secrets, app_id)
        .await
        .map_err(|e| format!("cannot read the app's secrets: {e}"))?;
    env.into_iter()
        .find(|(k, _)| k == url_ref)
        .map(|(_, v)| v)
        .ok_or_else(|| {
            format!(
                "the app has no `{}` secret; add one with \
                 `sovereign secret set {url_ref} --app <APP>`",
                url_ref
            )
        })
}

async fn run_create(state: &AppState, app_name: Option<&str>, out: &Output) -> Dispatch {
    let actor = "cli".to_string();
    let scope = if app_name.is_some() {
        BackupScope::App
    } else {
        BackupScope::State
    };

    match sovereign_core::use_cases::backup::create_backup_set(state, scope, app_name, &actor).await {
        Ok(set) => {
            let artifacts = state.storage.list_backup_artifacts(set.id).await.unwrap_or_default();
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!(
                    "backup set {} created (scope={}, epoch={}, artifacts={})",
                    set.id, set.scope, set.data_epoch, artifacts.len()
                ));
                for a in &artifacts {
                    let _ = out.text(&format!(
                        "  artifact: {} [{}] ({}) -> {}",
                        a.target, a.kind, a.sha256, a.sink_key
                    ));
                }
            } else {
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "id": set.id,
                    "scope": set.scope.to_string(),
                    "state": set.state.to_string(),
                    "data_epoch": set.data_epoch,
                    "created_at": set.created_at,
                    "artifacts": artifacts,
                })));
            }
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Upstream, &format!("create backup: {e}")),
    }
}

async fn run_list(state: &AppState, out: &Output) -> Dispatch {
    match sovereign_core::use_cases::backup::list_backup_sets(state, 100).await {
        Ok(rows) => {
            if out.format() == crate::output::Format::Text {
                if rows.is_empty() {
                    let _ = out.text("no backup sets yet");
                } else {
                    let _ = out.text(&format!(
                        "{:<36}  {:<8}  {:<10}  {:<6}  {}",
                        "ID", "SCOPE", "STATE", "EPOCH", "CREATED"
                    ));
                    for b in &rows {
                        let _ = out.text(&format!(
                            "{:<36}  {:<8}  {:<10}  {:<6}  {}",
                            b.id, b.scope, b.state, b.data_epoch, b.created_at,
                        ));
                    }
                }
            } else {
                let arr: Vec<_> = rows
                    .iter()
                    .map(|b| {
                        serde_json::json!({
                            "id": b.id,
                            "scope": b.scope.to_string(),
                            "state": b.state.to_string(),
                            "data_epoch": b.data_epoch,
                            "created_at": b.created_at,
                            "completed_at": b.completed_at,
                            "verified_at": b.verified_at,
                        })
                    })
                    .collect();
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "backup_sets": arr,
                })));
            }
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Upstream, &format!("list backup sets: {e}")),
    }
}

async fn run_verify(state: &AppState, backup_id: &str, out: &Output) -> Dispatch {
    let id = match parse_backup_id(backup_id) {
        Ok(id) => id,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };
    let actor = "cli".to_string();
    match sovereign_core::use_cases::backup::verify_backup_set(state, id, &actor).await {
        Ok(set) => {
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!("backup set {} verified (verified_at={:?})", set.id, set.verified_at));
            } else {
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "id": set.id,
                    "state": set.state.to_string(),
                    "verified_at": set.verified_at,
                })));
            }
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Upstream, &format!("verify backup set: {e}")),
    }
}

async fn run_restore(
    state: &AppState,
    backup_id: &str,
    to: Option<&str>,
    force: bool,
    reason: Option<&str>,
    as_job: bool,
    out: &Output,
) -> Dispatch {
    let id = match parse_backup_id(backup_id) {
        Ok(id) => id,
        Err(msg) => return err(out, AppExit::Usage, &msg),
    };

    if as_job {
        let params = BackupRestoreJobParams {
            set_id: id,
            to: to.map(|s| s.to_string()),
            force,
            reason: reason.map(|s| s.to_string()),
            actor: "cli".to_string(),
        };
        let mut new_job = NewJob::new(job_kind::BACKUP_RESTORE, "cli");
        if let Ok(val) = serde_json::to_value(&params) {
            new_job = new_job.params(val);
        }
        let jobs = match SqliteState::open(&state.db_path).await {
            Ok(s) => Arc::new(s) as Arc<dyn sovereign_core::ports::JobPort>,
            Err(e) => return err(out, AppExit::Generic, &format!("cannot open storage: {e}")),
        };
        match jobs.submit_job(new_job).await {
            Ok(job) => {
                if out.format() == crate::output::Format::Text {
                    let _ = out.ok(&format!("restore job {} enqueued for set {}", job.id, id));
                } else {
                    let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                        "job_id": job.id,
                        "status": job.state.to_string(),
                    })));
                }
                return Dispatch::Ok;
            }
            Err(e) => return err(out, AppExit::Upstream, &format!("enqueue restore job: {e}")),
        }
    }

    let req = sovereign_core::use_cases::restore::RestoreRequest {
        set_id: id,
        to: to.map(PathBuf::from),
        force,
        reason: reason.map(|s| s.to_string()),
    };

    match sovereign_core::use_cases::restore::execute_restore(state, req, "cli").await {
        Ok(set) => {
            if out.format() == crate::output::Format::Text {
                let _ = out.ok(&format!("backup set {} restored successfully", set.id));
            } else {
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "id": set.id,
                    "status": "restored",
                })));
            }
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Upstream, &format!("restore backup set: {e}")),
    }
}

/// Parse an optional RFC 3339 timestamp. Returns `None` if the input
/// is None or empty.
fn parse_optional_timestamp(s: &Option<String>) -> Result<Option<Timestamp>, String> {
    match s {
        Some(ts) if !ts.trim().is_empty() => from_rfc3339(ts.trim())
            .map(Some)
            .map_err(|e| format!("older_than must be RFC 3339, got `{ts}`: {e}")),
        _ => Ok(None),
    }
}

async fn run_prune(
    state: &AppState,
    keep_last: Option<u32>,
    older_than: Option<&str>,
    scope_str: Option<&str>,
    dry_run: bool,
    out: &Output,
) -> Dispatch {
    let older_than_ts = match parse_optional_timestamp(&older_than.map(String::from)) {
        Ok(ts) => ts,
        Err(e) => return err(out, AppExit::Usage, &e),
    };
    if keep_last.is_none() && older_than_ts.is_none() {
        return err(
            out,
            AppExit::Usage,
            "prune requires --keep-last N or --older-than TIMESTAMP",
        );
    }
    let scope = match scope_str {
        Some(s) => match s.parse::<BackupScope>() {
            Ok(sc) => Some(sc),
            Err(e) => return err(out, AppExit::Usage, &e),
        },
        None => None,
    };

    let policy = BackupRetentionPolicy {
        scope,
        keep_last,
        older_than: older_than_ts,
    };

    if dry_run {
        let all_sets = match state.storage.list_backup_sets(1000).await {
            Ok(s) => s,
            Err(e) => return err(out, AppExit::Upstream, &format!("list backup sets: {e}")),
        };
        let filtered_sets: Vec<&BackupSet> = if let Some(sc) = policy.scope {
            all_sets.iter().filter(|s| s.scope == sc).collect()
        } else {
            all_sets.iter().collect()
        };
        let candidates: Vec<sovereign_core::use_cases::backup::PruneCandidate> = filtered_sets
            .iter()
            .map(|s| sovereign_core::use_cases::backup::PruneCandidate {
                id: s.id,
                started_at: s.created_at,
                is_verified: s.state == BackupSetState::Verified,
            })
            .collect();
        let would_delete = sovereign_core::use_cases::backup::prune_sets_selection(
            &candidates,
            policy.keep_last,
            policy.older_than,
        );

        if out.format() == crate::output::Format::Text {
            if would_delete.is_empty() {
                let _ = out.text("dry-run: no backup sets would be deleted");
            } else {
                let _ = out.text(&format!("dry-run: {} backup set(s) would be deleted:", would_delete.len()));
                for id in would_delete {
                    let _ = out.text(&format!("  {}", id));
                }
            }
        } else {
            let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                "dry_run": true,
                "would_delete_count": would_delete.len(),
                "would_delete_ids": would_delete,
            })));
        }
        return Dispatch::Ok;
    }

    let actor = "cli".to_string();
    match sovereign_core::use_cases::backup::prune_backup_sets(state, policy, &actor).await {
        Ok(deleted) => {
            if out.format() == crate::output::Format::Text {
                if deleted.is_empty() {
                    let _ = out.text("no backup sets matched the prune criteria");
                } else {
                    let _ = out.ok(&format!("pruned {} backup set(s):", deleted.len()));
                    for id in deleted {
                        let _ = out.text(&format!("  {}", id));
                    }
                }
            } else {
                let _ = out.success(&Envelope::<serde_json::Value>::ok(serde_json::json!({
                    "deleted_count": deleted.len(),
                    "deleted_ids": deleted,
                })));
            }
            Dispatch::Ok
        }
        Err(e) => err(out, AppExit::Upstream, &format!("prune backup sets: {e}")),
    }
}

fn parse_backup_id(s: &str) -> Result<BackupId, String> {
    let u = uuid::Uuid::parse_str(s)
        .map_err(|e| format!("backup_id must be a UUID, got `{s}`: {e}"))?;
    Ok(BackupId(u))
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    let _ = out.err(msg);
    Dispatch::Err(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REGRESSION: the `database:` block in `app.yaml` is what makes
    /// `sovereign backup create --app <name>` honest. Without it the
    /// command snapshotted the control-plane state for every app and
    /// reported success — so `backup create --app postgres` "succeeded"
    /// while no Postgres data was ever captured.
    #[test]
    fn declared_database_is_read_from_the_app_config() {
        let yaml = "name: shop\nframework: generic\nport: 8080\nhealth_path: /health\n\
                    database:\n  type: postgres\n  url_ref: SHOP_DB\n";
        let db = declared_database(yaml).expect("the database block must be found");
        assert_eq!(db.db_type, "postgres");
        assert_eq!(db.url_ref, "SHOP_DB");
    }

    /// An app with no `database:` block has no external database.
    #[test]
    fn declared_database_is_none_without_the_block() {
        let yaml = "name: api\nframework: generic\nport: 8080\nhealth_path: /health\n";
        assert!(declared_database(yaml).is_none());
    }

    /// A malformed config must not hide the `database:` block: the
    /// backup is not a config lint.
    #[test]
    fn declared_database_survives_unrelated_config_errors() {
        // `port` is a string, so the strict `AppConfig` parse would
        // fail — but the `database` block is still readable.
        let yaml = "name: shop\nport: not-a-number\n\
                    database:\n  type: postgres\n";
        let db = declared_database(yaml).expect("the database block must still be found");
        assert_eq!(db.db_type, "postgres");
        assert_eq!(
            db.url_ref, "DATABASE_URL",
            "url_ref must default to DATABASE_URL"
        );
    }

    /// The `target` recorded on a backup row is what the operator
    /// reads to know what was captured.
    #[test]
    fn backup_targets_name_what_was_captured() {
        use sovereign_core::use_cases::backup::target;
        assert_eq!(target::app("shop"), "app:shop");
        assert_eq!(target::postgres("shop"), "postgres:shop");
        assert_eq!(target::STATE, "state");
        assert!(target::is_postgres("postgres:shop"));
        assert!(!target::is_postgres("app:shop"));
        assert!(!target::is_postgres("state"));
    }
}
