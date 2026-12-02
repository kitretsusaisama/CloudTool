// `Server` — a box in the fleet. V0 only has the control plane; the
// `agent` role lights up in V1.5. See `docs/architecture.md` §3.2.

use super::hosting::{ProxyEngine, TlsMode};
use super::id::ServerId;
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum ServerRole {
    /// The single V0 control plane.
    ControlPlane,
    /// A worker box that runs workloads (V1.5+).
    Agent,
    /// A canary box. During a canary deploy, the new image is
    /// sent to one Canary server; promoted to the rest of the
    /// fleet after N healthy minutes.
    Canary,
}

impl std::fmt::Display for ServerRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::ControlPlane => "control_plane",
            Self::Agent => "agent",
            Self::Canary => "canary",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum ServerStatus {
    /// Cloud VM is being created. No agent has enrolled yet.
    Provisioning,
    /// Heartbeats arriving; ready to receive deploys.
    Healthy,
    /// Heartbeat missed; deploys paused; alert raised.
    Unreachable,
    /// Operator initiated drain; deploys finished, no new
    /// traffic; safe to remove.
    Draining,
    /// Removed from active fleet; row kept for audit.
    Drained,
    /// Terminal. The row is kept for audit but the server is gone.
    Removed,
}

impl ServerStatus {
    pub fn can_transition_to(self, other: Self) -> bool {
        use ServerStatus::*;
        matches!(
            (self, other),
            (Provisioning, Healthy)
                | (Provisioning, Unreachable)
                | (Provisioning, Removed)
                | (Healthy, Unreachable)
                | (Healthy, Draining)
                | (Healthy, Drained)
                | (Unreachable, Healthy)
                | (Unreachable, Draining)
                | (Unreachable, Drained)
                | (Draining, Drained)
                | (Draining, Healthy)
                | (Drained, Healthy)
                | (Drained, Removed)
                | (Unreachable, Removed)
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Removed)
    }
}

impl std::fmt::Display for ServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Provisioning => "provisioning",
            Self::Healthy => "healthy",
            Self::Unreachable => "unreachable",
            Self::Draining => "draining",
            Self::Drained => "drained",
            Self::Removed => "removed",
        };
        f.write_str(s)
    }
}

pub const PROTOCOL_VERSION: u32 = 1;

pub mod credential_kind {
    pub const ENROLL: &str = "enroll";
    pub const AGENT: &str = "agent";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct ServerCredential {
    pub id: uuid::Uuid,
    pub server_id: ServerId,
    pub kind: String,
    pub secret_hash: String,
    pub created_at: Timestamp,
    pub expires_at: Option<Timestamp>,
    pub consumed_at: Option<Timestamp>,
    pub revoked_at: Option<Timestamp>,
    pub last_used_at: Option<Timestamp>,
    pub agent_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct Server {
    pub id: ServerId,
    pub hostname: String,
    pub role: ServerRole,
    pub api_url: String,
    pub status: ServerStatus,
    pub last_seen: Timestamp,
    pub cpu_cores: Option<i32>,
    pub mem_mb: Option<i32>,
    pub disk_gb: Option<i32>,
    pub joined_at: Timestamp,
    pub cloud_provider: Option<String>,
    pub cloud_region: Option<String>,
    pub cloud_instance_id: Option<String>,
    pub ssh_key_id: Option<String>,
    pub last_heartbeat_at: Option<Timestamp>,
    pub agent_version: Option<String>,
    /// Which public ingress engine this server runs. Defaults to
    /// `Caddy` on upgrade (old behavior preserved); changing it is an
    /// explicit audited operation, never a startup migration.
    pub proxy_engine: ProxyEngine,
    /// Who manages certificates for this server's public hostnames.
    /// Defaults to `CaddyNative` on upgrade; see `hosting::TlsMode`
    /// for the pairing invariant.
    pub tls_mode: TlsMode,
    /// Protocol version spoken by the server agent (11.1).
    pub protocol_version: u32,
}

#[derive(Debug, Clone)]
pub struct NewServer {
    pub id: Option<ServerId>,
    pub hostname: String,
    pub role: ServerRole,
    pub api_url: String,
    pub cpu_cores: Option<i32>,
    pub mem_mb: Option<i32>,
    pub disk_gb: Option<i32>,
    pub cloud_provider: Option<String>,
    pub cloud_region: Option<String>,
    pub cloud_instance_id: Option<String>,
    pub ssh_key_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_state_machine() {
        use ServerStatus::*;
        assert!(Healthy.can_transition_to(Unreachable));
        assert!(Healthy.can_transition_to(Drained));
        assert!(Unreachable.can_transition_to(Healthy));
        assert!(Drained.can_transition_to(Removed));
        assert!(!Removed.can_transition_to(Healthy));
        assert!(Removed.is_terminal());
    }
}
