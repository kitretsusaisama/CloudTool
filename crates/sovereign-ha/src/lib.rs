//! Sovereign high-availability control-plane and persistence primitives.
//!
//! P21 adds controlled node lifecycle operations, operation-scoped rqlite
//! persistence, offline SQLite migration, monotonic fencing, and encrypted
//! disaster recovery. It intentionally does not claim that the existing
//! broad SQLx `StoragePort` has been transparently replaced. Each domain
//! operation must be ported and qualified individually before cutover.

mod admin;
mod backup;
mod client;
mod config;
mod error;
mod fencing;
mod lifecycle;
mod migration;
mod storage;
mod topology;
mod transport;

pub use admin::{NodeProvisionSpec, RqliteAdminClient};
pub use backup::{RqliteBackupClient, RqliteRestoreClient};
pub use client::RqliteClient;
pub use config::{RqliteConfig, EXPECTED_VOTERS};
pub use error::HaError;
pub use fencing::{FencedEffectContext, FencingToken, RqliteFencingStore};
pub use lifecycle::{LifecycleEvent, LifecycleJournal, LifecycleOperation, LifecycleOperationWriter, LifecyclePhase};
pub use migration::{inspect_sqlite_freeze, prepare_sqlite_snapshot, thaw_sqlite_source, PreparedMigration, RqliteMigrationClient, SqliteSnapshotManifest};
pub use storage::{ApplyOnceOutcome, RqliteOperationStore};
pub use topology::{ClusterHealth, ClusterReport, RqliteNode};
pub use transport::ParameterizedStatement;
