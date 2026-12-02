use std::path::PathBuf;
use std::time::Instant;

use sovereign_doctor::{CheckCategory, CheckContext, CheckStatus, Doctor, DoctorLevel, DoctorReport, FixOutcome};
use sovereign_doctor::report::ReportEntry;
use tracing::info;

use crate::cli::DoctorLevelArg as CliLevel;
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Color, Output};

/// Wire the `CheckContext` for the current invocation.
///
/// The master-key path comes from `connect::master_key_path()` — the
/// same resolver `sovereign login` writes with. It is *not* derived
/// from the data dir: the two differ whenever the operator sets
/// `SOVEREIGN_MASTER_KEY_PATH`, and on macOS/Windows they always
/// differ. Deriving it made `master_key_present` report a hard
/// `Fail` on a correctly provisioned host.
fn build_context(data_dir: PathBuf, binary_path: PathBuf) -> CheckContext {
    CheckContext {
        data_dir,
        binary_path,
        binary_version: env!("CARGO_PKG_VERSION"),
        db_filename: "sovereign.db",
        master_key_filename: "master.key",
        master_key_path: crate::connect::master_key_path(),
        docker_socket: PathBuf::from("/var/run/docker.sock"),
        caddy_admin: std::env::var("CADDY_ADMIN")
            .unwrap_or_else(|_| "http://127.0.0.1:2019".into()),
        caddy_binary: PathBuf::from(
            std::env::var("CADDY_BINARY").unwrap_or_else(|_| "caddy".into()),
        ),
        caddy_config: PathBuf::from(
            std::env::var("CADDY_CONFIG").unwrap_or_else(|_| "/etc/caddy/Caddyfile".into()),
        ),
        // The Let's Encrypt paths. They are overridable so a test (or
        // a host that keeps certbot somewhere else) can point the
        // network checks somewhere real.
        letsencrypt_live_dir: PathBuf::from(
            std::env::var("SOVEREIGN_LE_LIVE_DIR")
                .unwrap_or_else(|_| "/etc/letsencrypt/live".into()),
        ),
        letsencrypt_renewal_dir: PathBuf::from(
            std::env::var("SOVEREIGN_LE_RENEWAL_DIR")
                .unwrap_or_else(|_| "/etc/letsencrypt/renewal".into()),
        ),
        le_timer_unit: PathBuf::from(
            std::env::var("SOVEREIGN_LE_TIMER_UNIT")
                .unwrap_or_else(|_| "/etc/systemd/system/sovereign-le-renew.timer".into()),
        ),
        // The Let's Encrypt checks drive certbot and systemd, so
        // they only apply on a Linux host.
        le_enabled: sovereign_le::is_supported_host(),
        runtime: None,
    }
}

