// Domain types for git source and auto-pull tracking.

use serde::{Deserialize, Serialize};
use crate::domain::{AppId, Timestamp};

/// Durable git source for an [`App`] supporting auto-pull (webhook & poll fallback).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitSource {
    pub app_id: AppId,
    pub repo_url: String,
    pub git_ref: String,
    pub key_secret_ref: Option<String>,
    pub subpath: Option<String>,
    pub auto_pull: bool,
    pub poll_interval_secs: Option<u32>,
    pub last_observed_commit: Option<String>,
    pub last_deployed_commit: Option<String>,
    pub force_push_redeploys: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

