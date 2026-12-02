//! Private, mutually-authenticated transport for remote proxy activation.
//!
//! The server accepts exactly one length-prefixed JSON activation envelope per
//! TLS connection. It requires a client-auth verifier that makes client
//! authentication mandatory, disables TLS session resumption and early data,
//! obtains the proxy SPIFFE identity from a host trust/revocation resolver,
//! computes the leaf-certificate fingerprint itself, and only dispatches the
//! typed request after HMAC verification and durable nonce consumption.
//!
//! The registry-backed identity resolver parses the leaf X.509 URI SAN and
//! checks generation-bound enrollment/revocation. The host composition root
//! now builds the Rustls WebPKI verifier from an explicit root CA and CRL set,
//! persists a monotonic trust-generation high-water mark, and injects the
//! protected encrypted keyring provider. The listener accepts only TLS material
//! produced by that bounded trust-bundle builder.

mod composition;
mod key_store;
mod peer_identity;
mod trust;

pub use composition::{
    RemoteProxyActivationHostComposition,
    RemoteProxyActivationHostCompositionError,
    ACTIVATION_SERVER_PRIVATE_KEY_SECRET_NAME,
};
pub use trust::{build_client_certificate_verifier, canonical_trust_bundle_sha256, RemoteProxyActivationTrustBundle};
pub use key_store::{ActivationKeyStoreError, ProtectedFileActivationKeyProvider};
pub use peer_identity::RegistryBackedRemoteProxyMtlsPeerIdentityResolver;

use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, RwLock, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer},
        server::{danger::ClientCertVerifier, NoServerSessionStorage},
    },
    server::TlsAcceptor,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use sovereign_core::{
    error::AppError,
    ports::{
        RemoteProxyActivationAuthenticator, RemoteProxyActivationDispatchPort,
        RemoteProxyActivationDispatchResult, RemoteProxyActivationEnvelope,
        RemoteProxyActivationError, RemoteProxyActivationReplayPort,
        RemoteProxyVerifiedPeer, RemoteProxyTrustGenerationPort, RemoteProxyTrustGenerationRecord,
    },
};

const ALPN_PROTOCOL: &[u8] = b"sovereign-proxy-activation/1";
const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_CERTIFICATES: usize = 8;
const MAX_CERTIFICATE_BYTES: usize = 32 * 1024;
const MAX_CERTIFICATE_CHAIN_BYTES: usize = 128 * 1024;
const MIN_CONNECTIONS: usize = 1;
const MAX_CONNECTIONS: usize = 256;
const MIN_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DISPATCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Listener configuration. The address must be loopback, RFC1918, IPv4
/// link-local, IPv6 unique-local, or IPv6 link-local; public/unspecified
/// addresses are rejected.
#[derive(Debug, Clone)]
pub struct RemoteProxyActivationServerConfig {
    /// Private address on which the host activation RPC listener binds.
    pub bind_addr: SocketAddr,
    /// Maximum simultaneous handshakes and in-flight command handlers.
    pub max_in_flight: usize,
    /// Maximum framed JSON request body.
    pub max_frame_bytes: usize,
    /// Per-connection TLS handshake deadline.
    pub handshake_timeout: Duration,
    /// Bounded frame read and response write deadline.
    pub io_timeout: Duration,
    /// Maximum time spent in the durable host command handler.
    pub dispatch_timeout: Duration,
}

impl Default for RemoteProxyActivationServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 9448)),
            max_in_flight: 64,
            max_frame_bytes: MAX_FRAME_BYTES,
            handshake_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(5),
            dispatch_timeout: Duration::from_secs(30),
        }
    }
}

impl RemoteProxyActivationServerConfig {
    /// Validate listener isolation and resource bounds before opening a socket.
    pub fn validate(&self) -> Result<(), RemoteProxyActivationServerError> {
        if !is_private_bind_address(self.bind_addr.ip()) {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "activation listener must bind to a private or loopback address",
            ));
        }
        if !(MIN_CONNECTIONS..=MAX_CONNECTIONS).contains(&self.max_in_flight) {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "max_in_flight must be between 1 and 256",
            ));
        }
        if !(512..=MAX_FRAME_BYTES).contains(&self.max_frame_bytes) {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "max_frame_bytes must be between 512 bytes and 64 KiB",
            ));
        }
        if !(MIN_TIMEOUT..=MAX_IO_TIMEOUT).contains(&self.handshake_timeout)
            || !(MIN_TIMEOUT..=MAX_IO_TIMEOUT).contains(&self.io_timeout)
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "handshake and I/O timeouts must be between 100 ms and 15 seconds",
            ));
        }
        if !(MIN_TIMEOUT..=MAX_DISPATCH_TIMEOUT).contains(&self.dispatch_timeout) {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "dispatch timeout must be between 100 ms and 60 seconds",
            ));
        }
        Ok(())
    }
}