/// The on-call's first command. Runs the basic-level checks
/// synchronously, prints a human-readable summary, and exits with
/// `0` for pass, `1` (Usage) for warn, `2` (Usage) for fail.
pub async fn run(
    out: &Output,
    level: CliLevel,
    explain: bool,
    fix: bool,
    report: Option<PathBuf>,
    json: bool,
) -> Dispatch {
    let level: DoctorLevel = level.to_doctor_level();
    if !level.is_shipped_in_v0() {
        out.err(&format!(
            "doctor level '{}' is V1+; upgrade with `sovereign update`",
            level.label()
        ))
        .ok();
        return Dispatch::Err(AppExit::Usage);
    }
    let doctor = Doctor::for_level(level);
    if doctor.checks().is_empty() {
        out.err("doctor level requested has no checks registered")
            .ok();
        return Dispatch::Err(AppExit::Usage);
    }
    let data_dir = crate::commands_deploy::default_db_path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/var/lib/sovereign"));
    let binary_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("sovereign"));
    let ctx = build_context(data_dir, binary_path);

    info!(level = level.label(), "running sovereign doctor");
    let started = Instant::now();
    let mut doctor_report = doctor.run(&ctx).await;

    if fix {
        // Show what is wrong *before* fixing it, so the operator can
        // see what the fix was for.
        if !json {
            print_human(out, &doctor_report, explain);
        }
        let (fixed, failed) = apply_fixes(out, &doctor_report, &ctx).await;
        if fixed > 0 || failed > 0 {
            // Re-verify. The summary and the exit code must describe
            // the host *after* the fix — a fix that did not work is
            // not a fix, and reporting the pre-fix state would hide
            // that.
            doctor_report = doctor.run(&ctx).await;
        }
    }
    append_performance_diagnostics(&mut doctor_report).await;
    let elapsed_ms = started.elapsed().as_millis();

    if json {
        match serde_json::to_string_pretty(&doctor_report) {
            Ok(payload) => println!("{}", payload),
            Err(err) => {
                out.err(&format!("json serialise failed: {}", err)).ok();
                return Dispatch::Err(AppExit::Generic);
            }
        }
    } else if !fix {
        print_human(out, &doctor_report, explain);
    }

    if let Some(path) = report {
        match write_markdown_report(&path, &doctor_report, explain) {
            Ok(()) => {
                out.text_colored(
                    Color::Gray,
                    &format!("report written to {}", path.display()),
                )
                .ok();
            }
            Err(err) => {
                out.err(&format!(
                    "warning: could not write report to {}: {}",
                    path.display(),
                    err
                ))
                .ok();
            }
        }
    }

    let counts = doctor_report.counts();
    out.text_colored(
        Color::Gray,
        &format!(
            "{} checks: pass={} warn={} fail={} skip={} in {}ms",
            doctor_report.entries.len(),
            counts.pass,
            counts.warn,
            counts.fail,
            counts.skip,
            elapsed_ms
        ),
    )
    .ok();

    // Exit code contract (docs/phase-00-mvp.md §F9):
    //   0 = all pass, 1 = any warn, 2 = any fail.
    //
    // The doctor used to return exit 2 for *both* warn and fail, so
    // a CI gate could not tell "the host has a warning" from "the
    // host is broken" — and a genuinely healthy host that merely
    // warned would fail the build. `CheckStatus::exit_weight` already
    // encodes the 0/1/2 mapping, so the report drives the exit code
    // directly.
    match doctor_report.summary().exit_weight() {
        0 => Dispatch::Ok,
        1 => {
            out.err("doctor: warnings present").ok();
            Dispatch::Err(AppExit::Generic)
        }
        _ => {
            out.err("doctor: failures present").ok();
            Dispatch::Err(AppExit::Usage)
        }
    }
}

async fn append_performance_diagnostics(report: &mut DoctorReport) {
    let db_path = crate::connect::default_db_path();
    let rss = crate::daemon::process_rss_bytes()
        .map(|bytes| format!("{} bytes", bytes))
        .unwrap_or_else(|| "unavailable on this platform".to_string());
    match sovereign_storage_sqlite::SqliteState::open_existing(&db_path).await {
        Ok(state) => {
            let footprint = state.db_footprint(&db_path).await;
            state.pool().close().await;
            match footprint {
                Ok(value) => {
                    let ratio = if value.page_count == 0 {
                        0.0
                    } else {
                        value.freelist_count as f64 / value.page_count as f64
                    };
                    let status = if ratio > 0.25 { CheckStatus::Warn } else { CheckStatus::Pass };
                    let cache = if value.cache_size_pragma < 0 {
                        format!("{} KiB (~{} MiB)", value.cache_size_pragma.unsigned_abs(), value.cache_size_pragma.unsigned_abs() / 1024)
                    } else {
                        format!("{} pages", value.cache_size_pragma)
                    };
                    let message = format!(
                        "main={} bytes, WAL={} bytes, freelist={}/{} pages ({:.1}%), cache_size={}, temp_store={}, wal_autocheckpoint={} pages, journal={}, daemon RSS={}",
                        value.main_file_bytes, value.wal_file_bytes, value.freelist_count, value.page_count,
                        ratio * 100.0, cache, value.temp_store, value.wal_autocheckpoint_pages,
                        value.journal_mode, rss
                    );
                    let suggestion = (status == CheckStatus::Warn).then(||
                        "free pages are reused but not returned to the filesystem; stop the daemon and run `sovereign db compact --yes`".to_string()
                    );
                    report.entries.push(ReportEntry {
                        name: "database_footprint",
                        category: CheckCategory::Performance,
                        status,
                        message,
                        suggestion,
                        has_fix: false,
                        duration_ms: 0,
                    });
                }
                Err(error) => report.entries.push(ReportEntry {
                    name: "database_footprint",
                    category: CheckCategory::Performance,
                    status: CheckStatus::Warn,
                    message: format!("database footprint could not be read: {error}"),
                    suggestion: Some("run `sovereign db size --json` for detailed storage diagnostics".into()),
                    has_fix: false,
                    duration_ms: 0,
                }),
            }
        }
        Err(error) => report.entries.push(ReportEntry {
            name: "database_footprint",
            category: CheckCategory::Performance,
            status: CheckStatus::Skip,
            message: format!("database footprint unavailable: {error}"),
            suggestion: None,
            has_fix: false,
            duration_ms: 0,
        }),
    }
}

