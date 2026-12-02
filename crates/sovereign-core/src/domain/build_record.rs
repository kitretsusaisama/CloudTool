use std::fmt;
use std::str::FromStr;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{AppId, JobId, Timestamp};
use crate::error::AppError;
use crate::ports::build::{BuildEngineKind, BuildNetwork, ImageDigest};

/// Unique identifier for a build record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BuildId(pub Uuid);

impl BuildId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for BuildId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for BuildId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for BuildId {
    type Err = AppError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s)
            .map(BuildId)
            .map_err(|e| AppError::Validation(format!("invalid build id: {e}")))
    }
}

/// Lifecycle state of a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl BuildState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// Persistent record of an on-host build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRecord {
    pub id: BuildId,
    pub app_id: AppId,
    pub job_id: Option<JobId>,
    pub commit_sha: String,
    pub repo_url: String,
    pub subpath: Option<String>,
    pub dockerfile: String,
    pub engine_kind: BuildEngineKind,
    pub engine_version: String,
    pub rootless: bool,
    pub network_policy: BuildNetwork,
    pub image_digest: Option<ImageDigest>,
    pub state: BuildState,
    pub error: Option<String>,
    pub log_ref: Option<String>,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
}

/// Parameters for creating a new build record.
#[derive(Debug, Clone)]
pub struct NewBuildRecord {
    pub id: BuildId,
    pub app_id: AppId,
    pub job_id: Option<JobId>,
    pub commit_sha: String,
    pub repo_url: String,
    pub subpath: Option<String>,
    pub dockerfile: String,
    pub engine_kind: BuildEngineKind,
    pub engine_version: String,
    pub rootless: bool,
    pub network_policy: BuildNetwork,
    pub started_at: Timestamp,
}