/// Host-specific resolver for a verified client certificate chain.
///
/// Rustls has already verified the certificate chain using the mandatory
/// `ClientCertVerifier` configured for the active trust generation. This port
/// must additionally extract exactly one `spiffe://sovereign/proxy/<uuid>`
/// URI SAN, check generation-bound host enrollment and consult current
/// revocation state. It is called once for every new RPC connection.
#[async_trait]
pub trait RemoteProxyMtlsPeerIdentityPort: Send + Sync {
    /// Return the exact authenticated URI SAN or reject the peer. Inputs are
    /// bounded DER certificates in leaf-first order; the fingerprint is
    /// computed by this crate from the exact leaf bytes.
    async fn verify_peer_identity(
        &self,
        certificate_chain_der: &[Vec<u8>],
        leaf_certificate_sha256: &str,
        trust_generation: u64,
        now_unix: i64,
    ) -> Result<String, AppError>;
}

/// TLS material for one monotonically increasing host trust generation.
pub struct RemoteProxyActivationTlsMaterial {
    trust_generation: u64,
    trust_bundle_sha256: String,
    client_certificate_verifier: Arc<dyn ClientCertVerifier>,
    server_certificate_chain: Vec<CertificateDer<'static>>,
    server_private_key: PrivateKeyDer<'static>,
    peer_identity: Arc<dyn RemoteProxyMtlsPeerIdentityPort>,
}

struct ActiveTlsGeneration {
    trust_generation: u64,
    acceptor: TlsAcceptor,
    peer_identity: Arc<dyn RemoteProxyMtlsPeerIdentityPort>,
}

impl RemoteProxyActivationTlsMaterial {
    fn build(self) -> Result<ActiveTlsGeneration, RemoteProxyActivationServerError> {
        if self.trust_generation == 0 || self.trust_generation > i64::MAX as u64 {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "trust generation must be a positive signed 64-bit integer",
            ));
        }
        if self.trust_bundle_sha256.len() != 64
            || !self.trust_bundle_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "trust bundle digest must be lowercase SHA-256 hex",
            ));
        }
        if !self.client_certificate_verifier.offer_client_auth()
            || !self.client_certificate_verifier.client_auth_mandatory()
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "TLS client certificate authentication must be mandatory",
            ));
        }
        if self.server_certificate_chain.is_empty()
            || self.server_certificate_chain.len() > MAX_CERTIFICATES
            || self.server_certificate_chain.iter().any(|certificate| {
                certificate.as_ref().is_empty() || certificate.as_ref().len() > MAX_CERTIFICATE_BYTES
            })
            || self.server_certificate_chain.iter().map(|certificate| certificate.as_ref().len()).sum::<usize>()
                > MAX_CERTIFICATE_CHAIN_BYTES
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "server certificate chain is empty or exceeds its bounded size",
            ));
        }

        let mut server_config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(self.client_certificate_verifier)
            .with_single_cert(self.server_certificate_chain, self.server_private_key)
            .map_err(RemoteProxyActivationServerError::TlsConfig)?;
        server_config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
        // Certificate revocation is checked on each new connection by the
        // host identity resolver. Disable all resumptions/tickets so a resumed
        // session cannot bypass a fresh client-certificate verification.
        server_config.session_storage = Arc::new(NoServerSessionStorage {});
        server_config.send_tls13_tickets = 0;
        server_config.max_early_data_size = 0;

        Ok(ActiveTlsGeneration {
            trust_generation: self.trust_generation,
            acceptor: TlsAcceptor::from(Arc::new(server_config)),
            peer_identity: self.peer_identity,
        })
    }
}

