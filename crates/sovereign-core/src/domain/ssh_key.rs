//! SSH keypair records. The control plane generates a fresh Ed25519
//! keypair per server at `sovereign server add` time. The public key
//! is uploaded to the cloud (or written to authorized_keys on a bare
//! box); the private key stays on the control plane encrypted with
//! the master key. Join tokens for agent enrollment are signed by
//! these keys.

use super::id::SshKeyId;
use super::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct SshKey {
    pub id: SshKeyId,
    pub label: String,
    /// OpenSSH authorized_keys line (algorithm + base64 key + comment).
    pub public_key: String,
    /// SHA-256 of the raw public-key bytes, base64-padded. The agent
    /// presents this fingerprint in the `X-Sovereign-Agent-Key`
    /// header on every request.
    pub fingerprint: String,
    /// Private key bytes, encrypted with the master key. Zeroized on
    /// drop by the storage adapter.
    pub private_key: Vec<u8>,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
}

#[derive(Debug, Clone)]
pub struct NewSshKey {
    pub label: String,
    pub public_key: String,
    pub fingerprint: String,
    pub private_key: Vec<u8>,
}

/// One-time join token. The control plane issues this at
/// `sovereign server add` time; the agent pastes the token into
/// entered through the hidden `sovereign agent enroll --url <URL>` prompt
/// and the credential row is marked consumed atomically.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct JoinToken {
    pub token: String,
    pub server_id: crate::domain::ServerId,
    pub ssh_key_id: SshKeyId,
    pub expires_at: Timestamp,
    pub consumed_at: Option<Timestamp>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ssh_key_label() {
        let n = NewSshKey {
            label: "agent-1".to_string(),
            public_key: "ssh-ed25519 AAAA...".to_string(),
            fingerprint: "SHA256:abc".to_string(),
            private_key: vec![1, 2, 3],
        };
        assert_eq!(n.label, "agent-1");
        assert_eq!(n.private_key, vec![1, 2, 3]);
    }
}
