//! Operator commands for SQLite size inspection and offline compaction.
//!
//! Compaction is deliberately conservative: the daemon must not answer on
//! its configured TCP listener, no live jobs may exist, source and candidate
//! integrity/row counts must match, and the replacement is retained behind a
//! same-filesystem hard-link rollback point until the published file is
//! reopened and verified.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sovereign_core::domain::JobState;
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_storage_sqlite::SqliteState;

use crate::cli::DbCmd;
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

const JOB_SCAN_LIMIT: i64 = 100_000;

pub async fn run(cmd: &DbCmd, dry_run: bool, out: &Output) -> Dispatch {
    match cmd {
        DbCmd::Size { json } => size(*json, out).await,
        DbCmd::Compact { yes } => {
            if !yes {
                return fail(out, AppExit::Usage, "db compact is destructive and requires --yes");
            }
            if dry_run {
                let _ = out.ok("would compact the SQLite database (dry run: no files changed)");
                return Dispatch::Ok;
            }
            compact(out).await
        }
    }
}

async fn size(force_json: bool, out: &Output) -> Dispatch {
    let path = crate::connect::default_db_path();
    let state = match SqliteState::open_existing(&path).await {
        Ok(state) => state,
        Err(error) => return fail(out, AppExit::Upstream, &format!("cannot open existing database {}: {error}", path.display())),
    };
    let report = match state.db_size(&path).await {
        Ok(report) => report,
        Err(error) => return fail(out, AppExit::Upstream, &error.to_string()),
    };
    if force_json || out.format() != crate::output::Format::Text {
        let envelope = Envelope::ok(serde_json::json!({
            "database": path,
            "main_file_bytes": report.main_file_bytes,
            "wal_file_bytes": report.wal_file_bytes,
            "page_size": report.page_size,
            "page_count": report.page_count,
            "freelist_count": report.freelist_count,
            "database_pages_bytes": report.database_pages_bytes,
            "freelist_bytes": report.freelist_bytes,
            "cache_size_pragma": report.cache_size_pragma,
            "temp_store": report.temp_store,
            "wal_autocheckpoint_pages": report.wal_autocheckpoint_pages,
            "journal_mode": report.journal_mode,
            "top_tables": report.top_tables,
        }));
        if let Err(error) = out.success(&envelope) {
            return fail(out, AppExit::Generic, &format!("write output: {error}"));
        }
    } else {
        let _ = out.text(&format!("Database: {}", path.display()));
        let _ = out.text(&format!("Main file: {} bytes", report.main_file_bytes));
        let _ = out.text(&format!("WAL file: {} bytes", report.wal_file_bytes));
        let _ = out.text(&format!("Pages: {} × {} bytes = {} bytes", report.page_count, report.page_size, report.database_pages_bytes));
        let _ = out.text(&format!("Freelist: {} pages = {} bytes", report.freelist_count, report.freelist_bytes));
        let _ = out.text(&format!("SQLite: journal={}, cache_size_pragma={} (negative values are KiB), temp_store={}, wal_autocheckpoint={} pages", report.journal_mode, report.cache_size_pragma, report.temp_store, report.wal_autocheckpoint_pages));
        if !report.top_tables.is_empty() {
            let _ = out.text("Largest tables by row count:");
            for table in report.top_tables {
                let _ = out.text(&format!("  {:<32} {} rows", table.table, table.rows));
            }
        }
    }
    state.pool().close().await;
    Dispatch::Ok
}

