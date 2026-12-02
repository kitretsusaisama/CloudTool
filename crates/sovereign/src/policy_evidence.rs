//! Signed platform evidence consumed by P23 policy evaluation.
//!
//! The Rego engine never treats app.yaml or caller supplied booleans as proof
//! of infrastructure properties. Evidence is signed by an out-of-band Ed25519
//! key and bound to app, environment, resource, issue time and expiry.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;

const TRUST_KEY: &str = "/etc/sovereign/trust/policy-evidence-ed25519.pub";
const EVIDENCE_ROOT: &str = "/var/lib/sovereign/policy-evidence";
const MAX_ENVELOPE_BYTES: u64 = 128 * 1024;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_ENCRYPTION_TTL_SECS: i64 = 24 * 60 * 60;
const MAX_COST_TTL_SECS: i64 = 15 * 60;

#[derive(Debug, Clone)]
pub struct EncryptionEvidence {
    pub verified: bool,
    pub algorithm: String,
    pub source: String,
    pub key_reference_sha256: String,
    pub payload_sha256: String,
}

#[derive(Debug, Clone)]
pub struct CostEvidence {
    /// Egress is cumulative from period_start_unix through observed_at_unix.
    pub period_start_unix: i64,
    pub period_end_unix: i64,
    pub observed_at_unix: i64,
    pub observed_egress_bytes: u64,
    pub egress_budget_bytes: u64,
    pub instance_type: String,
    pub allowed_instance_types: Vec<String>,
    pub source: String,
    pub payload_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedEnvelope {
    payload_b64: String,
    signature_b64: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptionAttestation {
    pub schema_version: u32,
    pub kind: String,
    pub app_id: String,
    pub environment: String,
    pub resource_id: String,
    pub encryption_at_rest: bool,
    pub algorithm: String,
    pub key_reference_sha256: String,
    pub source: String,
    pub issued_at_unix: i64,
    pub expires_at_unix: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostAttestation {
    pub schema_version: u32,
    pub kind: String,
    pub app_id: String,
    pub environment: String,
    pub period_start_unix: i64,
    pub period_end_unix: i64,
    pub observed_at_unix: i64,
    pub observed_egress_bytes: u64,
    pub egress_budget_bytes: u64,
    pub instance_type: String,
    pub allowed_instance_types: Vec<String>,
    pub source: String,
    pub issued_at_unix: i64,
    pub expires_at_unix: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    #[error("evidence file is missing or not a trusted regular file")]
    UntrustedFile,
    #[error("evidence file exceeds the configured size limit")]
    TooLarge,
    #[error("evidence envelope or payload is malformed")]
    Malformed,
    #[error("evidence signature is invalid")]
    BadSignature,
    #[error("evidence is expired, future-dated, or has an excessive validity window")]
    InvalidTime,
    #[error("evidence does not match the requested app, environment, or resource")]
    ContextMismatch,
    #[error("evidence payload contains invalid or incomplete facts")]
    InvalidFacts,
    #[error("trusted evidence public key is unavailable or insecure")]
    MissingTrustKey,
}

pub fn load_encryption(
    app_id: &str,
    environment: &str,
    resource_id: &str,
) -> Result<EncryptionEvidence, EvidenceError> {
    validate_component(app_id)?;
    let path = Path::new(EVIDENCE_ROOT)
        .join("encryption")
        .join(format!("{app_id}.json"));
    let payload = read_verified_payload(&path)?;
    let attestation: EncryptionAttestation = serde_json::from_slice(&payload).map_err(|_| EvidenceError::Malformed)?;
    validate_common(
        attestation.schema_version,
        &attestation.kind,
        &attestation.app_id,
        &attestation.environment,
        app_id,
        environment,
        attestation.issued_at_unix,
        attestation.expires_at_unix,
        MAX_ENCRYPTION_TTL_SECS,
    )?;
    if attestation.resource_id != resource_id {
        return Err(EvidenceError::ContextMismatch);
    }
    if !valid_evidence_text(&attestation.algorithm, 128)
        || !valid_evidence_text(&attestation.source, 128)
        || attestation.key_reference_sha256.len() != 64
        || !attestation.key_reference_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(EvidenceError::InvalidFacts);
    }
    Ok(EncryptionEvidence {
        verified: attestation.encryption_at_rest,
        algorithm: attestation.algorithm,
        source: attestation.source,
        key_reference_sha256: attestation.key_reference_sha256.to_ascii_lowercase(),
        payload_sha256: sha256_hex(&payload),
    })
}

pub fn load_cost(app_id: &str, environment: &str) -> Result<CostEvidence, EvidenceError> {
    validate_component(app_id)?;
    let path = Path::new(EVIDENCE_ROOT)
        .join("cost")
        .join(format!("{app_id}.json"));
    let payload = read_verified_payload(&path)?;
    let attestation: CostAttestation = serde_json::from_slice(&payload).map_err(|_| EvidenceError::Malformed)?;
    validate_common(
        attestation.schema_version,
        &attestation.kind,
        &attestation.app_id,
        &attestation.environment,
        app_id,
        environment,
        attestation.issued_at_unix,
        attestation.expires_at_unix,
        MAX_COST_TTL_SECS,
    )?;
    validate_cost_window(
        attestation.period_start_unix,
        attestation.period_end_unix,
        attestation.observed_at_unix,
        attestation.issued_at_unix,
    )?;
    if !valid_evidence_text(&attestation.source, 128)
        || !valid_evidence_text(&attestation.instance_type, 128)
        || attestation.allowed_instance_types.is_empty()
        || attestation.allowed_instance_types.len() > 128
        || attestation.allowed_instance_types.iter().any(|s| !valid_evidence_text(s, 128))
    {
        return Err(EvidenceError::InvalidFacts);
    }
    Ok(CostEvidence {
        period_start_unix: attestation.period_start_unix,
        period_end_unix: attestation.period_end_unix,
        observed_at_unix: attestation.observed_at_unix,
        observed_egress_bytes: attestation.observed_egress_bytes,
        egress_budget_bytes: attestation.egress_budget_bytes,
        instance_type: attestation.instance_type,
        allowed_instance_types: attestation.allowed_instance_types,
        source: attestation.source,
        payload_sha256: sha256_hex(&payload),
    })
}

/// Verify an envelope in memory. Kept public for offline attestor tests and
/// fixture tooling; production callers use `load_*`, which applies filesystem
/// ownership and permission checks before reaching this function.
pub fn verify_envelope_bytes(envelope_bytes: &[u8], public_key_bytes: &[u8]) -> Result<Vec<u8>, EvidenceError> {
    if envelope_bytes.len() > MAX_ENVELOPE_BYTES as usize || public_key_bytes.len() != 32 {
        return Err(EvidenceError::TooLarge);
    }
    let envelope: SignedEnvelope = serde_json::from_slice(envelope_bytes).map_err(|_| EvidenceError::Malformed)?;
    let payload = BASE64.decode(envelope.payload_b64).map_err(|_| EvidenceError::Malformed)?;
    let signature = BASE64.decode(envelope.signature_b64).map_err(|_| EvidenceError::Malformed)?;
    if payload.is_empty() || payload.len() > MAX_PAYLOAD_BYTES || signature.len() != 64 {
        return Err(EvidenceError::TooLarge);
    }
    UnparsedPublicKey::new(&ED25519, public_key_bytes)
        .verify(&payload, &signature)
        .map_err(|_| EvidenceError::BadSignature)?;
    Ok(payload)
}

fn read_verified_payload(path: &Path) -> Result<Vec<u8>, EvidenceError> {
    let key_path = PathBuf::from(TRUST_KEY);
    if !trusted_rooted_file(&key_path, false) || !trusted_rooted_file(path, false) {
        return Err(EvidenceError::UntrustedFile);
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|_| EvidenceError::UntrustedFile)?;
    if metadata.len() == 0 || metadata.len() > MAX_ENVELOPE_BYTES {
        return Err(EvidenceError::TooLarge);
    }
    let envelope = std::fs::read(path).map_err(|_| EvidenceError::UntrustedFile)?;
    let key_text = std::fs::read(&key_path).map_err(|_| EvidenceError::MissingTrustKey)?;
    let public_key = if key_text.len() == 32 {
        key_text
    } else {
        let text = std::str::from_utf8(&key_text).map_err(|_| EvidenceError::MissingTrustKey)?;
        BASE64.decode(text.trim()).map_err(|_| EvidenceError::MissingTrustKey)?
    };
    verify_envelope_bytes(&envelope, &public_key)
}

fn validate_common(
    schema_version: u32,
    kind: &str,
    payload_app_id: &str,
    payload_environment: &str,
    expected_app_id: &str,
    expected_environment: &str,
    issued_at: i64,
    expires_at: i64,
    max_ttl: i64,
) -> Result<(), EvidenceError> {
    if schema_version != 1
        || kind != "sovereign.policy.evidence.v1"
        || payload_app_id != expected_app_id
        || payload_environment != expected_environment
    {
        return Err(EvidenceError::ContextMismatch);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|_| EvidenceError::InvalidTime)?.as_secs() as i64;
    if issued_at > now.saturating_add(30)
        || expires_at <= now
        || expires_at <= issued_at
        || expires_at - issued_at > max_ttl
    {
        return Err(EvidenceError::InvalidTime);
    }
    Ok(())
}

fn validate_cost_window(
    period_start: i64,
    period_end: i64,
    observed_at: i64,
    issued_at: i64,
) -> Result<(), EvidenceError> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|_| EvidenceError::InvalidTime)?.as_secs() as i64;
    const MAX_BILLING_PERIOD_SECS: i64 = 366 * 24 * 60 * 60;
    if period_start <= 0
        || period_end <= period_start
        || period_end.saturating_sub(period_start) > MAX_BILLING_PERIOD_SECS
        || observed_at < period_start
        || observed_at >= period_end
        || observed_at > now.saturating_add(30)
        || now.saturating_sub(observed_at) > MAX_COST_TTL_SECS
        || issued_at < observed_at
        || issued_at.saturating_sub(observed_at) > 30
        || period_start > now
        || period_end <= now
    {
        return Err(EvidenceError::InvalidTime);
    }
    Ok(())
}

