//! Cloud credential use cases (Phase 12.1).

use sha2::{Digest, Sha256};
use secrecy::SecretString;
use zeroize::Zeroizing;

use crate::domain::audit::kind;
use crate::domain::{AuditEvent, CloudCredential, Timestamp};
use crate::error::AppError;
use crate::ports::{SecretsPort, StoragePort};

/// Compute a display-safe credential fingerprint: 8-char sha256 prefix + "..." + last 4 chars of the token.
pub fn compute_fingerprint(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    let prefix = &hash[..8];
    let tail = if token.is_ascii() && token.len() >= 4 {
        &token[token.len() - 4..]
    } else {
        ""
    };
    if tail.is_empty() { format!("{prefix}...") } else { format!("{prefix}...{tail}") }
}

/// Store an encrypted cloud provider credential.
pub async fn set_credential<S: StoragePort + ?Sized, SEC: SecretsPort + ?Sized>(
    store: &S,
    secrets: &SEC,
    provider: &str,
    account: &str,
    raw_token: &str,
    actor: &str,
) -> Result<CloudCredential, AppError> {
    let provider = provider.trim().to_ascii_lowercase();
    if provider.is_empty() || provider.len() > 32
        || !provider.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || (index > 0 && matches!(byte, b'-' | b'_'))
        })
    {
        return Err(AppError::validation("cloud provider must be a valid lowercase provider shorthand"));
    }
    let account = account.trim();
    if account.len() > 64 || account.chars().any(char::is_control) {
        return Err(AppError::validation("cloud credential account label is invalid or too long"));
    }
    let trimmed = raw_token.trim();
    if trimmed.len() < 8 || !trimmed.is_ascii() {
        return Err(AppError::validation("cloud credential token must contain at least 8 ASCII characters"));
    }
    if actor.trim().is_empty() {
        return Err(AppError::validation("cloud credential actor cannot be empty"));
    }
    let ciphertext = secrets.encrypt(trimmed.as_bytes())?;
    let fingerprint = compute_fingerprint(trimmed);
    let now = Timestamp::now();

    let existing = store.get_cloud_credential(&provider, account).await?;
    let (id, created_at, rotated_at, created_by) = match existing {
        Some(prev) => (prev.id, prev.created_at, Some(now), prev.created_by),
        None => (uuid::Uuid::new_v4(), now, None, actor.to_string()),
    };

    let cred = CloudCredential {
        id,
        provider: provider.clone(),
        account: account.to_string(),
        ciphertext,
        fingerprint: fingerprint.clone(),
        created_at,
        rotated_at,
        created_by,
    };

    store.upsert_cloud_credential_audited(cred.clone(), AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::CLOUD_AUTH_SET,
            target: Some(format!("cloud:{}/{}", provider, account)),
            payload: serde_json::json!({
                "provider": provider,
                "account": account,
                "fingerprint": fingerprint,
                "rotated": rotated_at.is_some(),
            }),
            policy_decision: None,
        }).await?;

    Ok(cred)
}

/// Retrieve and decrypt a stored cloud provider credential token.
pub async fn get_credential_token<S: StoragePort + ?Sized, SEC: SecretsPort + ?Sized>(
    store: &S,
    secrets: &SEC,
    provider: &str,
    account: &str,
) -> Result<Option<SecretString>, AppError> {
    let provider = provider.trim().to_ascii_lowercase();
    let cred = match store.get_cloud_credential(&provider, account).await? {
        Some(c) => c,
        None => return Ok(None),
    };

    let plain = Zeroizing::new(secrets.decrypt(&cred.ciphertext)?);
    let token = std::str::from_utf8(&plain).map_err(|e| {
        AppError::internal(format!("decrypted cloud credential is not valid UTF-8: {e}"))
    })?;
    if token.trim().is_empty() {
        return Err(AppError::internal("decrypted cloud credential is empty"));
    }
    Ok(Some(SecretString::new(token.to_string().into_boxed_str())))
}

/// Retrieve the metadata/fingerprint of a stored cloud provider credential without exposing the plaintext token.
pub async fn show_credential<S: StoragePort + ?Sized>(
    store: &S,
    provider: &str,
    account: &str,
) -> Result<Option<CloudCredential>, AppError> {
    store.get_cloud_credential(&provider.trim().to_ascii_lowercase(), account).await
}

/// Clear a stored cloud provider credential.
pub async fn clear_credential<S: StoragePort + ?Sized>(
    store: &S,
    provider: &str,
    account: &str,
    actor: &str,
) -> Result<bool, AppError> {
    let provider = provider.trim().to_ascii_lowercase();
    store.delete_cloud_credential_audited(
        &provider,
        account.trim(),
        AuditEvent {
            id: None,
            ts: Timestamp::now(),
            actor: actor.to_string(),
            kind: kind::CLOUD_AUTH_CLEAR,
            target: Some(format!("cloud:{}/{}", provider, account.trim())),
            payload: serde_json::json!({
                "provider": provider,
                "account": account.trim(),
            }),
            policy_decision: None,
        },
    ).await
}

