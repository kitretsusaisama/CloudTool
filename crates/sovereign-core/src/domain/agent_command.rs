// `AgentCommand` — work dispatched by the control plane to an enrolled agent worker.
//
// The control plane owns the job; the agent executes a command and reports an outcome.
// The command ID is deterministically derived from `(job_id, fencing_token, step_key)`.

use super::id::{JobId, ServerId};
use super::job::ErrorClass;
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum AgentCommandState {
    Pending,
    Dispatched,
    Acked,
    Failed,
    Expired,
}

impl std::fmt::Display for AgentCommandState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Pending => "pending",
            Self::Dispatched => "dispatched",
            Self::Acked => "acked",
            Self::Failed => "failed",
            Self::Expired => "expired",
        };
        f.write_str(s)
    }
}

pub const NAMESPACE_AGENT_COMMAND: uuid::Uuid = uuid::Uuid::from_bytes([
    0x6a, 0x11, 0xef, 0x80, 0x01, 0x44, 0x4b, 0x92, 0x88, 0x19, 0xa1, 0x22, 0xb4, 0x55, 0x66, 0x77,
]);

/// Historical step namespace for commands created before P11.25.
pub const LEGACY_COMMAND_STEP_KEY: &str = "legacy";

/// Typed worker command kinds. These are intentionally separate from durable
/// job kinds: one deployment job may emit several effect-scoped agent commands.
pub mod agent_command_kind {
    pub const DEPLOY_IMAGE_PULL: &str = "deploy.image_pull";
    pub const DEPLOY_CONTAINER_CREATE: &str = "deploy.container_create";
    pub const DEPLOY_CONTAINER_START: &str = "deploy.container_start";
    pub const DEPLOY_HEALTH_VERIFY: &str = "deploy.health_verify";
}

/// Validate the stable workflow-step key carried by every durable command.
/// Keys are deliberately lowercase ASCII so the identity has one portable
/// canonical representation across Rust, SQLite, and the agent marker store.
pub fn validate_command_step_key(step_key: &str) -> Result<(), &'static str> {
    if step_key.is_empty() || step_key.len() > 64 {
        return Err("command step_key must contain 1 to 64 ASCII characters");
    }
    let bytes = step_key.as_bytes();
    let is_edge = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if !is_edge(bytes[0]) || !is_edge(bytes[bytes.len() - 1]) || !bytes.iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
    }) {
        return Err("command step_key contains unsupported characters");
    }
    Ok(())
}

/// Original one-command-per-job-fence ID, retained for existing callers and
/// historical rows. New multi-step workflows must use `derive_step_command_id`.
pub fn derive_command_id(job_id: JobId, fencing_token: i64) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &NAMESPACE_AGENT_COMMAND,
        format!("{job_id}:{fencing_token}").as_bytes(),
    )
}

/// Stable effect identity for a specific step of a fenced job attempt.
/// `legacy` intentionally maps to the historical ID to preserve redelivery
/// and acknowledgement identity for commands already issued before P11.25.
pub fn derive_step_command_id(
    job_id: JobId,
    fencing_token: i64,
    step_key: &str,
) -> uuid::Uuid {
    if step_key == LEGACY_COMMAND_STEP_KEY {
        return derive_command_id(job_id, fencing_token);
    }
    uuid::Uuid::new_v5(
        &NAMESPACE_AGENT_COMMAND,
        format!("{job_id}:{fencing_token}:step:{step_key}").as_bytes(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct AgentCommand {
    pub id: uuid::Uuid,
    pub server_id: ServerId,
    pub job_id: JobId,
    pub fencing_token: i64,
    /// Stable step identity within one job/fencing epoch.
    #[serde(default = "legacy_command_step_key")]
    pub step_key: String,
    pub kind: String,
    pub params_json: String,
    pub state: AgentCommandState,
    pub created_at: Timestamp,
    pub dispatched_at: Option<Timestamp>,
    pub acked_at: Option<Timestamp>,
    pub error_class: Option<ErrorClass>,
    pub error: Option<String>,
    pub result_json: Option<String>,
}

fn legacy_command_step_key() -> String {
    LEGACY_COMMAND_STEP_KEY.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandAck {
    pub fencing_token: i64,
    pub state: AgentCommandState,
    pub error_class: Option<ErrorClass>,
    pub error: Option<String>,
    pub result: Option<serde_json::Value>,
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_ids_are_stable_and_isolated_by_step_and_fence() {
        let job_id = JobId::generate();
        let pull = derive_step_command_id(job_id, 7, "image-pull");
        let create = derive_step_command_id(job_id, 7, "container-create");
        let next_fence = derive_step_command_id(job_id, 8, "image-pull");
        assert_eq!(pull, derive_step_command_id(job_id, 7, "image-pull"));
        assert_ne!(pull, create);
        assert_ne!(pull, next_fence);
    }

    #[test]
    fn legacy_identity_remains_byte_for_byte_compatible() {
        let job_id = JobId::generate();
        assert_eq!(
            derive_step_command_id(job_id, 3, LEGACY_COMMAND_STEP_KEY),
            derive_command_id(job_id, 3),
        );
    }

    #[test]
    fn step_key_is_portable_and_bounded() {
        assert!(validate_command_step_key("container.create.v1").is_ok());
        assert!(validate_command_step_key("image-pull_01").is_ok());
        assert!(validate_command_step_key("").is_err());
        assert!(validate_command_step_key(&"a".repeat(65)).is_err());
        assert!(validate_command_step_key("Image-Pull").is_err());
        assert!(validate_command_step_key("pull/../etc").is_err());
        assert!(validate_command_step_key("step key").is_err());
    }
}