async fn compact(out: &Output) -> Dispatch {
    let path = crate::connect::default_db_path();
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata,
        Ok(_) => return fail(out, AppExit::Usage, "refusing to compact a database path that is not a regular file"),
        Err(error) => return fail(out, AppExit::Upstream, &format!("stat database {}: {error}", path.display())),
    };
    let _ = metadata;

    match crate::commands_dr::daemon_probe(None) {
        Ok(true) => return fail(out, AppExit::Generic, "refusing db compact: the Sovereign daemon is reachable; stop it first"),
        Ok(false) => {}
        Err(error) => return fail(out, AppExit::Upstream, &format!("cannot establish daemon quiescence: {error}")),
    }

    let state = match SqliteState::open_existing(&path).await {
        Ok(state) => state,
        Err(error) => return fail(out, AppExit::Upstream, &format!("open database: {error}")),
    };
    let jobs = Arc::new(state.clone()) as Arc<dyn JobPort>;
    let jobs_scan = match jobs.list_jobs(None, None, JOB_SCAN_LIMIT + 1).await {
        Ok(rows) if rows.len() as i64 <= JOB_SCAN_LIMIT => rows,
        Ok(_) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, "refusing db compact: job scan exceeded the 100000-row safety limit");
        }
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &format!("cannot inspect live jobs: {error}"));
        }
    };
    let live_jobs: Vec<String> = jobs_scan.iter()
        .filter(|job| matches!(job.state, JobState::Queued | JobState::Running | JobState::AwaitingApproval | JobState::Inspecting | JobState::Ambiguous))
        .map(|job| format!("{} ({})", job.id, job.state.as_str()))
        .collect();
    if !live_jobs.is_empty() {
        state.optimize_and_close().await;
        return fail(out, AppExit::Generic, &format!("refusing db compact: live jobs are present: {}", live_jobs.join(", ")));
    }

    // Recheck the daemon after opening and inspecting the database. This
    // narrows, but cannot mathematically eliminate, the start-up race; the
    // operator must keep the service stopped for the whole operation.
    match crate::commands_dr::daemon_probe(None) {
        Ok(true) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Generic, "refusing db compact: the daemon became reachable during quiescence checks");
        }
        Ok(false) => {}
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &format!("cannot recheck daemon liveness: {error}"));
        }
    }

    let before = match state.db_size(&path).await {
        Ok(value) => value,
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &error.to_string());
        }
    };
    if before.freelist_count == 0 {
        state.optimize_and_close().await;
        let _ = out.ok("database is already compact; freelist is empty");
        return Dispatch::Ok;
    }
    let before_rows = match state.table_row_counts().await {
        Ok(rows) => rows,
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &format!("read table counts: {error}"));
        }
    };
    let source_integrity = match state.integrity_check().await {
        Ok(value) => value,
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &format!("source integrity check: {error}"));
        }
    };
    if source_integrity != "ok" {
        state.optimize_and_close().await;
        return fail(out, AppExit::Upstream, &format!("refusing to compact an unhealthy source database: {source_integrity}"));
    }
    let source_fk = match state.foreign_key_violation_count().await {
        Ok(value) => value,
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &format!("source foreign-key check: {error}"));
        }
    };
    if source_fk != 0 {
        state.optimize_and_close().await;
        return fail(out, AppExit::Upstream, &format!("refusing to compact: source has {source_fk} foreign-key violation(s)"));
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|v| v.to_str()).unwrap_or("sovereign.db");
    let nonce = uuid::Uuid::new_v4();
    let staged = parent.join(format!(".{file_name}.compact-{nonce}.db"));
    let rollback = parent.join(format!(".{file_name}.precompact-{nonce}.bak"));
    if staged.exists() || rollback.exists() {
        state.optimize_and_close().await;
        return fail(out, AppExit::Generic, "generated compaction staging path unexpectedly exists");
    }
    if let Err(error) = state.vacuum_into(&staged).await {
        state.optimize_and_close().await;
        return fail(out, AppExit::Upstream, &format!("VACUUM INTO failed: {error}"));
    }
    state.optimize_and_close().await;
    remove_sqlite_sidecars(&path);

    let candidate = match SqliteState::open_existing(&staged).await {
        Ok(candidate) => candidate,
        Err(error) => {
            remove_sqlite_files(&staged);
            return fail(out, AppExit::Upstream, &format!("cannot reopen compacted candidate: {error}"));
        }
    };
    let candidate_integrity = candidate.integrity_check().await;
    let candidate_fk = candidate.foreign_key_violation_count().await;
    let candidate_rows = candidate.table_row_counts().await;
    let candidate_wal = candidate.ensure_wal_mode().await;
    let candidate_ok = matches!((&candidate_integrity, &candidate_fk, &candidate_rows, &candidate_wal),
        (Ok(integrity), Ok(0), Ok(rows), Ok(())) if integrity == "ok" && *rows == before_rows);
    candidate.optimize_and_close().await;
    if !candidate_ok {
        remove_sqlite_files(&staged);
        let detail = format!("integrity={candidate_integrity:?}; foreign_keys={candidate_fk:?}; row_counts_match={}; wal={candidate_wal:?}", candidate_rows.as_ref().map(|rows| rows == &before_rows).unwrap_or(false));
        return fail(out, AppExit::Upstream, &format!("compacted candidate failed verification: {detail}"));
    }
    if let Err(error) = set_private_file(&staged) {
        remove_sqlite_files(&staged);
        return fail(out, AppExit::Upstream, &format!("secure candidate permissions: {error}"));
    }
    if let Err(error) = sync_file(&staged) {
        remove_sqlite_files(&staged);
        return fail(out, AppExit::Upstream, &format!("sync compacted candidate: {error}"));
    }

    // Keep the old inode via a hard link until the new path has been reopened
    // successfully. Hard-link failure is a hard stop: never publish without a
    // rollback point.
    if let Err(error) = std::fs::hard_link(&path, &rollback) {
        remove_sqlite_files(&staged);
        return fail(out, AppExit::Upstream, &format!("create same-filesystem rollback link: {error}"));
    }
    if let Err(error) = std::fs::rename(&staged, &path) {
        let _ = std::fs::remove_file(&rollback);
        remove_sqlite_files(&staged);
        return fail(out, AppExit::Upstream, &format!("atomic database replacement failed: {error}"));
    }
    if let Err(error) = sync_directory(parent) {
        let restore = std::fs::rename(&rollback, &path);
        let _ = sync_directory(parent);
        return fail(out, AppExit::Upstream, &format!("sync database directory failed: {error}; rollback={restore:?}"));
    }

    let published = match SqliteState::open_existing(&path).await {
        Ok(published) => published,
        Err(error) => {
            let restore = std::fs::rename(&rollback, &path);
            let _ = sync_directory(parent);
            return fail(out, AppExit::Upstream, &format!("published database did not reopen; restored old database={restore:?}; original error={error}"));
        }
    };
    let published_integrity = published.integrity_check().await;
    let published_rows = published.table_row_counts().await;
    let published_fk = published.foreign_key_violation_count().await;
    let published_size = published.db_size(&path).await;
    published.optimize_and_close().await;
    let published_ok = matches!((&published_integrity, &published_rows, &published_fk),
        (Ok(integrity), Ok(rows), Ok(0)) if integrity == "ok" && *rows == before_rows);
    if !published_ok {
        let restore = std::fs::rename(&rollback, &path);
        let _ = sync_directory(parent);
        return fail(out, AppExit::Upstream, &format!("post-publish verification failed; restored old database={restore:?}; integrity={published_integrity:?}; row_counts_match={}; foreign_keys={published_fk:?}", published_rows.as_ref().map(|rows| rows == &before_rows).unwrap_or(false)));
    }
    if let Err(error) = std::fs::remove_file(&rollback) {
        tracing::warn!(path = %rollback.display(), %error, "compaction succeeded but rollback link could not be removed");
    }
    let _ = sync_directory(parent);
    let after_bytes = published_size.map(|v| v.main_file_bytes).unwrap_or_else(|_| std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));
    let _ = out.success(&Envelope::ok(serde_json::json!({
        "database": path,
        "before_bytes": before.main_file_bytes,
        "after_bytes": after_bytes,
        "bytes_reclaimed": before.main_file_bytes.saturating_sub(after_bytes),
        "before_freelist_pages": before.freelist_count,
        "row_counts_preserved": true,
        "integrity_check": "ok",
        "foreign_key_violations": 0,
    })));
    Dispatch::Ok
}

fn remove_sqlite_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", path.display(), suffix));
        if let Err(error) = std::fs::remove_file(&sidecar) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %sidecar.display(), %error, "could not remove closed SQLite sidecar");
            }
        }
    }
}

fn remove_sqlite_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    remove_sqlite_sidecars(path);
}

fn set_private_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn sync_file(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn fail(out: &Output, exit: AppExit, message: &str) -> Dispatch {
    let _ = out.err(message);
    Dispatch::Err(exit)
}
