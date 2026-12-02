//! Read-only access to the append-only audit ledger.
//!
//! Export uses an immutable row-id cursor and captures an upper ID before
//! paging, so concurrent appends cannot make the export unbounded or skip
//! same-second records. Files are staged with mode 0600 and published with a
//! no-overwrite hard link only after the complete JSONL stream is fsynced.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sovereign_core::domain::{from_rfc3339, AuditEvent, AuditKind, AuditQuery, Timestamp};
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;

use crate::cli::AuditCmd;
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

const EXPORT_PAGE_SIZE: u32 = 1000;

pub async fn run(cmd: &AuditCmd, out: &Output) -> Dispatch {
    match cmd {
        AuditCmd::List { actor, kind, target, since, until, limit, json } => {
            list(actor.as_deref(), kind.as_deref(), target.as_deref(), since.as_deref(), until.as_deref(), *limit, *json, out).await
        }
        AuditCmd::Export { since, until, out: output } => {
            export(since.as_deref(), until.as_deref(), output, out).await
        }
    }
}

async fn open_storage(out: &Output) -> Result<SqliteState, Dispatch> {
    let path = crate::connect::default_db_path();
    SqliteState::open_existing(&path).await.map_err(|error| {
        fail(out, AppExit::Upstream, &format!("cannot open audit database {}: {error}", path.display()))
    })
}

