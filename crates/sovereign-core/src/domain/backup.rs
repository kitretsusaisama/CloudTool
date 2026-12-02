// `Backup` — a snapshot of the SQLite state (or a specific database)
// plus its verification status. The "verified" status is the *load-
// bearing* state: a backup you have not restored is a hope. See
// `docs/architecture.md` §3.2 and §6.

use super::id::{AppId, BackupArtifactId, BackupId};
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

pub type BackupSetId = BackupId;

/// Scope of a backup set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum BackupScope {
    State,
    App,
    Dr,
}

impl std::fmt::Display for BackupScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::State => "state",
            Self::App => "app",
            Self::Dr => "dr",
        };
        f.write_str(s)
    }
}

impl std::str::FromStr for BackupScope {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "state" => Ok(Self::State),
            "app" => Ok(Self::App),
            "dr" => Ok(Self::Dr),
            _ => Err(format!("invalid backup scope '{s}', expected state|app|dr")),
        }
    }
}

/// Lifecycle state of a backup set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum BackupSetState {
    Creating,
    Complete,
    Verified,
    Failed,
}

impl std::fmt::Display for BackupSetState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Creating => "creating",
            Self::Complete => "complete",
            Self::Verified => "verified",
            Self::Failed => "failed",
        };
        f.write_str(s)
    }
}

impl std::str::FromStr for BackupSetState {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "creating" => Ok(Self::Creating),
            "complete" => Ok(Self::Complete),
            "verified" => Ok(Self::Verified),
            "failed" => Ok(Self::Failed),
            _ => Err(format!("invalid backup set state '{s}', expected creating|complete|verified|failed")),
        }
    }
}

/// Kind of artifact within a backup set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum ArtifactKind {
    Sqlite,
    PgDump,
    Volume,
    Config,
    Sov,
}

impl std::fmt::Display for ArtifactKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Sqlite => "sqlite",
            Self::PgDump => "pg_dump",
            Self::Volume => "volume",
            Self::Config => "config",
            Self::Sov => "sov",
        };
        f.write_str(s)
    }
}

impl std::str::FromStr for ArtifactKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "sqlite" => Ok(Self::Sqlite),
            "pg_dump" => Ok(Self::PgDump),
            "volume" => Ok(Self::Volume),
            "config" => Ok(Self::Config),
            "sov" => Ok(Self::Sov),
            _ => Err(format!("invalid artifact kind '{s}'")),
        }
    }
}

/// A durable backup set (Phase 10.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct BackupSet {
    pub id: BackupSetId,
    pub scope: BackupScope,
    pub app_id: Option<AppId>,
    pub data_epoch: i64,
    pub state: BackupSetState,
    pub manifest_json: String,
    pub created_at: Timestamp,
    pub completed_at: Option<Timestamp>,
    pub verified_at: Option<Timestamp>,
}

/// A single artifact within a backup set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct BackupArtifact {
    pub id: BackupArtifactId,
    pub set_id: BackupSetId,
    pub kind: ArtifactKind,
    pub target: String,
    pub sink_key: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub created_at: Timestamp,
}

/// Monotonic restore epoch guard (Phase 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct DataEpoch {
    pub id: i64,
    pub epoch: i64,
    pub updated_at: Timestamp,
}

/// Manifest structure serialized inside `BackupSet.manifest_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub set_id: BackupSetId,
    pub scope: BackupScope,
    pub data_epoch: i64,
    pub artifacts: Vec<ManifestArtifact>,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestArtifact {
    pub kind: ArtifactKind,
    pub target: String,
    pub sink_key: String,
    pub sha256: String,
    pub size_bytes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum BackupStatus {
    /// Snapshot in progress.
    Pending,
    /// Snapshot completed; not yet restored-drilled.
    Success,
    /// Snapshot failed; see `error`.
    Failed,
    /// Snapshot completed AND a restore-drill to scratch (integrity check + schema check) passed.
    Verified,
}

impl BackupStatus {
    pub fn can_transition_to(self, other: Self) -> bool {
        use BackupStatus::*;
        matches!(
            (self, other),
            (Pending, Success) | (Pending, Failed) | (Success, Verified)
        )
    }
}

impl std::fmt::Display for BackupStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Verified => "verified",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct Backup {
    pub id: BackupId,
    /// `"sqlite"` for the state DB; `"postgres:<app_id>"` for app DBs.
    pub target: String,
    pub status: BackupStatus,
    pub size_bytes: Option<i64>,
    pub location: Option<String>,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub verified_at: Option<Timestamp>,
    pub verify_result: Option<serde_json::Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewBackup {
    pub target: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_state_machine() {
        use BackupStatus::*;
        assert!(Pending.can_transition_to(Success));
        assert!(Pending.can_transition_to(Failed));
        assert!(Success.can_transition_to(Verified));
        // No going back.
        assert!(!Success.can_transition_to(Failed));
        assert!(!Verified.can_transition_to(Success));
    }
}
