// The renewal timer.
//
// certbot renews the certificates it manages through its own
// `certbot.timer`. That timer renews *everything certbot knows
// about* — which is the right behaviour for a machine that only
// runs certbot.
//
// On a Sovereign host, certbot is one tool among several, and the
// operator wants a timer they can see, that runs Sovereign's own
// renewal path (so the deploy hook fires and the certificate is
// actually loaded), and that catches up after the host was down.
//
// So Sovereign writes its own pair:
//
//   /etc/systemd/system/sovereign-le-renew.timer
//   /etc/systemd/system/sovereign-le-renew.service
//
// `OnCalendar=daily` and `Persistent=true`: a host that was off at
// 03:00 renews when it comes back, rather than waiting a day for
// the certificate to expire.
//
// The rendering is a **pure function** so it can be asserted on
// without a systemd.

/// The name of the timer unit.
pub const RENEW_TIMER_NAME: &str = "sovereign-le-renew";

/// The name of the service unit the timer triggers.
pub const RENEW_SERVICE_NAME: &str = "sovereign-le-renew.service";

/// The path of the timer unit.
pub fn timer_unit_path() -> std::path::PathBuf {
    std::path::PathBuf::from("/etc/systemd/system").join(format!("{RENEW_TIMER_NAME}.timer"))
}

/// The path of the service unit.
pub fn service_unit_path() -> std::path::PathBuf {
    std::path::PathBuf::from("/etc/systemd/system").join(RENEW_SERVICE_NAME)
}

/// Render the timer unit.
///
/// `Persistent=true` is the important line: without it a host that
/// was powered off when the timer should have fired simply skips
/// the renewal, and the certificate expires unnoticed.
pub fn render_timer_unit() -> String {
    format!(
        r#"[Unit]
Description=Sovereign Let's Encrypt certificate renewal
Documentation=https://sovereignruntime.dev/docs
After=network-online.target
Wants=network-online.target

[Timer]
# Renew every day. Let's Encrypt certificates are valid for 90
# days, so a daily renewal leaves a wide margin.
OnCalendar=daily
# Catch up after the host was off when the timer should have fired.
Persistent=true
# Spread the load: several hosts renewing at exactly the same
# minute is what triggers the CA's rate limiter.
RandomizedDelaySec=3600
Unit={RENEW_SERVICE_NAME}

[Install]
WantedBy=timers.target
"#
    )
}

/// Render the service unit the timer triggers.
///
/// The body calls Sovereign's own renewal path, so the deploy hook
/// fires and the certificate is reloaded by the server that uses it.
pub fn render_service_unit(binary_path: &str) -> String {
    format!(
        r#"[Unit]
Description=Renew the certificates Sovereign issued
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
# `--all` renews every certificate certbot issued for this host.
ExecStart={binary_path} service le renew --all
# A failed renewal must be visible, not swallowed.
SuccessExitStatus=0
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The timer must fire daily and catch up after downtime.
    #[test]
    fn the_timer_is_daily_and_persistent() {
        let unit = render_timer_unit();
        assert!(unit.contains("OnCalendar=daily"), "{unit}");
        assert!(
            unit.contains("Persistent=true"),
            "a host that was off must still renew: {unit}"
        );
    }

    /// The timer must point at the service unit.
    #[test]
    fn the_timer_triggers_the_service_unit() {
        let unit = render_timer_unit();
        assert!(unit.contains(RENEW_SERVICE_NAME), "{unit}");
        assert!(unit.contains("[Install]"), "{unit}");
        assert!(unit.contains("WantedBy=timers.target"), "{unit}");
    }

    /// The service body must call Sovereign's own renewal, and renew
    /// everything.
    #[test]
    fn the_service_renews_everything_through_sovereign() {
        let unit = render_service_unit("/usr/local/bin/sovereign");
        assert!(
            unit.contains("ExecStart=/usr/local/bin/sovereign service le renew --all"),
            "{unit}"
        );
        assert!(unit.contains("Type=oneshot"), "{unit}");
    }

    /// The unit paths are the standard systemd locations.
    #[test]
    fn the_unit_paths_are_in_systemd_system() {
        assert!(timer_unit_path().starts_with("/etc/systemd/system"));
        assert!(service_unit_path().starts_with("/etc/systemd/system"));
        assert!(timer_unit_path().to_string_lossy().ends_with(".timer"));
        assert!(service_unit_path().to_string_lossy().ends_with(".service"));
    }
}