async fn list(
    actor: Option<&str>,
    kind_raw: Option<&str>,
    target: Option<&str>,
    since_raw: Option<&str>,
    until_raw: Option<&str>,
    limit: u32,
    force_json: bool,
    out: &Output,
) -> Dispatch {
    if !(1..=1000).contains(&limit) {
        return fail(out, AppExit::Usage, "audit list --limit must be between 1 and 1000");
    }
    let kind = match kind_raw.map(parse_kind).transpose() {
        Ok(kind) => kind,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    let since = match parse_time(since_raw, "--since") {
        Ok(value) => value,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    let until = match parse_time(until_raw, "--until") {
        Ok(value) => value,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    if matches!((since, until), (Some(start), Some(end)) if start >= end) {
        return fail(out, AppExit::Usage, "--since must be earlier than --until");
    }

    let state = match open_storage(out).await {
        Ok(state) => state,
        Err(dispatch) => return dispatch,
    };
    let query = AuditQuery {
        since,
        until,
        actor: actor.map(str::to_owned),
        kind,
        target: target.map(str::to_owned),
        limit,
    };
    let events = match state.query_audit(query).await {
        Ok(rows) => rows,
        Err(error) => {
            state.optimize_and_close().await;
            return fail(out, AppExit::Upstream, &format!("query audit ledger: {error}"));
        }
    };
    state.pool().close().await;
    if force_json || out.format() != crate::output::Format::Text {
        let envelope = Envelope::ok(serde_json::json!({ "events": events, "count": events.len() }));
        if let Err(error) = out.success(&envelope) {
            return fail(out, AppExit::Generic, &format!("write output: {error}"));
        }
    } else if events.is_empty() {
        let _ = out.ok("no audit events matched the filters");
    } else {
        for event in &events {
            let id = event.id.map(|id| id.to_string()).unwrap_or_else(|| "-".into());
            let target = event.target.as_deref().unwrap_or("-");
            let _ = out.text(&format!("{}  {}  {:<8}  {:<24}  {}", id, event.ts, event.kind, event.actor, target));
            let _ = out.text(&format!("    {}", event.payload));
        }
        let _ = out.text(&format!("{} event(s)", events.len()));
    }
    Dispatch::Ok
}

async fn export(since_raw: Option<&str>, until_raw: Option<&str>, output: &str, out: &Output) -> Dispatch {
    let since = match parse_time(since_raw, "--since") {
        Ok(value) => value,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    let until = match parse_time(until_raw, "--until") {
        Ok(value) => value,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    if matches!((since, until), (Some(start), Some(end)) if start >= end) {
        return fail(out, AppExit::Usage, "--since must be earlier than --until");
    }
    let state = match open_storage(out).await {
        Ok(state) => state,
        Err(dispatch) => return dispatch,
    };
    let query = AuditQuery { since, until, limit: EXPORT_PAGE_SIZE, ..AuditQuery::default() };
    let count = if output == "-" {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        let result = export_to_writer(&state, query, &mut writer).await;
        let flush_result = writer.flush();
        state.pool().close().await;
        match (result, flush_result) {
            (Ok(_count), Ok(())) => Dispatch::Ok,
            (Err(error), _) => fail(out, AppExit::Upstream, &error),
            (_, Err(error)) => fail(out, AppExit::Upstream, &format!("flush JSONL stdout: {error}")),
        }
    } else {
        let target = PathBuf::from(output);
        match export_to_file(&state, query, &target).await {
            Ok(count) => {
                state.pool().close().await;
                let _ = out.ok(&format!("exported {count} audit event(s) to {}", target.display()));
                Dispatch::Ok
            }
            Err(error) => {
                state.pool().close().await;
                fail(out, AppExit::Upstream, &error)
            }
        }
    };
    count
}

async fn export_to_file(state: &SqliteState, query: AuditQuery, target: &Path) -> Result<u64, String> {
    if target.exists() {
        return Err(format!("refusing to overwrite existing audit export {}", target.display()));
    }
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("create export directory {}: {e}", parent.display()))?;
    let stem = target.file_name().and_then(|v| v.to_str()).unwrap_or("audit.jsonl");
    let staging = parent.join(format!(".{stem}.stage-{}.jsonl", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&staging).map_err(|e| format!("create private staging export {}: {e}", staging.display()))?;
    let count = match export_to_writer(state, query, &mut file).await {
        Ok(count) => count,
        Err(error) => {
            drop(file);
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
    };
    if let Err(error) = file.flush() {
        drop(file);
        let _ = std::fs::remove_file(&staging);
        return Err(format!("flush staged audit export: {error}"));
    }
    if let Err(error) = file.sync_all() {
        drop(file);
        let _ = std::fs::remove_file(&staging);
        return Err(format!("fsync staged audit export: {error}"));
    }
    drop(file);
    if let Err(error) = std::fs::hard_link(&staging, target) {
        let _ = std::fs::remove_file(&staging);
        return Err(format!("publish audit export without overwriting {}: {error}", target.display()));
    }
    std::fs::remove_file(&staging).map_err(|e| format!("remove export staging file: {e}"))?;
    sync_parent(parent).map_err(|e| format!("fsync audit export directory: {e}"))?;
    Ok(count)
}

async fn export_to_writer<W: Write>(state: &SqliteState, mut query: AuditQuery, writer: &mut W) -> Result<u64, String> {
    query.limit = 1;
    let head = state.query_audit(query.clone()).await.map_err(|e| format!("read audit export upper bound: {e}"))?;
    let Some(through_id) = head.first().and_then(|event| event.id) else { return Ok(0) };
    query.limit = EXPORT_PAGE_SIZE;
    let mut after_id = 0_i64;
    let mut total = 0_u64;
    loop {
        let rows = state.query_audit_page(query.clone(), after_id, through_id).await
            .map_err(|e| format!("read audit export page after id {after_id}: {e}"))?;
        if rows.is_empty() { break; }
        for event in &rows {
            let id = event.id.ok_or_else(|| "audit storage returned an event without an immutable row id".to_string())?;
            serde_json::to_writer(&mut *writer, event).map_err(|e| format!("serialize audit event {id}: {e}"))?;
            writer.write_all(b"\n").map_err(|e| format!("write audit event {id}: {e}"))?;
            after_id = id;
            total = total.checked_add(1).ok_or_else(|| "audit export count overflow".to_string())?;
        }
        if rows.len() < EXPORT_PAGE_SIZE as usize { break; }
    }
    Ok(total)
}

fn parse_kind(raw: &str) -> Result<AuditKind, String> {
    match raw.to_ascii_lowercase().as_str() {
        "app" => Ok(AuditKind::AppLifecycle),
        "deploy" => Ok(AuditKind::Deploy),
        "rollback" => Ok(AuditKind::Rollback),
        "secret" => Ok(AuditKind::SecretChange),
        "backup" => Ok(AuditKind::Backup),
        "domain" => Ok(AuditKind::Domain),
        "server" => Ok(AuditKind::Server),
        "user" => Ok(AuditKind::User),
        "system" => Ok(AuditKind::System),
        "webhook" => Ok(AuditKind::Webhook),
        "job" => Ok(AuditKind::Job),
        "exec" => Ok(AuditKind::Exec),
        _ => Err(format!("unknown audit kind `{raw}`; expected app, deploy, rollback, secret, backup, domain, server, user, system, webhook, job, or exec")),
    }
}

fn parse_time(raw: Option<&str>, flag: &str) -> Result<Option<Timestamp>, String> {
    raw.map(|value| from_rfc3339(value).map_err(|e| format!("invalid {flag} value `{value}`: {e}"))).transpose()
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    { std::fs::File::open(path)?.sync_all() }
    #[cfg(not(unix))]
    { let _ = path; Ok(()) }
}

fn fail(out: &Output, exit: AppExit, message: &str) -> Dispatch {
    let _ = out.err(message);
    Dispatch::Err(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{AuditKind, Timestamp};

    #[tokio::test]
    async fn jsonl_export_streams_multiple_pages_in_id_order_without_mutation() {
        const ROWS: usize = 2_053;
        const TS: i64 = 1_730_000_000;
        let database_name = format!("p20-audit-export-{}", uuid::Uuid::new_v4());
        let state = SqliteState::open_in_memory_named(&database_name)
            .await
            .expect("open in-memory audit database");
        let actor = "system:p20-audit-export-test";

        // All records intentionally share one timestamp. Export must advance
        // by immutable row ID, not timestamp, or it will skip/duplicate rows.
        for ordinal in 0..ROWS {
            let kind = if ordinal % 2 == 0 { AuditKind::Job } else { AuditKind::Exec };
            state
                .append_audit(AuditEvent {
                    id: None,
                    ts: Timestamp(TS),
                    actor: actor.to_string(),
                    kind,
                    target: Some(format!("audit-export:{ordinal}")),
                    payload: serde_json::json!({ "ordinal": ordinal }),
                    policy_decision: None,
                })
                .await
                .expect("append audit event");
        }

        let before = state.count_audit().await.expect("count before export");
        let query = AuditQuery {
            since: Some(Timestamp(TS)),
            until: Some(Timestamp(TS + 1)),
            actor: Some(actor.to_string()),
            limit: EXPORT_PAGE_SIZE,
            ..AuditQuery::default()
        };
        let mut output = Vec::new();
        let exported = export_to_writer(&state, query, &mut output)
            .await
            .expect("stream audit JSONL");

        let lines: Vec<_> = std::str::from_utf8(&output)
            .expect("UTF-8 JSONL")
            .lines()
            .collect();
        assert_eq!(exported, ROWS as u64);
        assert_eq!(lines.len(), ROWS, "all records across three pages are emitted");

        let mut previous_id = 0_i64;
        for (ordinal, line) in lines.iter().enumerate() {
            let event: AuditEvent = serde_json::from_str(line).expect("valid audit JSON line");
            let id = event.id.expect("persisted audit event has an ID");
            assert!(id > previous_id, "IDs must be strictly ascending");
            previous_id = id;
            assert_eq!(event.actor, actor);
            assert_eq!(event.ts, Timestamp(TS));
            assert_eq!(event.kind, if ordinal % 2 == 0 { AuditKind::Job } else { AuditKind::Exec });
            assert_eq!(event.payload["ordinal"], serde_json::json!(ordinal));
        }

        let after = state.count_audit().await.expect("count after export");
        assert_eq!(after, before, "export must never mutate the append-only ledger");
        assert_eq!(after, ROWS as i64);
        state.pool().close().await;
    }
}
