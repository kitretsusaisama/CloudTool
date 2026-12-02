//! Snapshot of the data the dashboard renders. The dashboard polls
//! the control plane's `GET /api/v1/dashboard`; the wire types live
//! in `sovereign-proto` so the daemon and the TUI can never drift.

pub use sovereign_proto::{
    AppSummary, DashboardResponse as DashboardSnapshot, DeploySummary, MetricsSummary,
    SecretSummary, ServerSummary,
};

/// Render a unix timestamp as "Ns ago" or "Nm ago" or "Nh ago".
pub fn humanize_unix(now: i64, then: i64) -> String {
    let dt = now.saturating_sub(then);
    if dt < 0 {
        return "in the future".to_string();
    }
    if dt < 60 {
        return format!("{dt}s ago");
    }
    if dt < 3600 {
        return format!("{}m ago", dt / 60);
    }
    if dt < 86_400 {
        return format!("{}h ago", dt / 3600);
    }
    format!("{}d ago", dt / 86_400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn humanize_seconds() {
        assert_eq!(humanize_unix(100, 90), "10s ago");
    }

    #[test]
    fn humanize_minutes() {
        assert_eq!(humanize_unix(200, 60), "2m ago");
    }

    #[test]
    fn humanize_hours() {
        assert_eq!(humanize_unix(3700, 100), "1h ago");
    }

    #[test]
    fn humanize_future_is_handled() {
        assert!(humanize_unix(10, 100).contains("future"));
    }

    #[test]
    fn empty_snapshot_is_default() {
        let s = DashboardSnapshot::default();
        assert!(s.servers.is_empty());
        assert_eq!(s.last_updated_unix, 0);
    }

    #[test]
    fn snapshot_round_trips_through_json() {
        // The TUI deserializes exactly what the daemon serializes.
        let snap = DashboardSnapshot {
            last_updated_unix: 1234,
            ..Default::default()
        };
        let json = serde_json::to_string(&snap).unwrap();
        let back: DashboardSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_updated_unix, 1234);
    }
}