fn print_human(out: &Output, report: &DoctorReport, explain: bool) {
    for entry in &report.entries {
        let color = match entry.status {
            CheckStatus::Pass => Color::Green,
            CheckStatus::Warn => Color::Yellow,
            CheckStatus::Fail => Color::Red,
            CheckStatus::Skip => Color::Gray,
        };
        let line = format!(
            "  [{:<2}] {:<10} {:<22} {}",
            entry.status.glyph(),
            entry.category,
            entry.name,
            entry.message
        );
        out.text_colored(color, &line).ok();
        if explain {
            if let Some(s) = &entry.suggestion {
                out.text_colored(Color::Gray, &format!("        suggestion: {}", s))
                    .ok();
            }
            if entry.has_fix {
                out.text_colored(Color::Gray, "        fix: available; pass --fix to apply")
                    .ok();
            }
        }
    }
}

fn write_markdown_report(
    path: &PathBuf,
    report: &DoctorReport,
    explain: bool,
) -> std::io::Result<()> {
    let body = render_markdown(report, explain);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, body)
}

fn render_markdown(report: &DoctorReport, explain: bool) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(s, "# sovereign doctor report ({})", report.level);
    let counts = report.counts();
    let _ = writeln!(
        s,
        "\nSummary: pass={} warn={} fail={} skip={}\n",
        counts.pass, counts.warn, counts.fail, counts.skip
    );
    let _ = writeln!(s, "| status | category | check | message |");
    let _ = writeln!(s, "| ------ | -------- | ----- | ------- |");
    for entry in &report.entries {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} |",
            entry.status.glyph(),
            entry.category,
            entry.name,
            entry.message.replace('|', "\\|")
        );
    }
    if explain {
        let _ = writeln!(s, "\n## Suggestions\n");
        for entry in &report.entries {
            if let Some(sg) = &entry.suggestion {
                let _ = writeln!(s, "- **{}**: {}\n", entry.name, sg);
            }
        }
    }
    s.push_str("\n_Share this report with care: it includes host paths, kernel release, and runtime versions._\n");
    s
}