/// Failures that prevent the activation listener from safely accepting traffic.
#[derive(Debug, Error)]
pub enum RemoteProxyActivationServerError {
    /// Invalid address, TLS policy or resource limits.
    #[error("invalid remote proxy activation server configuration: {0}")]
    InvalidConfig(&'static str),
    /// Rustls rejected the server certificate/key configuration.
    #[error("remote proxy activation TLS configuration was rejected: {0}")]
    TlsConfig(#[source] rustls::Error),
    /// Durable trust-generation state could not be initialized or advanced.
    #[error("remote proxy activation durable trust state failed: {0}")]
    DurableTrust(#[from] AppError),
    /// Listener bind or accept failed.
    #[error("remote proxy activation listener I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// Private mTLS RPC listener. One request is processed per connection; the
/// listener has no HTTP parser, no keep-alive and no arbitrary upstream API.
pub struct RemoteProxyActivationServer {
    config: RemoteProxyActivationServerConfig,
    active_tls: RwLock<Option<ActiveTlsGeneration>>,
    highest_trust_generation: AtomicU64,
    tls_reload_lock: Mutex<()>,
    authenticator: Arc<RemoteProxyActivationAuthenticator>,
    replay: Arc<dyn RemoteProxyActivationReplayPort>,
    dispatcher: Arc<dyn RemoteProxyActivationDispatchPort>,
    in_flight: Arc<Semaphore>,
}

impl std::fmt::Debug for RemoteProxyActivationServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationServer")
            .field("config", &self.config)
            .field("in_flight_available", &self.in_flight.available_permits())
            .finish_non_exhaustive()
    }
}

impl RemoteProxyActivationServer {
    /// Construct a listener with a mandatory mTLS verifier, replay store and
    /// authenticated command dispatcher. No network socket is opened here.
    fn new(
        config: RemoteProxyActivationServerConfig,
        initial_generation: u64,
        active_tls: ActiveTlsGeneration,
        authenticator: Arc<RemoteProxyActivationAuthenticator>,
        replay: Arc<dyn RemoteProxyActivationReplayPort>,
        dispatcher: Arc<dyn RemoteProxyActivationDispatchPort>,
    ) -> Result<Self, RemoteProxyActivationServerError> {
        config.validate()?;
        if initial_generation == 0 || initial_generation > i64::MAX as u64
            || active_tls.trust_generation != initial_generation
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "initial TLS generation is invalid or inconsistent",
            ));
        }
        Ok(Self {
            in_flight: Arc::new(Semaphore::new(config.max_in_flight)),
            config,
            active_tls: RwLock::new(Some(active_tls)),
            highest_trust_generation: AtomicU64::new(initial_generation),
            tls_reload_lock: Mutex::new(()),
            authenticator,
            replay,
            dispatcher,
        })
    }

    /// Construct only when startup trust material matches the durable host
    /// high-water mark. On first boot this atomically records the generation;
    /// on later boots any older or same-generation/different-bundle material
    /// is rejected before a socket can be opened.
    pub(crate) async fn new_with_durable_trust_state(
        server_id: sovereign_core::domain::ServerId,
        config: RemoteProxyActivationServerConfig,
        tls_material: RemoteProxyActivationTlsMaterial,
        authenticator: Arc<RemoteProxyActivationAuthenticator>,
        replay: Arc<dyn RemoteProxyActivationReplayPort>,
        dispatcher: Arc<dyn RemoteProxyActivationDispatchPort>,
        trust_state: &dyn RemoteProxyTrustGenerationPort,
        actor: &str,
        now_unix: i64,
    ) -> Result<Self, RemoteProxyActivationServerError> {
        if now_unix <= 0 {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "trust activation timestamp must be positive",
            ));
        }
        config.validate()?;
        // Validate the complete TLS server certificate/key pair before the
        // durable trust high-water mark is initialized. A malformed keypair
        // must never consume the first trust generation.
        let initial_generation = tls_material.trust_generation;
        let trust_bundle_sha256 = tls_material.trust_bundle_sha256.clone();
        let active_tls = tls_material.build()?;
        let record = RemoteProxyTrustGenerationRecord {
            server_id,
            generation: initial_generation,
            bundle_sha256: trust_bundle_sha256,
            activated_at_unix: now_unix,
        };
        let persisted = trust_state
            .initialize_or_confirm_remote_proxy_trust_generation(&record, actor)
            .await?;
        if persisted.generation != record.generation
            || persisted.bundle_sha256 != record.bundle_sha256
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "startup TLS material differs from the durable trust generation",
            ));
        }
        Self::new(config, initial_generation, active_tls, authenticator, replay, dispatcher)
    }

    /// Activate server TLS material under the current trust generation or a
    /// strictly newer one. A same-generation replacement must preserve the
    /// exact CA/CRL digest; a newer generation advances the durable high-water
    /// mark with compare-and-swap. The candidate TLS configuration is fully
    /// built before durable state advances, avoiding generation consumption
    /// for an invalid certificate/key pair.
    pub(crate) async fn replace_tls_with_durable_trust_state(
        &self,
        server_id: sovereign_core::domain::ServerId,
        tls_material: RemoteProxyActivationTlsMaterial,
        trust_state: &dyn RemoteProxyTrustGenerationPort,
        actor: &str,
        now_unix: i64,
    ) -> Result<(), RemoteProxyActivationServerError> {
        let _reload_guard = self.tls_reload_lock.lock().await;
        if now_unix <= 0 {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "trust activation timestamp must be positive",
            ));
        }
        // Fully build the candidate before advancing durable state. Certificate
        // mismatch or invalid TLS config must not consume a trust generation.
        let next_generation = tls_material.trust_generation;
        let next_digest = tls_material.trust_bundle_sha256.clone();
        let replacement = tls_material.build()?;
        let current = trust_state
            .current_remote_proxy_trust_generation(server_id)
            .await?
            .ok_or(RemoteProxyActivationServerError::InvalidConfig(
                "durable trust generation has not been bootstrapped",
            ))?;
        let memory_generation = self.highest_trust_generation.load(Ordering::Acquire);
        if next_generation < current.generation
            || next_generation < memory_generation
        {
            return Err(RemoteProxyActivationServerError::InvalidConfig(
                "replacement trust generation would roll back the durable or in-memory high-water mark",
            ));
        }
        if next_generation == current.generation {
            if next_digest != current.bundle_sha256 {
                return Err(RemoteProxyActivationServerError::InvalidConfig(
                    "same trust generation cannot be reused with a different CA/CRL bundle",
                ));
            }
        } else {
            if current.generation != memory_generation {
                return Err(RemoteProxyActivationServerError::InvalidConfig(
                    "durable and in-memory trust generations diverged; operator reconciliation is required",
                ));
            }
            let next = RemoteProxyTrustGenerationRecord {
                server_id,
                generation: next_generation,
                bundle_sha256: next_digest.clone(),
                activated_at_unix: now_unix,
            };
            trust_state
                .advance_remote_proxy_trust_generation(current.generation, &next, actor)
                .await?;
        }

        // Swap the fully built generation under one write lease. There is no
        // intermediate accept window with a new durable generation but an old
        // in-memory verifier, and same-trust-generation server leaf rotation is
        // allowed when the CA/CRL digest is unchanged.
        let mut active_tls = self.active_tls.write().await;
        self.highest_trust_generation.store(next_generation, Ordering::Release);
        *active_tls = Some(replacement);
        Ok(())
    }

    /// Suspend TLS accepts immediately without resetting the highest accepted
    /// trust generation. A later re-enable must use the exact durable
    /// generation/digest or advance it; rollback remains forbidden.
    pub async fn suspend_tls(&self) {
        let _reload_guard = self.tls_reload_lock.lock().await;
        *self.active_tls.write().await = None;
    }

    /// Serve until cancellation. On shutdown, new accepts stop and in-flight
    /// connections drain under their individual handshake/I/O/dispatch limits.
    pub async fn serve(
        self: Arc<Self>,
        shutdown: CancellationToken,
    ) -> Result<(), RemoteProxyActivationServerError> {
        self.config.validate()?;
        let listener = TcpListener::bind(self.config.bind_addr).await?;
        let mut tasks = JoinSet::new();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                    if joined.is_err() {
                        tracing::warn!(target: "sovereign_proxy_activation", "activation connection task failed");
                    }
                }
                accepted = listener.accept() => {
                    let (stream, peer_addr) = accepted?;
                    let permit = match Arc::clone(&self.in_flight).try_acquire_owned() {
                        Ok(permit) => permit,
                        Err(_) => {
                            tracing::warn!(target: "sovereign_proxy_activation", "activation listener at in-flight limit");
                            drop(stream);
                            continue;
                        }
                    };
                    let server = Arc::clone(&self);
                    tasks.spawn(async move {
                        server.handle_connection(stream, peer_addr, permit).await;
                    });
                }
            }
        }

        while let Some(joined) = tasks.join_next().await {
            if joined.is_err() {
                tracing::warn!(target: "sovereign_proxy_activation", "activation connection task failed during drain");
            }
        }
        Ok(())
    }

    async fn handle_connection(
        self: Arc<Self>,
        stream: TcpStream,
        _peer_addr: SocketAddr,
        _permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        // Keep the active trust-generation read lease through authentication
        // and dispatch. A trust rotation/suspension takes the write lock, so it
        // linearizes either before this request (which is rejected) or after
        // this bounded one-request operation has completed.
        let active_tls_guard = self.active_tls.read().await;
        let Some(active_tls) = active_tls_guard.as_ref() else {
            return;
        };
        let _ = stream.set_nodelay(true);
        let handshake = timeout(self.config.handshake_timeout, active_tls.acceptor.accept(stream)).await;
        let mut tls = match handshake {
            Ok(Ok(tls)) => tls,
            _ => return,
        };
        if tls.get_ref().1.alpn_protocol() != Some(ALPN_PROTOCOL) {
            return;
        }

        let Some(certificate_chain) = tls.get_ref().1.peer_certificates() else {
            return;
        };
        if certificate_chain.is_empty() || certificate_chain.len() > MAX_CERTIFICATES {
            return;
        }
        let mut chain_der = Vec::with_capacity(certificate_chain.len());
        let mut total_certificate_bytes = 0usize;
        for certificate in certificate_chain {
            let bytes = certificate.as_ref();
            if bytes.is_empty() || bytes.len() > MAX_CERTIFICATE_BYTES {
                return;
            }
            total_certificate_bytes = match total_certificate_bytes.checked_add(bytes.len()) {
                Some(total) if total <= MAX_CERTIFICATE_CHAIN_BYTES => total,
                _ => return,
            };
            chain_der.push(bytes.to_vec());
        }
        let Some(leaf_der) = chain_der.first() else {
            return;
        };
        let leaf_fingerprint = hex::encode(Sha256::digest(leaf_der));
        let now_unix = match unix_now() {
            Ok(now) => now,
            Err(_) => return,
        };
        let identity_result = timeout(
            self.config.io_timeout,
            active_tls.peer_identity.verify_peer_identity(
                &chain_der,
                &leaf_fingerprint,
                active_tls.trust_generation,
                now_unix,
            ),
        ).await;
        let spiffe_id = match identity_result {
            Ok(Ok(identity)) => identity,
            _ => return,
        };
        let peer = match RemoteProxyVerifiedPeer::from_verified_mtls(spiffe_id, leaf_fingerprint) {
            Ok(peer) => peer,
            Err(_) => return,
        };

        let body = match read_frame(&mut tls, self.config.max_frame_bytes, self.config.io_timeout).await {
            Ok(body) => body,
            Err(_) => return,
        };
        let envelope: RemoteProxyActivationEnvelope = match serde_json::from_slice(&body) {
            Ok(envelope) => envelope,
            Err(_) => {
                let _ = write_rejection(&mut tls, None, "invalid_request", self.config.io_timeout).await;
                return;
            }
        };
        let request_id = envelope.request.request_id;
        let authentication = timeout(
            self.config.io_timeout,
            self.authenticator.authenticate_and_claim(
                envelope,
                peer,
                self.replay.as_ref(),
                now_unix,
            ),
        ).await;
        let activation = match authentication {
            Ok(Ok(activation)) => activation,
            Ok(Err(error)) => {
                let code = match error {
                    RemoteProxyActivationError::Replay => "replay_detected",
                    RemoteProxyActivationError::ReplayLedger(_) => "replay_store_unavailable",
                    RemoteProxyActivationError::Authentication | RemoteProxyActivationError::Invalid(_) => {
                        "authentication_failed"
                    }
                };
                let _ = write_rejection(&mut tls, Some(request_id), code, self.config.io_timeout).await;
                return;
            }
            Err(_) => {
                let _ = write_rejection(&mut tls, Some(request_id), "authentication_timeout", self.config.io_timeout).await;
                return;
            }
        };
        let validation_copy = activation.clone();
        let dispatch = timeout(self.config.dispatch_timeout, self.dispatcher.dispatch(activation)).await;
        let result = match dispatch {
            Ok(Ok(result)) if result.validate_for(&validation_copy).is_ok() => result,
            Ok(Ok(_)) => {
                let _ = write_rejection(&mut tls, Some(request_id), "invalid_dispatch_result", self.config.io_timeout).await;
                return;
            }
            Ok(Err(_)) => {
                let _ = write_rejection(&mut tls, Some(request_id), "dispatch_failed", self.config.io_timeout).await;
                return;
            }
            Err(_) => {
                let _ = write_rejection(&mut tls, Some(request_id), "dispatch_timeout", self.config.io_timeout).await;
                return;
            }
        };
        let response = ActivationWireResponse {
            schema_version: 1,
            request_id: Some(request_id),
            outcome: ActivationWireOutcome::Success { result },
        };
        let _ = write_json_frame(&mut tls, &response, self.config.io_timeout).await;
        let _ = timeout(self.config.io_timeout, tls.shutdown()).await;
    }
}

