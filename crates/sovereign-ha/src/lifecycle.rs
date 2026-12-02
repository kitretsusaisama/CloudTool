use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::HaError;

const MAX_EVENT_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecyclePhase {
    Intent,
    Applied,
    Verified,
    OutcomeUnknown,
    Aborted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LifecycleEvent {
    pub schema: String,
    pub operation_id: Uuid,
    pub sequence: u64,
    pub occurred_at_unix: u64,
    pub actor: String,
    pub action: String,
    pub node_id: String,
    pub phase: LifecyclePhase,
    pub topology_sha256: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct LifecycleJournal {
    root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LifecycleOperation {
    pub operation_id: Uuid,
    pub events: Vec<LifecycleEvent>,
}

impl LifecycleOperation {
    pub fn latest(&self) -> Option<&LifecycleEvent> {
        self.events.last()
    }

    pub fn requires_reconciliation(&self) -> bool {
        self.latest().is_some_and(|event| {
            matches!(event.phase, LifecyclePhase::Intent | LifecyclePhase::Applied | LifecyclePhase::OutcomeUnknown)
        })
    }
}

impl LifecycleJournal {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, HaError> {
        let root = root.into();
        if let Ok(metadata) = fs::symlink_metadata(&root) {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(HaError::LifecycleJournal("journal root must be a real directory, not a symlink".into()));
            }
        } else {
            fs::create_dir_all(&root).map_err(io_error)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(io_error)?;
        }
        Ok(Self { root })
    }

    pub fn begin(
        &self,
        actor: &str,
        action: &str,
        node_id: &str,
        topology_sha256: &str,
        detail: &str,
    ) -> Result<LifecycleOperationWriter, HaError> {
        validate_label(actor, "actor", 128)?;
        validate_label(action, "action", 64)?;
        validate_label(node_id, "node ID", 128)?;
        validate_hash(topology_sha256)?;
        validate_label(detail, "detail", 4096)?;

        let operation_id = Uuid::new_v4();
        let operation_dir = self.root.join(operation_id.to_string());
        fs::create_dir(&operation_dir).map_err(io_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&operation_dir, fs::Permissions::from_mode(0o700)).map_err(io_error)?;
        }
        sync_dir(&self.root)?;

        let writer = LifecycleOperationWriter {
            operation_dir,
            operation_id,
            actor: actor.to_string(),
            action: action.to_string(),
            node_id: node_id.to_string(),
            topology_sha256: topology_sha256.to_string(),
            sequence: 0,
        };
        writer.append(LifecyclePhase::Intent, detail)?;
        Ok(writer)
    }

    /// Resume an in-progress operation after a process restart. Only operations
    /// whose last durable phase requires reconciliation may be resumed.
    pub fn resume(&self, operation_id: Uuid) -> Result<LifecycleOperationWriter, HaError> {
        let operation = self.load(operation_id)?;
        if !operation.requires_reconciliation() {
            return Err(HaError::LifecycleJournal("only pending operations can be resumed".into()));
        }
        let first = operation.events.first().ok_or_else(|| HaError::LifecycleJournal("operation has no intent event".into()))?;
        let last = operation.latest().ok_or_else(|| HaError::LifecycleJournal("operation has no latest event".into()))?;
        Ok(LifecycleOperationWriter {
            operation_dir: self.root.join(operation_id.to_string()),
            operation_id,
            actor: first.actor.clone(),
            action: first.action.clone(),
            node_id: first.node_id.clone(),
            topology_sha256: first.topology_sha256.clone(),
            sequence: last.sequence,
        })
    }

    pub fn load(&self, operation_id: Uuid) -> Result<LifecycleOperation, HaError> {
        let operation_dir = self.root.join(operation_id.to_string());
        let metadata = fs::symlink_metadata(&operation_dir).map_err(io_error)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(HaError::LifecycleJournal("operation directory is not a regular directory".into()));
        }
        let mut paths = fs::read_dir(&operation_dir)
            .map_err(io_error)?
            .map(|entry| entry.map(|entry| entry.path()).map_err(io_error))
            .collect::<Result<Vec<_>, _>>()?;
        paths.sort();
        let mut events = Vec::with_capacity(paths.len());
        for path in paths {
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let metadata = fs::symlink_metadata(&path).map_err(io_error)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_EVENT_BYTES {
                return Err(HaError::LifecycleJournal("event must be a bounded regular file".into()));
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            File::open(&path).map_err(io_error)?.take(MAX_EVENT_BYTES + 1).read_to_end(&mut bytes).map_err(io_error)?;
            if bytes.len() as u64 > MAX_EVENT_BYTES {
                return Err(HaError::LifecycleJournal("event exceeded size limit".into()));
            }
            let event: LifecycleEvent = serde_json::from_slice(&bytes)
                .map_err(|error| HaError::LifecycleJournal(format!("invalid event JSON: {error}")))?;
            if event.schema != "sovereign-ha-lifecycle/1" || event.operation_id != operation_id || event.sequence != events.len() as u64 + 1 {
                return Err(HaError::LifecycleJournal("event schema, operation ID, or sequence is inconsistent".into()));
            }
            if let Some(previous) = events.last() {
                let previous: &LifecycleEvent = previous;
                if previous.actor != event.actor || previous.action != event.action || previous.node_id != event.node_id || previous.topology_sha256 != event.topology_sha256 {
                    return Err(HaError::LifecycleJournal("operation identity changed between events".into()));
                }
            }
            events.push(event);
        }
        if events.is_empty() {
            return Err(HaError::LifecycleJournal("operation contains no events".into()));
        }
        Ok(LifecycleOperation { operation_id, events })
    }

    pub fn pending(&self) -> Result<Vec<LifecycleOperation>, HaError> {
        let mut pending = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(io_error)? {
            let path = entry.map_err(io_error)?.path();
            if path.extension().and_then(|value| value.to_str()) != Some("pending") {
                // Operation directories are named UUIDs, not files. Keep
                // directory scan cheap and do not follow symlinks.
                if !path.is_dir() || path.file_name().and_then(|value| value.to_str()).is_none_or(|name| Uuid::parse_str(name).is_err()) {
                    continue;
                }
                let id = Uuid::parse_str(path.file_name().and_then(|value| value.to_str()).unwrap_or_default())
                    .map_err(|_| HaError::LifecycleJournal("invalid operation ID directory".into()))?;
                let operation = self.load(id)?;
                if operation.requires_reconciliation() {
                    pending.push(operation);
                }
            }
        }
        pending.sort_by_key(|operation| operation.operation_id);
        Ok(pending)
    }
}

pub struct LifecycleOperationWriter {
    operation_dir: PathBuf,
    operation_id: Uuid,
    actor: String,
    action: String,
    node_id: String,
    topology_sha256: String,
    sequence: u64,
}

impl LifecycleOperationWriter {
    pub fn operation_id(&self) -> Uuid {
        self.operation_id
    }

    pub fn append(&mut self, phase: LifecyclePhase, detail: &str) -> Result<(), HaError> {
        validate_label(detail, "detail", 4096)?;
        if self.sequence > 0 && matches!(phase, LifecyclePhase::Intent) {
            return Err(HaError::LifecycleJournal("an operation cannot contain a second intent".into()));
        }
        let sequence = self.sequence.checked_add(1)
            .ok_or_else(|| HaError::LifecycleJournal("event sequence overflow".into()))?;
        let event = LifecycleEvent {
            schema: "sovereign-ha-lifecycle/1".into(),
            operation_id: self.operation_id,
            sequence,
            occurred_at_unix: SystemTime::now().duration_since(UNIX_EPOCH)
                .map_err(|_| HaError::LifecycleJournal("system clock is before Unix epoch".into()))?.as_secs(),
            actor: self.actor.clone(),
            action: self.action.clone(),
            node_id: self.node_id.clone(),
            phase,
            topology_sha256: self.topology_sha256.clone(),
            detail: detail.to_string(),
        };
        let path = self.operation_dir.join(format!("{sequence:08}.json"));
        let bytes = serde_json::to_vec(&event)
            .map_err(|error| HaError::LifecycleJournal(format!("event serialization failed: {error}")))?;
        if bytes.len() as u64 > MAX_EVENT_BYTES {
            return Err(HaError::LifecycleJournal("event exceeded size limit".into()));
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path).map_err(io_error)?;
        file.write_all(&bytes).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        sync_dir(&self.operation_dir)?;
        self.sequence = sequence;
        Ok(())
    }
}

fn validate_label(value: &str, label: &str, max: usize) -> Result<(), HaError> {
    if value.trim().is_empty() || value.len() > max || value.chars().any(char::is_control) {
        return Err(HaError::LifecycleJournal(format!("{label} is empty, oversized, or contains control characters")));
    }
    Ok(())
}

fn validate_hash(value: &str) -> Result<(), HaError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HaError::LifecycleJournal("topology digest must be a SHA-256 hex string".into()));
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), HaError> {
    File::open(path).and_then(|file| file.sync_all()).map_err(io_error)
}

fn io_error(error: io::Error) -> HaError {
    HaError::LifecycleJournal(error.to_string())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn lifecycle_events_are_durable_immutable_and_recoverable() {
        let temp = tempdir().unwrap();
        let journal = LifecycleJournal::new(temp.path().join("journal")).unwrap();
        let mut writer = journal.begin("operator", "promote", "node-4", &"a".repeat(64), "preflight passed").unwrap();
        writer.append(LifecyclePhase::Applied, "promotion request acknowledged").unwrap();
        let id = writer.operation_id();
        let loaded = journal.load(id).unwrap();
        assert_eq!(loaded.events.len(), 2);
        assert!(loaded.requires_reconciliation());
        writer.append(LifecyclePhase::Verified, "node is a voter").unwrap();
        assert!(!journal.load(id).unwrap().requires_reconciliation());
        assert!(journal.pending().unwrap().is_empty());
    }

    #[test]
    fn lifecycle_journal_rejects_symlink_root() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = temp.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(unix)]
        assert!(LifecycleJournal::new(&link).is_err());
    }
}
