//! Automation use case.
//!
//! Provides high-level management of automations and scheduled policies
//! backed by orchestrator schedules and durable event triggers.

use std::sync::Arc;
use serde::{Deserialize, Serialize};

use crate::domain::{CatchupPolicy, NewSchedule, Schedule, Timestamp};
use crate::error::AppError;
use crate::ports::JobPort;

/// An automation definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Automation {
    pub name: String,
    pub kind: String,
    pub schedule: Option<String>,
    pub interval_secs: Option<i64>,
    pub enabled: bool,
}

/// Create a scheduled automation policy backed by durable schedule.
pub async fn create_automation(
    jobs: &Arc<dyn JobPort>,
    name: &str,
    kind: &str,
    interval_secs: i64,
    params: Option<serde_json::Value>,
    now: Timestamp,
) -> Result<Schedule, AppError> {
    if interval_secs <= 0 {
        return Err(AppError::validation("interval must be greater than zero"));
    }

    let mut spec = NewSchedule::every(kind, interval_secs, now)
        .catchup(CatchupPolicy::Skip)
        .created_by(format!("automation:{name}"));

    if let Some(p) = params {
        spec = spec.params(p);
    }

    jobs.ensure_schedule(spec).await
}

/// List all installed schedules backing automations.
pub async fn list_automations(jobs: &Arc<dyn JobPort>) -> Result<Vec<Schedule>, AppError> {
    jobs.list_schedules().await
}