#[derive(Serialize)]
struct ActivationWireResponse {
    schema_version: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<Uuid>,
    outcome: ActivationWireOutcome,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ActivationWireOutcome {
    Success { result: RemoteProxyActivationDispatchResult },
    Rejected { code: &'static str },
}

async fn read_frame<S>(
    stream: &mut S,
    maximum: usize,
    io_timeout: Duration,
) -> Result<Vec<u8>, ()>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    timeout(io_timeout, stream.read_exact(&mut header)).await.map_err(|_| ())?.map_err(|_| ())?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > maximum || length > MAX_FRAME_BYTES {
        return Err(());
    }
    let mut body = vec![0u8; length];
    timeout(io_timeout, stream.read_exact(&mut body)).await.map_err(|_| ())?.map_err(|_| ())?;
    Ok(body)
}

async fn write_rejection<S>(
    stream: &mut S,
    request_id: Option<Uuid>,
    code: &'static str,
    io_timeout: Duration,
) -> Result<(), ()>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let response = ActivationWireResponse {
        schema_version: 1,
        request_id,
        outcome: ActivationWireOutcome::Rejected { code },
    };
    write_json_frame(stream, &response, io_timeout).await
}

async fn write_json_frame<S, T>(
    stream: &mut S,
    value: &T,
    io_timeout: Duration,
) -> Result<(), ()>
where
    S: tokio::io::AsyncWrite + Unpin,
    T: Serialize,
{
    let body = serde_json::to_vec(value).map_err(|_| ())?;
    if body.is_empty() || body.len() > MAX_FRAME_BYTES || body.len() > u32::MAX as usize {
        return Err(());
    }
    let header = (body.len() as u32).to_be_bytes();
    timeout(io_timeout, async {
        stream.write_all(&header).await?;
        stream.write_all(&body).await?;
        stream.flush().await
    }).await.map_err(|_| ())?.map_err(|_| ())
}