/// Run the auto-fixes the failing checks offered.
///
/// The fixes used to be **registered but never run**: `sovereign
/// doctor --fix` printed a message and did nothing, while the
/// runbook's alert→doctor handoff tells the on-call to apply the
/// fix with exactly that command.
///
/// Returns how many fixes were applied and how many failed.
async fn apply_fixes(out: &Output, report: &DoctorReport, ctx: &CheckContext) -> (usize, usize) {
    if report.fixes.is_empty() {
        out.text_colored(
            Color::Gray,
            "no failing check offers an auto-fix; see the suggestions above",
        )
        .ok();
        return (0, 0);
    }

    out.text_colored(
        Color::Gray,
        &format!("applying {} fix(es)...", report.fixes.len()),
    )
    .ok();

    let mut fixed = 0usize;
    let mut failed = 0usize;
    for pending in &report.fixes {
        if pending.destructive {
            // A destructive fix is never applied automatically: the
            // operator runs the command themselves, with the
            // confirmation in front of them.
            out.text_colored(
                Color::Yellow,
                &format!(
                    "· {}: {} — destructive, run it yourself: {}",
                    pending.check, pending.description, pending.description
                ),
            )
            .ok();
            continue;
        }
        match pending.fix.apply(ctx).await {
            Ok(FixOutcome::Fixed { message }) => {
                fixed += 1;
                out.text_colored(Color::Green, &format!("✓ {}: {}", pending.check, message))
                    .ok();
            }
            Ok(FixOutcome::Skipped { reason }) => {
                out.text_colored(
                    Color::Gray,
                    &format!("· {}: skipped ({reason})", pending.check),
                )
                .ok();
            }
            Err(e) => {
                failed += 1;
                out.err(&format!("{}: {}", pending.check, e)).ok();
            }
        }
    }
    (fixed, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_doctor::{DoctorFix, FixError, PendingFix};

    /// A fix that counts how many times it ran.
    struct CountingFix {
        ran: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        destructive: bool,
        outcome: Result<FixOutcome, String>,
    }

    #[async_trait::async_trait]
    impl DoctorFix for CountingFix {
        fn id(&self) -> &'static str {
            "counting"
        }
        fn description(&self) -> &'static str {
            "count a run"
        }
        fn is_destructive(&self) -> bool {
            self.destructive
        }
        async fn apply(&self, _ctx: &CheckContext) -> Result<FixOutcome, FixError> {
            self.ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.outcome {
                Ok(o) => Ok(o.clone()),
                Err(e) => Err(FixError::Failed(e.clone())),
            }
        }
    }

    fn report_with(fixes: Vec<PendingFix>) -> DoctorReport {
        let mut report = DoctorReport::new(DoctorLevel::Basic);
        report.fixes = fixes;
        report
    }

    fn pending(
        ran: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        destructive: bool,
    ) -> PendingFix {
        PendingFix {
            check: "test_check",
            description: "count a run",
            destructive,
            fix: Box::new(CountingFix {
                ran,
                destructive,
                outcome: Ok(FixOutcome::Fixed {
                    message: "counted".to_string(),
                }),
            }),
        }
    }

    /// REGRESSION: `sovereign doctor --fix` printed a message and did
    /// nothing. The fixes were registered on the failing checks and
    /// then dropped on the floor — and the runbook's alert→doctor
    /// handoff tells the on-call to apply the fix with exactly that
    /// command.
    #[tokio::test]
    async fn the_fix_runner_actually_runs_the_fix() {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let report = report_with(vec![pending(ran.clone(), false)]);
        let ctx =
            CheckContext::for_tests(std::env::temp_dir(), std::env::temp_dir().join("sovereign"));
        let out = Output::new(crate::output::Format::Json, true);
        let (fixed, failed) = apply_fixes(&out, &report, &ctx).await;
        assert_eq!(fixed, 1, "the fix must run");
        assert_eq!(failed, 0);
        assert_eq!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the fix's apply must be called"
        );
    }

    /// A destructive fix is never applied automatically — the
    /// operator runs it themselves, with the confirmation in front of
    /// them.
    #[tokio::test]
    async fn a_destructive_fix_is_not_applied_automatically() {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let report = report_with(vec![pending(ran.clone(), true)]);
        let ctx =
            CheckContext::for_tests(std::env::temp_dir(), std::env::temp_dir().join("sovereign"));
        let out = Output::new(crate::output::Format::Json, true);
        let (fixed, failed) = apply_fixes(&out, &report, &ctx).await;
        assert_eq!(fixed, 0, "a destructive fix must not be applied");
        assert_eq!(failed, 0);
        assert_eq!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a destructive fix's apply must not be called"
        );
    }

    /// A fix that fails is reported as a failure, not swallowed.
    #[tokio::test]
    async fn a_failing_fix_is_reported_as_a_failure() {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut p = pending(ran.clone(), false);
        p.fix = Box::new(CountingFix {
            ran: ran.clone(),
            destructive: false,
            outcome: Err("the disk is full".to_string()),
        });
        let report = report_with(vec![p]);
        let ctx =
            CheckContext::for_tests(std::env::temp_dir(), std::env::temp_dir().join("sovereign"));
        let out = Output::new(crate::output::Format::Json, true);
        let (fixed, failed) = apply_fixes(&out, &report, &ctx).await;
        assert_eq!(fixed, 0);
        assert_eq!(failed, 1, "a failing fix must be reported");
    }

    /// A report with no fixes says so rather than pretending to have
    /// fixed something.
    #[tokio::test]
    async fn a_report_with_no_fixes_applies_nothing() {
        let report = report_with(vec![]);
        let ctx =
            CheckContext::for_tests(std::env::temp_dir(), std::env::temp_dir().join("sovereign"));
        let out = Output::new(crate::output::Format::Json, true);
        let (fixed, failed) = apply_fixes(&out, &report, &ctx).await;
        assert_eq!((fixed, failed), (0, 0));
    }
}
