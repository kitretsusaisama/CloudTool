// Systemd wrapper. Wraps `systemctl enable/disable/start/stop/restart`
// with idempotent checks. All operations are async.
//
// Per `docs/phase-0.6.md` §S1, systemd is called via
// `tokio::process::Command::new("systemctl")`.

use tracing::{debug, instrument, warn};

use sovereign_core::error::AppError;

/// Return the current state of a systemd unit.
/// Returns one of: "active", "inactive", "failed", "activating",
/// "deactivating", "not-found", or "unknown".
#[instrument(skip_all, fields(unit))]
pub async fn unit_state(unit: &str) -> Result<String, AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl is-active failed: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        return Ok("unknown".to_string());
    }

    Ok(stdout)
}

/// Check whether a unit is enabled (starts on boot).
#[instrument(skip_all, fields(unit))]
pub async fn is_enabled(unit: &str) -> Result<bool, AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["is-enabled", unit])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl is-enabled failed: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(stdout == "enabled")
}

/// Enable and start a systemd unit.
#[instrument(skip_all, fields(unit))]
pub async fn enable_now(unit: &str) -> Result<(), AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["enable", "--now", unit])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl enable --now failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(unit, stderr = %stderr, "systemctl enable --now failed");
        return Err(AppError::upstream(format!(
            "systemctl enable --now {unit} failed (exit {}): {stderr}",
            output.status.code().unwrap_or(-1)
        )));
    }

    debug!(unit, "systemctl enable --now completed");
    Ok(())
}

/// Disable and stop a systemd unit.
#[instrument(skip_all, fields(unit))]
pub async fn disable_stop(unit: &str) -> Result<(), AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["disable", "--now", unit])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl disable --now failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(unit, stderr = %stderr, "systemctl disable --now failed");
        return Err(AppError::upstream(format!(
            "systemctl disable --now {unit} failed (exit {}): {stderr}",
            output.status.code().unwrap_or(-1)
        )));
    }

    debug!(unit, "systemctl disable --now completed");
    Ok(())
}

/// Restart a systemd unit.
#[instrument(skip_all, fields(unit))]
pub async fn restart(unit: &str) -> Result<(), AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["restart", unit])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl restart failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(unit, stderr = %stderr, "systemctl restart failed");
        return Err(AppError::upstream(format!(
            "systemctl restart {unit} failed (exit {}): {stderr}",
            output.status.code().unwrap_or(-1)
        )));
    }

    debug!(unit, "systemctl restart completed");
    Ok(())
}

/// Return the PID of the main process for a unit, if active.
#[instrument(skip_all, fields(unit))]
pub async fn main_pid(unit: &str) -> Result<Option<u32>, AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["show", unit, "--property=MainPID", "--value"])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl show failed: {e}")))?;

    if !output.status.success() {
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    match stdout.parse::<u32>() {
        Ok(0) => Ok(None),
        Ok(pid) => Ok(Some(pid)),
        Err(_) => Ok(None),
    }
}

/// Return the elapsed uptime for a unit in seconds, if active.
#[instrument(skip_all, fields(unit))]
pub async fn uptime_secs(unit: &str) -> Result<Option<u64>, AppError> {
    let output = tokio::process::Command::new("systemctl")
        .args(["show", unit, "--property=ActiveEnterTimestamp", "--value"])
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl show failed: {e}")))?;

    if !output.status.success() {
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(parse_systemctl_timestamp(&stdout).map(|epoch| {
        let now = chrono::Utc::now().timestamp();
        (now - epoch).max(0) as u64
    }))
}

/// Read several unit properties in a single `systemctl show` call.
///
/// The three the prober needs — `ActiveState`, `ExecMainStartTimestamp`,
/// `NRestarts` — come from one daemon round-trip, because a prober that
/// shells out three times per app per tick spends its interval in process
/// spawns instead of in probes.
///
/// Unset properties come back as `"n/a"` or an empty value; systemd
/// exits 0 even for a unit that does not exist, so callers must read a
/// missing `ActiveState` as "not running" rather than as an error.
#[instrument(skip_all, fields(unit))]
pub async fn show_properties(
    unit: &str,
    properties: &[&str],
) -> Result<std::collections::HashMap<String, String>, AppError> {
    let mut command = tokio::process::Command::new("systemctl");
    command.arg("show").arg(unit);
    for property in properties {
        command.arg(format!("--property={property}"));
    }
    let output = command
        .output()
        .await
        .map_err(|e| AppError::upstream(format!("systemctl show failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::upstream(format!(
            "systemctl show {unit} failed (exit {}): {stderr}",
            output.status.code().unwrap_or(-1)
        )));
    }

    let mut parsed = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        // `--property` output is `Name=value`; a line without `=` is
        // systemd's own formatting noise and carries no answer.
        if let Some((name, value)) = line.split_once('=') {
            let value = value.trim();
            if !value.is_empty() && value != "n/a" {
                parsed.insert(name.trim().to_string(), value.to_string());
            }
        }
    }
    Ok(parsed)
}

