use thiserror::Error;

/// Errors returned by Sovereign HA transport, lifecycle and persistence operations.
#[derive(Debug, Error)]
pub enum HaError {
    #[error("invalid HA configuration: {0}")]
    Configuration(String),
    #[error("rqlite authentication was rejected by seed {seed}")]
    AuthenticationRejected { seed: String },
    #[error("rqlite seed {seed} returned HTTP status {status}")]
    HttpStatus { seed: String, status: u16 },
    #[error("could not reach any configured rqlite seed ({attempts} attempts)")]
    NoReachableSeed { attempts: usize },
    #[error("rqlite response exceeded the {limit}-byte safety limit")]
    ResponseTooLarge { limit: usize },
    #[error("rqlite returned an invalid topology: {0}")]
    InvalidTopology(String),
    #[error("rqlite response could not be decoded as a node map")]
    InvalidResponse,
    #[error("rqlite TLS configuration is invalid: {0}")]
    Tls(String),
    #[error("rqlite operation `{operation}` may have committed; reconcile its durable operation ID before retrying")]
    UncertainCommit { operation: &'static str },
    #[error("rqlite operation was rejected: {0}")]
    OperationRejected(String),
    #[error("rqlite backup stream failed: {0}")]
    BackupStreamFailed(String),
    #[error("HA persistence or migration I/O failed: {0}")]
    Io(String),
    #[error("migration safety check failed: {0}")]
    Migration(String),
    #[error("HA lifecycle journal is invalid: {0}")]
    LifecycleJournal(String),
}
