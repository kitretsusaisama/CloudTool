// The domain types. Per `docs/architecture.md` §1, this module contains
// pure Rust types only — no I/O, no adapters. The only "external" types
// it uses are `serde_json::Value` (for the audit payload column) and
// `uuid::Uuid` (in the ID newtypes).
//
// The submodule was originally named `domain` (clashing with this
// parent module); it was renamed to `hostname` in the phase-0 close-out.
// The re-export keeps the public type name as `Domain`.

pub mod agent_command;
pub mod app;
pub mod app_metric;
pub mod app_runtime_config;
pub mod audit;
pub mod backup;
pub mod build_record;
pub mod cert_arbitration;
pub mod certificate;
pub mod cloud;
pub mod deployment;
pub mod event;
pub mod failure;
pub mod framework;
pub mod git_source;
pub mod hosting;
pub mod hostname;
pub mod id;
pub mod inbox;
pub mod job;
pub mod login_throttle;
pub mod outbox;
pub mod preview;
pub mod remote_deployment;
pub mod retention;
pub mod secret;
pub mod server;
pub mod service;
pub mod ssh_key;
pub mod timestamp;
pub mod user;

pub use agent_command::{
    agent_command_kind, derive_command_id, derive_step_command_id, validate_command_step_key,
    AgentCommand, AgentCommandState, CommandAck, LEGACY_COMMAND_STEP_KEY, NAMESPACE_AGENT_COMMAND,
};
pub use app::{
    App, AppEnv, AppKind, AppStatus, AppUpdate, DeployMode, NewApp, SourceConfig, DEFAULT_APP_PORT,
};
pub use app_metric::AppMetric;
pub use app_runtime_config::{
    AppRuntimeConfig, ByteSize, CpuQuota, EgressRule, MountSpec, NetworkPolicy, PortPolicy,
    UsernsMode, MIN_MEMORY_BYTES,
};
pub use audit::{kind, AuditEvent, AuditKind, AuditQuery};
pub use backup::{
    ArtifactKind, Backup, BackupArtifact, BackupManifest, BackupScope, BackupSet, BackupSetId,
    BackupSetState, BackupStatus, DataEpoch, ManifestArtifact, NewBackup,
};
pub use build_record::{BuildId, BuildRecord, BuildState, NewBuildRecord};
pub use cert_arbitration::{ArbitrationMode, arbitrate_challenge_mode};
pub use cloud::CloudCredential;
pub use certificate::{
    Certificate, CertificateStatus, ChallengeMethod, IssuerKind, NewCertificate,
};
pub use deployment::{
    DeployLease, Deployment, DeploymentEvent, DeploymentStatus, NewDeployment, Strategy,
    TriggeredBy,
};
pub use failure::{DeployStep, FailureCode, FailureReport};
pub use event::PlatformEvent;
pub use framework::{hints_for, AppResourceProfile, FrameworkFamily, FrameworkHints};
pub use git_source::GitSource;
pub use hosting::{ProxyEngine, ProxySnapshot, RouteObservation, TlsMode};
pub use hostname::{Domain, NewDomain, TlsStatus};
pub use inbox::{InboxEvent, InsertEventOutcome};
pub use id::{
    AppId, BackupArtifactId, BackupId, CertificateId, DeploymentId, DomainId, JobId, PreviewId, ScheduleId,
    SecretId, ServerId, SshKeyId, UserId,
};
pub use remote_deployment::{
    validate_new_saga, validate_new_step_receipt, AdvanceRemoteDeploymentSaga,
    NewRemoteDeploymentSaga, NewRemoteDeploymentStepReceipt, RemoteDeployRuntimePolicy,
    RemoteDeploySpec, RemoteDeploymentSaga, RemoteDeploymentSagaEvent,
    RemoteDeploymentStepReceipt, RemoteDeployPhase,
};
pub use preview::{
    preview_app_name, preview_hostname, PreviewEnvironment, PreviewPolicy, PreviewSource,
    PreviewStatus,
};
pub use outbox::{EnqueueOutcome, OutboxId, OutboxMessage, OutboxState, OutboxSubscription};
pub use job::{
    backoff_secs, kind as job_kind, BackupRestoreJobParams, BuildJobParams, CatchupPolicy,
    DeployJobParams, ErrorClass, Job, JobState, NewJob, NewSchedule, PreviewJobParams,
    RollbackJobParams, Schedule,
    ScheduleFire, SelfUpdateJobParams, JOB_STATES,
};
pub use login_throttle::LoginThrottleState;
pub use retention::{BackupRetentionPolicy, RetentionReport};
pub use secret::{NewSecret, Secret, SecretStatus};
pub use server::{
    credential_kind, NewServer, Server, ServerCredential, ServerRole, ServerStatus,
    PROTOCOL_VERSION,
};
pub use service::{
    ServiceAuditPayload, ServiceConfig, ServiceInstallResult, ServiceInstallSpec, ServiceKind,
    ServiceRemoveSpec, ServiceStatus,
};
pub use ssh_key::{JoinToken, NewSshKey, SshKey};
pub use timestamp::{from_rfc3339, Timestamp};
pub use user::{ApiToken, NewUser, User, UserRole};