fn unix_now() -> Result<i64, ()> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| ())?.as_secs();
    i64::try_from(seconds).map_err(|_| ())
}

fn is_private_bind_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            address.is_private() || address.is_loopback() || address.is_link_local()
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            address.is_loopback()
                || (segments[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                || (segments[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_bind_policy_rejects_public_and_unspecified_addresses() {
        assert!(is_private_bind_address("127.0.0.1".parse().unwrap()));
        assert!(is_private_bind_address("10.12.0.4".parse().unwrap()));
        assert!(is_private_bind_address("172.20.1.2".parse().unwrap()));
        assert!(is_private_bind_address("192.168.10.20".parse().unwrap()));
        assert!(is_private_bind_address("fd12::1".parse().unwrap()));
        assert!(is_private_bind_address("fe80::1".parse().unwrap()));
        assert!(!is_private_bind_address("0.0.0.0".parse().unwrap()));
        assert!(!is_private_bind_address("8.8.8.8".parse().unwrap()));
        assert!(!is_private_bind_address("2001:4860:4860::8888".parse().unwrap()));
        assert!(!is_private_bind_address("::".parse().unwrap()));
    }

    #[test]
    fn listener_limits_have_hard_bounds() {
        let mut config = RemoteProxyActivationServerConfig::default();
        assert!(config.validate().is_ok());
        config.max_in_flight = MAX_CONNECTIONS + 1;
        assert!(config.validate().is_err());
        config.max_in_flight = 1;
        config.max_frame_bytes = MAX_FRAME_BYTES + 1;
        assert!(config.validate().is_err());
        config.max_frame_bytes = 512;
        config.dispatch_timeout = MAX_DISPATCH_TIMEOUT + Duration::from_millis(1);
        assert!(config.validate().is_err());
    }
}