/// Parse a `systemctl show` timestamp into unix epoch seconds.
///
/// Handles the locale- and version-dependent shapes systemd emits
/// (`"Mon 2026-01-01 12:00:00 UTC"`, `"2026-01-01 12:00:00"`, `"n/a"`).
/// Returns `None` for anything that is not a real instant, so an
/// unparseable timestamp reads as "the runtime did not say" rather than
/// as "started at the epoch".
pub fn parse_systemctl_timestamp(raw: &str) -> Option<i64> {
    use chrono::{NaiveDateTime, TimeZone, Utc};

    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("n/a") || trimmed == "inactive" {
        return None;
    }
    let canonical = strip_dow_and_tz(trimmed);
    let naive = NaiveDateTime::parse_from_str(&canonical, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(&canonical, "%Y-%m-%d %I:%M:%S %p"))
        .ok()?;
    Some(Utc.from_utc_datetime(&naive).timestamp())
}

/// Strip the leading day-of-week token ("Mon ", "Tue ", ...) and
/// the trailing timezone token from a systemctl timestamp
/// string. Returns the canonical "YYYY-MM-DD HH:MM:SS" portion.
fn strip_dow_and_tz(raw: &str) -> String {
    // Take everything after the first whitespace if the prefix
    // looks like a 3-letter day-of-week token.
    let mut parts = raw.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("");
    let after_dow = if first.len() == 3 && first.chars().all(|c| c.is_ascii_alphabetic()) {
        rest
    } else {
        raw
    };
    // Trim trailing whitespace and a final 3-or-4-letter timezone
    // token, plus any parenthesized timezone. We only need the
    // datetime portion; the timezone is ignored because we
    // compare against UTC now (a small offset error is
    // acceptable for a coarse uptime value).
    let trimmed = after_dow.trim();
    // Look for a "YYYY-MM-DD HH:MM:SS" (19 chars) anywhere in
    // the string. If the string starts with that pattern, keep
    // only the 19 chars; otherwise return the trimmed string
    // unchanged so callers (chrono) can try a fallback parser.
    //
    // We do this by trying to match the first 19 chars as a
    // datetime: 4 digits, '-', 2 digits, '-', 2 digits, space,
    // 2 digits, ':', 2 digits, ':', 2 digits.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 19
        && bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
        && bytes[10] == b' '
        && bytes[11..13].iter().all(|b| b.is_ascii_digit())
        && bytes[13] == b':'
        && bytes[14..16].iter().all(|b| b.is_ascii_digit())
        && bytes[16] == b':'
        && bytes[17..19].iter().all(|b| b.is_ascii_digit())
    {
        return trimmed[0..19].to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn unit_state_check_does_not_panic() {
        let _ = unit_state("nonexistent-unit-12345").await;
    }

    #[tokio::test]
    async fn is_enabled_check_does_not_panic() {
        let _ = is_enabled("nonexistent-unit-12345").await;
    }

    // Regression for audit item 2.15: the previous
    // implementation parsed the timestamp with the wrong format
    // string, so the function silently returned None for every
    // active unit. The new strip_dow_and_tz helper must produce
    // a chrono-parsable "YYYY-MM-DD HH:MM:SS" string from a
    // variety of systemctl output formats.
    #[test]
    fn strip_dow_and_tz_handles_en_us_format() {
        let got = strip_dow_and_tz("Mon 2026-01-01 12:00:00 UTC");
        assert_eq!(got, "2026-01-01 12:00:00");
    }

    #[test]
    fn strip_dow_and_tz_handles_3_letter_tz() {
        let got = strip_dow_and_tz("Tue 2026-06-16 13:24:51 HKT");
        assert_eq!(got, "2026-06-16 13:24:51");
    }

    #[test]
    fn strip_dow_and_tz_handles_already_canonical() {
        let got = strip_dow_and_tz("2026-01-01 12:00:00");
        assert_eq!(got, "2026-01-01 12:00:00");
    }

    #[test]
    fn strip_dow_and_tz_does_not_chop_a_longer_first_token() {
        // First token is not exactly 3 letters -> keep as-is.
        let got = strip_dow_and_tz("2026-01-01 12:00:00 UTC");
        assert_eq!(got, "2026-01-01 12:00:00");
    }

    #[test]
    fn parses_a_systemctl_timestamp_to_epoch() {
        let expected = chrono::Utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .unwrap()
            .timestamp();
        assert_eq!(
            parse_systemctl_timestamp("Mon 2026-01-01 12:00:00 UTC"),
            Some(expected),
            "the en-US shape systemd emits on some hosts"
        );
        assert_eq!(
            parse_systemctl_timestamp("2026-01-01 12:00:00"),
            Some(expected),
            "the canonical shape"
        );
    }

    #[test]
    fn a_missing_start_time_is_none_not_the_epoch() {
        // `ExecMainStartTimestamp` is empty for a unit that has never
        // started and `n/a` for one systemd does not know. Reading either
        // as an instant would report a service as decades old.
        for raw in ["", "n/a", "  ", "N/A"] {
            assert_eq!(
                parse_systemctl_timestamp(raw),
                None,
                "{raw:?} is not an instant"
            );
        }
    }
}
