use serde::{Deserialize, Serialize};
use crate::domain::{BackupId, DeploymentId, ErrorClass, Timestamp};

/// Typed platform events emitted by use cases.
/// Design constraint: NO variant carries a secret-bearing field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum PlatformEvent {
    DeploySucceeded {
        app: String,
        deployment: DeploymentId,
        image_digest: String,
    },
    DeployFailed {
        app: String,
        deployment: DeploymentId,
        class: ErrorClass,
        error: String,
    },
    RolledBack {
        app: String,
        from: DeploymentId,
        to: DeploymentId,
        reason: String,
        triggered_by: String,
    },
    HealthFailing {
        app: String,
        failures: u32,
        threshold: u32,
    },
    HealthRecovered {
        app: String,
    },
    CertExpiring {
        host: String,
        days: i64,
    },
    CertIssued {
        host: String,
        expires_at: Timestamp,
    },
    BackupCompleted {
        backup_id: BackupId,
        size_bytes: u64,
    },
    BackupFailed {
        target: String,
        error: String,
    },
    UpdateAvailable {
        current: String,
        available: String,
        channel: String,
    },
    UpdateApplied {
        from: String,
        to: String,
    },
    DrainStarted {
        server: String,
        jobs: u32,
    },
}

impl PlatformEvent {
    /// Return the standard event topic string.
    pub fn topic(&self) -> &'static str {
        match self {
            Self::DeploySucceeded { .. } => "deploy.succeeded",
            Self::DeployFailed { .. } => "deploy.failed",
            Self::RolledBack { .. } => "deploy.rolled_back",
            Self::HealthFailing { .. } => "health.failing",
            Self::HealthRecovered { .. } => "health.recovered",
            Self::CertExpiring { .. } => "cert.expiring",
            Self::CertIssued { .. } => "cert.issued",
            Self::BackupCompleted { .. } => "backup.completed",
            Self::BackupFailed { .. } => "backup.failed",
            Self::UpdateAvailable { .. } => "update.available",
            Self::UpdateApplied { .. } => "update.applied",
            Self::DrainStarted { .. } => "server.drain_started",
        }
    }

    /// Whether this event is considered critical and gets priority enqueue/headroom.
    pub fn is_critical(&self) -> bool {
        matches!(
            self,
            Self::DeployFailed { .. } | Self::RolledBack { .. } | Self::CertExpiring { .. }
        )
    }

    /// Minimum default severity for this event.
    pub fn default_severity(&self) -> &'static str {
        match self {
            Self::DeployFailed { .. } | Self::RolledBack { .. } | Self::CertExpiring { .. } => "critical",
            Self::HealthFailing { .. } | Self::BackupFailed { .. } | Self::UpdateAvailable { .. } => "warning",
            _ => "info",
        }
    }
}