fn valid_evidence_text(value: &str, max_len: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_len && !value.chars().any(char::is_control)
}

fn validate_component(value: &str) -> Result<(), EvidenceError> {
    if value.is_empty() || value.len() > 64 || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(EvidenceError::ContextMismatch);
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn trusted_rooted_file(path: &Path, executable: bool) -> bool {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir | Component::Prefix(_))) {
        return false;
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
        _ => return false,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 || (executable && metadata.mode() & 0o111 == 0) {
            return false;
        }
        let mut parent = path.parent();
        while let Some(directory) = parent {
            let dir_meta = match std::fs::symlink_metadata(directory) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => meta,
                _ => return false,
            };
            if dir_meta.uid() != 0 || dir_meta.mode() & 0o022 != 0 { return false; }
            parent = directory.parent();
        }
    }
    #[cfg(not(unix))]
    { let _ = (metadata, executable); }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn verifies_ed25519_signed_evidence_and_rejects_tampering() {
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        let payload = br#"{"schema_version":1,"kind":"sovereign.policy.evidence.v1"}"#;
        let signature = pair.sign(payload);
        let envelope = serde_json::json!({
            "payload_b64": STANDARD.encode(payload),
            "signature_b64": STANDARD.encode(signature.as_ref()),
        });
        let public = pair.public_key().as_ref();
        let verified = verify_envelope_bytes(&serde_json::to_vec(&envelope).unwrap(), public).unwrap();
        assert_eq!(verified, payload);
        let tampered = serde_json::json!({
            "payload_b64": STANDARD.encode(br#"{"schema_version":2}"#),
            "signature_b64": STANDARD.encode(signature.as_ref()),
        });
        assert!(matches!(verify_envelope_bytes(&serde_json::to_vec(&tampered).unwrap(), public), Err(EvidenceError::BadSignature)));
    }

    #[test]
    fn rejects_oversized_envelopes_and_non_32_byte_keys() {
        assert!(matches!(verify_envelope_bytes(&vec![0; MAX_ENVELOPE_BYTES as usize + 1], &[0; 32]), Err(EvidenceError::TooLarge)));
        assert!(matches!(verify_envelope_bytes(b"{}", &[0; 31]), Err(EvidenceError::TooLarge)));
    }

    #[test]
    fn cost_evidence_requires_current_observation_in_matching_active_billing_window() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!(validate_cost_window(now - 3600, now + 3600, now, now).is_ok());
        assert!(matches!(validate_cost_window(now - 3600, now + 3600, now - 901, now - 900), Err(EvidenceError::InvalidTime)));
        assert!(matches!(validate_cost_window(now - 3600, now - 1, now - 2, now - 1), Err(EvidenceError::InvalidTime)));
        assert!(matches!(validate_cost_window(now - 3600, now + 3600, now, now - 1), Err(EvidenceError::InvalidTime)));
    }

    #[test]
    fn evidence_text_rejects_control_characters_and_oversized_values() {
        assert!(valid_evidence_text("kms-prod", 128));
        assert!(!valid_evidence_text("kms\nprod", 128));
        assert!(!valid_evidence_text(&"x".repeat(129), 128));
    }

    #[test]
    fn release_identity_and_time_windows_are_bound() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!(validate_common(1, "sovereign.policy.evidence.v1", "app-1", "prod", "app-1", "prod", now, now + 300, MAX_COST_TTL_SECS).is_ok());
        assert!(matches!(validate_common(1, "sovereign.policy.evidence.v1", "app-2", "prod", "app-1", "prod", now, now + 300, MAX_COST_TTL_SECS), Err(EvidenceError::ContextMismatch)));
        assert!(matches!(validate_common(1, "sovereign.policy.evidence.v1", "app-1", "prod", "app-1", "prod", now - 600, now + 600, MAX_COST_TTL_SECS), Err(EvidenceError::InvalidTime)));
    }
}
