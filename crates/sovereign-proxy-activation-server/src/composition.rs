//! Fail-closed host composition for the private proxy activation listener.
//!
//! This composition root wires the production WebPKI verifier, enrolled peer
//! registry, durable trust high-water mark, encrypted server TLS key secret,
//! protected activation HMAC keyring, replay ledger and authenticated
//! coordinator dispatcher. There is no static/default key path.

use std::{path::PathBuf, sync::Arc};

use tokio_rustls::rustls::pki_types::PrivateKeyDer;
use zeroize::Zeroizing;

use thiserror::Error;
use tokio_util::sync::CancellationToken;

use sovereign_core::{
    domain::{Secret, SecretId, SecretStatus, ServerId},
    error::AppError,
    ports::{
        RemoteProxyActivationAuthenticator, RemoteProxyActivationDispatchPort,
        RemoteProxyActivationReplayPort, RemoteProxyPeerCertificateRegistryPort,
        RemoteProxyTrustGenerationPort, RemoteProxyActivationKeyProviderPort, SecretsPort,
        StoragePort,
    },
};

/// Canonical name for the encrypted DER server private-key secret.
pub const ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME: &str =
    "sovereign.proxy.activation.server_private_key";
const MAX_TLS_PRIVATE_KEY_CIPHERTEXT_BYTES: usize = 256 * 1024;
const MAX_TLS_PRIVATE_KEY_DER_BYTES: usize = 64 * 1024;

use crate::{
    ProtectedFileActivationKeyProvider, RegistryBackedRemoteProxyMtlsPeerIdentityResolver,
    RemoteProxyActivationServer, RemoteProxyActivationServerConfig,
    RemoteProxyActivationServerError, RemoteProxyActivationTrustBundle,
};

/// Errors encountered while assembling the production activation host.
#[derive(Debug, Error)]
pub enum RemoteProxyActivationHostCompositionError {
    /// Protected keyring, trust or key provider validation failed.
    #[error(transparent)]
    App(#[from] AppError),
    /// The TLS listener rejected configuration or durable trust state.
    #[error(transparent)]
    Server(#[from] RemoteProxyActivationServerError),
}

/// Fully wired private mTLS activation host. The keyring provider remains
/// owned for the life of the listener so key rotation can be coordinated by
/// the host service without reconstructing a weaker authenticator.
pub struct RemoteProxyActivationHostComposition {
    server: Arc<RemoteProxyActivationServer>,
    key_provider: Arc<ProtectedFileActivationKeyProvider>,
    trust_state: Arc<dyn RemoteProxyTrustGenerationPort>,
    peer_registry: Arc<dyn RemoteProxyPeerCertificateRegistryPort>,
    storage: Arc<dyn StoragePort>,
    secrets: Arc<dyn SecretsPort>,
    server_key_secret_id: SecretId,
    server_id: ServerId,
    actor: String,
}

impl std::fmt::Debug for RemoteProxyActivationHostComposition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationHostComposition")
            .field("server", &self.server)
            .field("key_provider", &"[PROTECTED KEY PROVIDER]")
            .field("trust_state", &"[DURABLE TRUST STATE]")
            .field("peer_registry", &"[CERTIFICATE REGISTRY]")
            .field("server_id", &self.server_id)
            .finish_non_exhaustive()
    }
}

async fn load_server_private_key(
    storage: &dyn StoragePort,
    secrets: &dyn SecretsPort,
    secret_id: SecretId,
) -> Result<PrivateKeyDer<'static>, AppError> {
    if secret_id.is_nil() {
        return Err(AppError::validation("activation TLS private-key secret ID must be non-nil"));
    }
    let secret = storage
        .get_secret(secret_id)
        .await?
        .ok_or(AppError::NotFound("activation TLS server private-key secret"))?;
    validate_server_private_key_secret_metadata(&secret)?;
    // The encrypted blob is read from StoragePort, decrypted only through the
    // process' configured SecretsPort, and immediately placed in zeroizing
    // memory. Only DER PKCS#1/PKCS#8/SEC1 key encodings are accepted.
    let plaintext = Zeroizing::new(secrets.decrypt(&secret.ciphertext)?);
    if plaintext.is_empty() || plaintext.len() > MAX_TLS_PRIVATE_KEY_DER_BYTES {
        return Err(AppError::validation("activation TLS server private key DER size is outside policy"));
    }
    parse_server_private_key_der(plaintext.to_vec())
}

