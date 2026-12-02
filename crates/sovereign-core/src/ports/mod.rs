// The hexagonal ports. V0 ships only `StoragePort`; the other ports
// (Runtime, Proxy, Secrets, Backup, Audit, Observability, Agent,
// Policy) are added in their respective feature phases. Keeping them
// in one module so the use cases can `use sovereign_core::ports::*;`
// and pick up the full set as the workspace grows.

pub mod backup;
pub mod build;
pub mod certificates;
pub mod cloud;
pub mod jobs;
pub mod notifier;
pub mod proxy;
pub mod remote_proxy;
pub mod remote_proxy_activation;
pub mod remote_proxy_peer_identity;
pub mod remote_proxy_trust;
pub mod proxy_state;
pub mod runtime;
pub mod secrets;
pub mod storage;
pub mod system_service;
pub mod update;
pub use backup::BackupSink;
pub use build::{BuildEngineInfo, BuildEngineKind, BuildNetwork, BuildOutcome, BuildPort, BuildRequest, BuildResources, ImageDigest, SecretRef};
pub use certificates::{
    CertificateEvent, CertificateMaterial, CertificateStorePort, OperationStatus,
};
pub use cloud::{
    unknown_provider, CloudProvider, CreateVmRequest, VmInfo, VmPricing, VmState, SHORTHAND_AWS,
    SHORTHAND_AZURE, SHORTHAND_BARE, SHORTHAND_DO, SHORTHAND_GCP, SHORTHAND_HETZNER,
    SHORTHAND_LINODE, SHORTHAND_ORACLE,
};
pub use jobs::{Claim, Fenced, JobMetricsSnapshot, JobPort, JobProgressWriter, Settlement};
pub use notifier::{
    ChannelKind, ChannelRecord, NewChannel, NotifierPort, NotifyError, NotifyEvent, NotifySeverity,
};
pub use proxy::default_v0_host;
pub use proxy::{
    ensure_upstream_port_allowed, normalize_host, ensure_upstream_port_allowed_with_policy, DesiredRoute, RateLimit,
    PLATFORM_RESERVED_PORTS, ProxyPort, RemoteRouteCandidate, RemoteRouteConfigFormat,
    RemoteRouteRequest, RemoteUpstream,
    V0_DEFAULT_HOST_SUFFIX,
};
pub use proxy_state::{ProxyStatePort, RouteState};
pub use remote_proxy_activation::{
    authenticate_remote_proxy_activation, AuthenticatedRemoteProxyActivation,
    RemoteProxyActivationAction, RemoteProxyActivationAuthenticator,
    RemoteProxyActivationEnvelope, RemoteProxyActivationError,
    RemoteProxyActivationReplayPort, RemoteProxyActivationRequest,
    RemoteProxyActivationDispatchPort, RemoteProxyActivationDispatchResult,
    RemoteProxyActivationKeyMaterial, RemoteProxyActivationKeyProviderPort,
    RemoteProxyVerifiedPeer,
};
pub use remote_proxy_peer_identity::{
    RemoteProxyPeerCertificateRecord, RemoteProxyPeerCertificateRegistryPort,
};
pub use remote_proxy_trust::{
    RemoteProxyTrustGenerationPort, RemoteProxyTrustGenerationRecord,
};
pub use remote_proxy::{
    RemoteProxyJournalLease, RemoteProxyJournalPhase, RemoteProxyJournalPort,
    RemoteProxyCandidatePreflight, RemoteProxyCandidatePreflightPort,
    RemoteProxyJournalRecord, RemoteProxyLifecyclePort, RemoteProxyPreflightMethod,
    RemoteProxyReadback, RemoteProxyReceipt, RemoteProxyReceiptPhase, RemoteProxyTransaction,
    RemoteProxyEngineSnapshot, RemoteProxyEngineObservation, RemoteProxyEnginePort,
};
pub use runtime::{
    container_name, ContainerLifecycleState, ContainerObservation, HostPortBinding, ContainerSpec, ExecOptions,
    ExecResult, HealthResult, LogLine, LogOptions, LogStream, NativeUnitSpec, RuntimeEndpoint,
    RuntimePort, ServiceState, Stream, SystemdNativePort,
};
pub use secrets::SecretsPort;
pub use storage::{RouteInventoryRow, StoragePort};
pub use system_service::SystemServicePort;
pub use update::{
    ApplyPolicy, HostUpdatePolicy, MIN_CHECK_INTERVAL_SECS, PolicyViolation, Release, Sha256,
    UpdateChannel, UpdateError, UpdatePolicyPort, UpdatePort, UpdateRecord, Version,
};
