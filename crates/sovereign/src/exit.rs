// F2: Exit codes for the sovereign binary.
// Per docs/phase-00-mvp.md §F2 sub-task 8.

use std::process::ExitCode;

use sovereign_core::error::AppError;

/// The contract for sovereign's exit codes. Stable across all V0+ versions;
/// scripts and CI pipelines can rely on these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
// `Partial` (batch deploys) and `Doctor` (F9) are reserved for V0.5+; the
// variants are part of the public contract that scripts and CI rely on, so
// we keep them even when no caller in V0.1 produces them.
#[allow(dead_code)]
pub enum AppExit {
    /// Command succeeded.
    Success = 0,
    /// Generic / unspecified error.
    Generic = 1,
    /// Usage error (bad flags, missing args, etc.).
    Usage = 2,
    /// Partial success (e.g. one of N apps failed to deploy).
    Partial = 3,
    /// An upstream service (Docker daemon, Caddy admin API, OIDC provider,
    /// log ship sink) returned an error.
    Upstream = 4,
    /// The doctor found fail-severity issues. Reserved for `sovereign doctor`.
    Doctor = 5,
    /// The command could not obtain an answer it needed in order to
    /// answer at all — today, a release manifest endpoint that could
    /// not be reached or parsed.
    ///
    /// **V5** (`docs/plans/features/06-version-maintenance.md` §06.1.2).
    /// `update check` used to swallow a network failure and exit `0`
    /// with "no update available", so a host behind a broken proxy, a
    /// firewall rule or a dead CDN looked exactly like a host that had
    /// been asked and found current. A monitoring loop must be able to
    /// distinguish those two states, so "I could not ask" is its own
    /// non-zero code rather than a case of `Generic`: retrying
    /// `Generic` is rarely useful, retrying `Unavailable` always is.
    ///
    /// This is the sibling of `Partial` (exit 3), which means "the
    /// answer is: there *is* a newer version": 3 = an update exists,
    /// 6 = the question could not be answered, 0 = current.
    Unavailable = 6,
    /// The requested operation was refused because identity or permissions
    /// did not authorize it. Existing exit codes 0–6 remain unchanged.
    Refused = 7,
    /// The requested capability is not implemented or unavailable on this
    /// host/build.
    Unsupported = 8,
}

impl AppExit {
    /// Map the typed application error to a stable process result.
    pub fn for_error(error: &AppError) -> Self {
        match error {
            AppError::Validation(_) | AppError::Coded { status: 400 | 422, .. } => Self::Usage,
            AppError::NotFound(_) | AppError::Coded { status: 404, .. } => Self::Usage,
            AppError::Unauthorized(_) | AppError::Unauthenticated(_)
            | AppError::Conflict(_, _) | AppError::ConflictMessage { .. }
            | AppError::DeploymentInProgress(_) | AppError::InvalidTransition(_, _, _)
            | AppError::SchemaTooNew { .. }
            | AppError::Coded { status: 401 | 403 | 409, .. } => Self::Refused,
            AppError::Unsupported(_) | AppError::Coded { status: 501, .. } => Self::Unsupported,
            AppError::Upstream(_) | AppError::Coded { status: 502 | 504, .. } => Self::Upstream,
            AppError::Overloaded { .. } | AppError::RateLimited { .. }
            | AppError::Coded { status: 429 | 503, .. } => Self::Unavailable,
            _ => Self::Generic,
        }
    }

    /// Convert to `std::process::ExitCode`.
    pub fn into_process(self) -> ExitCode {
        std::process::ExitCode::from(self as u8)
    }
}

impl std::fmt::Display for AppExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", *self as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_exit_codes_remain_stable_and_new_codes_are_appended() {
        assert_eq!(AppExit::Success as u8, 0);
        assert_eq!(AppExit::Generic as u8, 1);
        assert_eq!(AppExit::Usage as u8, 2);
        assert_eq!(AppExit::Partial as u8, 3);
        assert_eq!(AppExit::Upstream as u8, 4);
        assert_eq!(AppExit::Doctor as u8, 5);
        assert_eq!(AppExit::Unavailable as u8, 6);
        assert_eq!(AppExit::Refused as u8, 7);
        assert_eq!(AppExit::Unsupported as u8, 8);
    }

    #[test]
    fn typed_errors_map_to_distinct_exit_codes() {
        assert_eq!(AppExit::for_error(&AppError::Unauthenticated("missing".into())), AppExit::Refused);
        assert_eq!(AppExit::for_error(&AppError::Unsupported("no runtime".into())), AppExit::Unsupported);
        assert_eq!(AppExit::for_error(&AppError::Overloaded { capacity: "jobs", retry_after_secs: 5 }), AppExit::Unavailable);
        assert_eq!(AppExit::for_error(&AppError::Validation("bad input".into())), AppExit::Usage);
        assert_eq!(AppExit::for_error(&AppError::SchemaTooNew { found: 99, supported: 61 }), AppExit::Refused);
        assert_eq!(AppExit::for_error(&AppError::RateLimited { retry_after_secs: 2 }), AppExit::Unavailable);
    }
}