fn validate_server_private_key_secret_metadata(secret: &Secret) -> Result<(), AppError> {
    if secret.key != ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME
        || secret.status != SecretStatus::Active
        || secret.ciphertext.is_empty()
        || secret.ciphertext.len() > MAX_TLS_PRIVATE_KEY_CIPHERTEXT_BYTES
    {
        return Err(AppError::validation(
            "activation TLS server private-key secret is missing, inactive, misnamed or oversized",
        ));
    }
    Ok(())
}

fn parse_server_private_key_der(
    der: Vec<u8>,
) -> Result<PrivateKeyDer<'static>, AppError> {
    if der.is_empty() || der.len() > MAX_TLS_PRIVATE_KEY_DER_BYTES {
        return Err(AppError::validation("activation TLS server private key DER size is outside policy"));
    }
    PrivateKeyDer::try_from(der)
        .map_err(|_| AppError::validation("activation TLS server private key is not valid DER"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PRIVATE_KEY_DER: &[u8] =
        include_bytes!("../tests/fixtures/proxy-server-test-key.pkcs8.der");

    #[test]
    fn protected_server_key_der_parser_accepts_pkcs8_and_rejects_invalid_data() {
        let key = parse_server_private_key_der(TEST_PRIVATE_KEY_DER.to_vec()).unwrap();
        assert!(!key.secret_der().is_empty());
        assert!(parse_server_private_key_der(Vec::new()).is_err());
        assert!(parse_server_private_key_der(vec![0x30, 0x00]).is_err());
        assert!(parse_server_private_key_der(vec![0u8; MAX_TLS_PRIVATE_KEY_DER_BYTES + 1]).is_err());
    }

    #[test]
    fn server_key_secret_must_be_active_and_use_the_exact_name() {
        let mut secret = Secret {
            id: SecretId::generate(),
            app_id: sovereign_core::domain::AppId::generate(),
            key: ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME.to_owned(),
            ciphertext: vec![1, 2, 3],
            created_at: sovereign_core::domain::Timestamp::now(),
            rotated_at: None,
            version: 1,
            status: SecretStatus::Active,
        };
        assert!(validate_server_private_key_secret_metadata(&secret).is_ok());
        secret.status = SecretStatus::Rotating;
        assert!(validate_server_private_key_secret_metadata(&secret).is_err());
        secret.status = SecretStatus::Active;
        secret.key = "wrong-name".to_owned();
        assert!(validate_server_private_key_secret_metadata(&secret).is_err());
        secret.key = ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME.to_owned();
        secret.ciphertext.clear();
        assert!(validate_server_private_key_secret_metadata(&secret).is_err());
    }
}

impl RemoteProxyActivationHostComposition {
    /// Compose a production activation listener from durable host adapters.
    ///
    /// This function fails if the protected keyring is absent/unreadable, if
    /// the selected CA/CRL material is invalid or stale, or if the durable
    /// trust-generation record disagrees with the configured bundle. The
    /// caller supplies storage-backed ports and a dispatcher which must be
    /// connected to a journal/snapshot-backed host coordinator.
    #[allow(clippy::too_many_arguments)]
    pub async fn build(
        server_id: ServerId,
        config: RemoteProxyActivationServerConfig,
        trust_bundle: RemoteProxyActivationTrustBundle,
        keyring_path: impl Into<PathBuf>,
        secrets: Arc<dyn SecretsPort>,
        trust_state: Arc<dyn RemoteProxyTrustGenerationPort>,
        peer_registry: Arc<dyn RemoteProxyPeerCertificateRegistryPort>,
        storage: Arc<dyn StoragePort>,
        server_key_secret_id: SecretId,
        replay: Arc<dyn RemoteProxyActivationReplayPort>,
        dispatcher: Arc<dyn RemoteProxyActivationDispatchPort>,
        actor: impl Into<String>,
        now_unix: i64,
    ) -> Result<Self, RemoteProxyActivationHostCompositionError> {
        let actor = actor.into();
        if actor.trim().is_empty() || actor.len() > 256 || actor.chars().any(char::is_control) {
            return Err(AppError::validation("activation host composition actor is invalid").into());
        }
        if now_unix <= 0 {
            return Err(AppError::validation("activation host composition timestamp is invalid").into());
        }
        if server_id.is_nil() {
            return Err(AppError::validation("activation host composition server ID must be non-nil").into());
        }

        let key_provider = Arc::new(ProtectedFileActivationKeyProvider::new(keyring_path, Arc::clone(&secrets))?);
        // Force a protected-key read now, not on the first accepted request.
        // An uninitialized keyring therefore prevents the listener from being
        // composed or bound rather than producing late request failures.
        let current_key = key_provider.current_key()?;
        drop(current_key);
        let key_provider_port: Arc<dyn RemoteProxyActivationKeyProviderPort> = key_provider.clone();
        let authenticator = Arc::new(RemoteProxyActivationAuthenticator::with_key_provider(
            key_provider_port,
            120,
            30,
        )?);

        let server_private_key = load_server_private_key(
            storage.as_ref(),
            secrets.as_ref(),
            server_key_secret_id,
        ).await?;
        let peer_identity = Arc::new(RegistryBackedRemoteProxyMtlsPeerIdentityResolver::new(
            peer_registry.clone(),
        ));
        let tls_material = trust_bundle.into_tls_material(server_private_key, peer_identity)?;
        let server = Arc::new(RemoteProxyActivationServer::new_with_durable_trust_state(
            server_id,
            config,
            tls_material,
            authenticator,
            replay,
            dispatcher,
            trust_state.as_ref(),
            &actor,
            now_unix,
        ).await?);

        Ok(Self {
            server,
            key_provider,
            trust_state,
            peer_registry,
            storage,
            secrets,
            server_key_secret_id,
            server_id,
            actor,
        })
    }

    /// Clone the listener handle for service supervision.
    pub fn server(&self) -> Arc<RemoteProxyActivationServer> {
        Arc::clone(&self.server)
    }

    /// Borrow the protected key provider for an audited key-rotation control
    /// plane. Key material itself remains opaque and zeroizing.
    pub fn key_provider(&self) -> Arc<ProtectedFileActivationKeyProvider> {
        Arc::clone(&self.key_provider)
    }

    /// Replace trust material after the new client certificates have been
    /// enrolled for the target generation. The durable trust high-water mark
    /// is advanced before the listener resumes accepting TLS connections.
    pub async fn replace_trust_bundle(
        &self,
        trust_bundle: RemoteProxyActivationTrustBundle,
        now_unix: i64,
    ) -> Result<(), RemoteProxyActivationHostCompositionError> {
        let server_private_key = load_server_private_key(
            self.storage.as_ref(),
            self.secrets.as_ref(),
            self.server_key_secret_id,
        ).await?;
        let peer_identity = Arc::new(RegistryBackedRemoteProxyMtlsPeerIdentityResolver::new(
            Arc::clone(&self.peer_registry),
        ));
        let tls_material = trust_bundle.into_tls_material(server_private_key, peer_identity)?;
        self.server.replace_tls_with_durable_trust_state(
            self.server_id,
            tls_material,
            self.trust_state.as_ref(),
            &self.actor,
            now_unix,
        ).await?;
        Ok(())
    }

    /// Serve the private listener until cancellation and drain bounded
    /// in-flight work according to the listener configuration.
    pub async fn serve(
        self: Arc<Self>,
        shutdown: CancellationToken,
    ) -> Result<(), RemoteProxyActivationServerError> {
        self.server.clone().serve(shutdown).await
    }
}
