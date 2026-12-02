use std::time::Duration;

use serde::Serialize;

use crate::check::{Check, CheckCategory, CheckContext, CheckResult, CheckStatus};
use crate::level::DoctorLevel;

/// One row in the doctor report: the check's name, category, the
/// `CheckResult`, and how long it took.
#[derive(Debug, Clone, Serialize)]
pub struct ReportEntry {
    pub name: &'static str,
    pub category: CheckCategory,
    pub status: CheckStatus,
    pub message: String,
    pub suggestion: Option<String>,
    pub has_fix: bool,
    pub duration_ms: u64,
}

/// The aggregate doctor report. `summary()` collapses every check
/// to a single exit-weight so the CLI can map it to a process exit
/// code (0 = pass, 1 = warn, 2 = fail).
#[derive(Serialize)]
pub struct DoctorReport {
    pub level: DoctorLevel,
    pub entries: Vec<ReportEntry>,
    /// The auto-fixes the failing checks offered.
    ///
    /// Beside the entries rather than inside them: a fix is a trait
    /// object and the report is serialized.
    #[serde(skip)]
    pub fixes: Vec<PendingFix>,
}

/// A fix a failing check offered.
pub struct PendingFix {
    /// The check that offered it.
    pub check: &'static str,
    /// What the fix does.
    pub description: &'static str,
    /// Whether the fix is destructive. The CLI shows a confirmation
    /// for a destructive fix.
    pub destructive: bool,
    /// The fix itself.
    pub fix: Box<dyn crate::fix::DoctorFix>,
}

impl DoctorReport {
    pub fn new(level: DoctorLevel) -> Self {
        Self {
            level,
            entries: Vec::new(),
            fixes: Vec::new(),
        }
    }

    pub fn add(&mut self, check: &dyn Check, result: CheckResult, duration: Duration) {
        let has_fix = result.fix.is_some();
        if let Some(fix) = result.fix {
            self.fixes.push(PendingFix {
                check: check.name(),
                description: fix.description(),
                destructive: fix.is_destructive(),
                fix,
            });
        }
        self.entries.push(ReportEntry {
            name: check.name(),
            category: check.category(),
            status: result.status,
            message: result.message,
            suggestion: result.suggestion,
            has_fix,
            duration_ms: duration.as_millis() as u64,
        });
    }

    /// Highest exit-weight across all entries. Skip is treated as 0
    /// so a non-Linux host does not fail on Linux-only checks.
    pub fn summary(&self) -> CheckStatus {
        let mut worst = CheckStatus::Pass;
        for entry in &self.entries {
            if entry.status.exit_weight() > worst.exit_weight() {
                worst = entry.status;
            }
        }
        worst
    }

    pub fn counts(&self) -> ReportCounts {
        let mut counts = ReportCounts::default();
        for entry in &self.entries {
            match entry.status {
                CheckStatus::Pass => counts.pass += 1,
                CheckStatus::Warn => counts.warn += 1,
                CheckStatus::Fail => counts.fail += 1,
                CheckStatus::Skip => counts.skip += 1,
            }
        }
        counts
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ReportCounts {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub skip: usize,
}

/// The doctor runner. Construct with `for_level(level)`; the returned
/// value owns the check set for that level.
pub struct Doctor {
    level: DoctorLevel,
    checks: Vec<Box<dyn Check>>,
}

impl Doctor {
    /// Build the doctor for the given level. V0 only knows
    /// `Basic`; higher levels return an empty check set so the
    /// caller surfaces the "V1+" error.
    pub fn for_level(level: DoctorLevel) -> Self {
        let checks: Vec<Box<dyn Check>> = if level.is_shipped_in_v0() {
            crate::checks::basic_level_checks()
        } else {
            Vec::new()
        };
        Self { level, checks }
    }

    pub fn level(&self) -> DoctorLevel {
        self.level
    }

    pub fn checks(&self) -> &[Box<dyn Check>] {
        &self.checks
    }

    pub async fn run(&self, ctx: &CheckContext) -> DoctorReport {
        let mut report = DoctorReport::new(self.level);
        for check in &self.checks {
            let start = std::time::Instant::now();
            let result = check.run(ctx).await;
            report.add(check.as_ref(), result, start.elapsed());
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::{Check, CheckCategory};
    use async_trait::async_trait;

    /// A check that always fails and always offers a fix.
    struct FailingWithFix;

    struct NoopFix;

    #[async_trait]
    impl crate::fix::DoctorFix for NoopFix {
        fn id(&self) -> &'static str {
            "noop"
        }
        fn description(&self) -> &'static str {
            "do nothing"
        }
        fn is_destructive(&self) -> bool {
            false
        }
        async fn apply(
            &self,
            _ctx: &crate::check::CheckContext,
        ) -> Result<crate::fix::FixOutcome, crate::fix::FixError> {
            Ok(crate::fix::FixOutcome::Fixed {
                message: "nothing".to_string(),
            })
        }
    }

    #[async_trait]
    impl Check for FailingWithFix {
        fn name(&self) -> &'static str {
            "failing_with_fix"
        }
        fn category(&self) -> CheckCategory {
            CheckCategory::System
        }
        async fn run(&self, _ctx: &crate::check::CheckContext) -> crate::check::CheckResult {
            crate::check::CheckResult::fail("always fails").with_fix(Box::new(NoopFix))
        }
    }

    /// The report must **keep** the fix, not just note that one
    /// exists.
    ///
    /// The fix used to be dropped when the report was built: the
    /// entry recorded `has_fix: true` and the fix itself was
    /// discarded, so `sovereign doctor --fix` had nothing to run.
    #[tokio::test]
    async fn the_report_keeps_the_fixes_it_can_run() {
        let mut report = DoctorReport::new(DoctorLevel::Basic);
        report.add(
            &FailingWithFix,
            FailingWithFix
                .run(&crate::check::CheckContext::for_tests(
                    std::env::temp_dir(),
                    std::env::temp_dir().join("sovereign"),
                ))
                .await,
            Duration::from_millis(1),
        );
        assert_eq!(report.entries.len(), 1);
        assert!(report.entries[0].has_fix);
        assert_eq!(
            report.fixes.len(),
            1,
            "the fix must survive into the report"
        );
        assert_eq!(report.fixes[0].check, "failing_with_fix");
        assert!(!report.fixes[0].destructive);
    }

    /// A check with no fix must not add one.
    #[tokio::test]
    async fn a_check_without_a_fix_adds_none() {
        let mut report = DoctorReport::new(DoctorLevel::Basic);
        let ctx = crate::check::CheckContext::for_tests(
            std::env::temp_dir(),
            std::env::temp_dir().join("sovereign"),
        );
        report.add(
            &crate::checks::system::DiskCheck,
            crate::checks::system::DiskCheck.run(&ctx).await,
            Duration::from_millis(1),
        );
        assert!(report.fixes.is_empty());
    }
}
