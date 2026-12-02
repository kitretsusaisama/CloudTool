// # sovereign-storage-sqlite
//
// **SQLite storage adapter for Sovereign.**
//
// Implements `StoragePort` against a single SQLite file. This is the
// default (and only V0) storage backend.
//
// ## Features
//
// - **7 core tables** — app, deployment, audit_event, secret, backup, domain, server
// - **Append-only audit** — UPDATE/DELETE rejected by SQLite triggers
// - **WAL mode** — concurrent reads during writes
// - **Forward-only migrations** — `sqlx::migrate!()` at startup
// - **Optimistic concurrency** — version column on mutable rows
//
// ## Quick Reference
//
// ```rust,no_run
// use sovereign_storage_sqlite::SqliteState;
//
// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
// let state = SqliteState::open(std::path::Path::new("/var/lib/sovereign/sovereign.db")).await?;
// # Ok(())
// # }
// ```
//
// ## Migrations
//
// | Migration | Description |
// |-----------|-------------|
// | 0001 | Core tables (app, deployment, audit_event, secret, backup, domain, server) |
// | 0002 | Audit triggers (reject_audit_mutation) |
// | 0003 | Service table |
// | 0004 | Auto-deploy fields |
// | 0005 | Partial unique index |
// | 0006 | Deploy mode |
// | 0007 | Source config |
// | 0008 | Native deploy mode |
// | 0009 | Auth credentials (password_hash, api_token, bootstrap_state) |
// | 0022 | app.port (per-app container port) |
// | 0023 | user OIDC columns + unique index |
// | 0024 | Per-app deploy lease (deploy_lease_triggered_by, deploy_lease_at) |
// | 0025 | server.proxy_engine / server.tls_mode hosting columns |
// | 0026 | certificate_assignments + certificate_operations inventory |
// | 0027 | proxy_route_state: durable desired-route generation for the reconciler |
// | 0028 | login_failure: durable login throttle ledger (B8) |
// | 0029 | job + schedule + event inbox/outbox: the orchestrator's durable state |

#![deny(unsafe_code)]
#![allow(missing_docs)]

use std::{path::Path, sync::Arc};
use std::time::Duration;

use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Pool, Row, Sqlite};
use tracing::{info, instrument};

use sovereign_core::domain::{
    ApiToken, App, AppId, AppKind, AppMetric, AppStatus, AppUpdate, AuditEvent, AuditQuery, Backup, BackupArtifact,
    BackupId, BackupSet, BackupSetState, BackupStatus, CloudCredential, DeployLease, Deployment, DeploymentEvent,
    DeploymentId, Domain, DomainId, FailureReport, JobId, LoginThrottleState, NewApp, NewBackup,
    NewDeployment, NewDomain, NewSecret, NewServer, NewSshKey, NewUser, PreviewEnvironment, PreviewId,
    PreviewPolicy, PreviewStatus, ProxyEngine, Secret, SecretId, SecretStatus, Server, ServerCredential,
    ServerId, ServerStatus, SshKey, SshKeyId, Timestamp, TlsMode, User, UserId, UserRole,
    AdvanceRemoteDeploymentSaga, NewRemoteDeploymentSaga, NewRemoteDeploymentStepReceipt,
    RemoteDeploymentSaga, RemoteDeploymentSagaEvent, RemoteDeploymentStepReceipt,
};
use sovereign_core::ports::{
    RemoteProxyJournalLease, RemoteProxyJournalPort, RemoteProxyJournalRecord,
    RemoteProxyReceipt, RemoteProxyTransaction, RemoteProxyTrustGenerationPort,
    RemoteProxyTrustGenerationRecord,
};
use sovereign_core::error::AppError;
use sovereign_core::ports::{RouteInventoryRow, StoragePort};

mod app;
mod app_metric;
mod audit;
mod backup;
mod certificate;
mod cloud;
mod deployment;
mod domain;
mod build_record;
mod event_inbox;
mod git_source;
mod jobs;
mod lease;
mod login_throttle;
mod migration_guard;
mod notifier;
mod outbox;
mod preview;
mod pre_migrate;
mod policy;
pub use policy::{CustomPolicyPackRecord, PolicyEvaluationEvidence, PolicyPackRecord};
mod remote_deployment_saga;
mod remote_proxy_journal;
mod remote_proxy_activation_replay;
mod remote_proxy_peer_identity;
mod remote_proxy_trust_generation;
mod proxy_state;
mod retention;
mod row;
mod secret;
mod server;
mod ssh_key;
mod update_policy;
mod user;
pub mod workload_registry;
pub mod host_registry;

/// Re-exports of the migration SQL for use in tests and the doctor check.
pub mod migrations {
    /// The 7-table initial schema (`migrations/0001_init.sql`).
    pub const INIT_SQL: &str = include_str!("../migrations/0001_init.sql");
    /// The append-only audit schema (`migrations/0002_audit.sql`).
    pub const AUDIT_SQL: &str = include_str!("../migrations/0002_audit.sql");
    /// The P11.28b durable remote-proxy operation journal.
    pub const REMOTE_PROXY_OPERATION_JOURNAL_SQL: &str = include_str!("../migrations/0054_remote_proxy_operation_journal.sql");
    /// The P11.28f durable activation request replay ledger.
    pub const REMOTE_PROXY_ACTIVATION_REPLAY_SQL: &str = include_str!("../migrations/0055_remote_proxy_activation_replay.sql");
    /// The P11.28h generation-bound proxy certificate registry.
    pub const REMOTE_PROXY_PEER_CERTIFICATE_REGISTRY_SQL: &str = include_str!("../migrations/0056_remote_proxy_peer_certificate_registry.sql");
    /// The P11.28i monotonic remote-proxy CA/CRL trust-generation record.
    pub const REMOTE_PROXY_TRUST_GENERATION_SQL: &str = include_str!("../migrations/0057_remote_proxy_trust_generation.sql");
}

/// The single state-mutation adapter. Owns the `sqlx::Pool<Sqlite>`
/// and runs migrations on first open.
/// How long SQLite waits for a **lock** on the database file.
///
/// A write that finds another connection holding the lock waits this
/// long before giving up.
pub const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the connection pool waits for a **connection slot**.
///
/// This **must** be longer than [`SQLITE_BUSY_TIMEOUT`], and the two
/// guard different things:
///
/// * the busy timeout is SQLite waiting for a *lock*;
/// * the acquire timeout is the pool waiting for a *connection slot*.
///
/// When both were 5 seconds they raced: under contention the pool
/// gave up at exactly the moment SQLite was still willing to wait,
/// and a transient lock surfaced as "pool timed out while waiting
/// for an open connection" — a failure that says nothing about the
/// database being broken, and that got harder to reproduce the busier
/// the machine got.
///
/// The pool must be the *last* to give up: SQLite's timeout comes
/// with a precise error message about what it was waiting for.
pub const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// How many extra attempts a write transaction gets when SQLite refuses to
/// *open* it because another writer is inside its transaction.
///
/// Bounded on purpose. `SQLITE_BUSY_TIMEOUT` already makes SQLite wait for
/// the lock; a begin() that fails after that is either a deadlock between
/// two writers or a wedged connection, and retrying forever turns a visible
/// outage into a silent hang. The engine's tick surfaces the error instead.
pub const WRITE_TX_BUSY_RETRIES: u32 = 3;

/// First wait of the busy-retry ladder, in milliseconds.
pub const WRITE_TX_BACKOFF_BASE_MS: u64 = 25;

/// Ceiling of the busy-retry ladder, in milliseconds.
///
/// Kept well under a tick so the worst case is "this tick did nothing", not
/// "the orchestrator stopped making progress".
pub const WRITE_TX_BACKOFF_MAX_MS: u64 = 400;

/// The pool options every connection uses.
///
/// One place, so the relationship between the two timeouts cannot
/// drift.
fn pool_options() -> SqlitePoolOptions {
    SqlitePoolOptions::new().acquire_timeout(POOL_ACQUIRE_TIMEOUT)
}

#[derive(Debug, Clone)]
pub struct SqliteState {
    pool: Pool<Sqlite>,
    pub(crate) max_live_jobs: i64,
    // Held for the complete lifetime of every clone, preventing the HA
    // migration tool from snapshotting while a local state handle is active.
    _migration_lease: Option<Arc<migration_guard::SqliteMigrationLease>>,
}

fn configured_max_live_jobs() -> Result<i64, AppError> {
    let raw = std::env::var("SOVEREIGN_MAX_LIVE_JOBS").unwrap_or_else(|_| "1000".to_string());
    let value = raw.parse::<i64>().map_err(|_| {
        AppError::Validation(format!("SOVEREIGN_MAX_LIVE_JOBS must be a positive integer, got `{raw}`"))
    })?;
    if !(1..=1_000_000).contains(&value) {
        return Err(AppError::Validation(format!(
            "SOVEREIGN_MAX_LIVE_JOBS must be between 1 and 1000000, got {value}"
        )));
    }
    Ok(value)
}

/// Read-only SQLite file and page accounting used by `sovereign db size`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SqliteDbFootprint {
    pub main_file_bytes: u64,
    pub wal_file_bytes: u64,
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    /// SQLite's PRAGMA value: negative values specify a KiB budget, not pages.
    pub cache_size_pragma: i64,
    pub temp_store: i64,
    pub wal_autocheckpoint_pages: i64,
    pub journal_mode: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SqliteDbSize {
    pub main_file_bytes: u64,
    pub wal_file_bytes: u64,
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    pub database_pages_bytes: u64,
    pub freelist_bytes: u64,
    /// Raw PRAGMA cache_size; negative values are a KiB budget.
    pub cache_size_pragma: i64,
    pub temp_store: i64,
    pub wal_autocheckpoint_pages: i64,
    pub journal_mode: String,
    pub top_tables: Vec<SqliteTableSize>,
}

/// Row-count proxy for the largest tables. SQLite's optional `dbstat`
/// extension is intentionally not required by this operational report.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SqliteTableSize {
    pub table: String,
    pub rows: u64,
}

impl SqliteState {
    /// Open (and migrate) a SQLite file at `path`. Creates the parent
    /// directory if it does not exist. Returns `AppError::Storage` on
    /// any failure.
    #[instrument(skip_all, fields(path = %path.as_ref().display()))]
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, AppError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AppError::Storage(format!("cannot create data dir {}: {e}", parent.display()))
                })?;
            }
        }

        let migration_lease = migration_guard::acquire_shared_migration_lease(path)
            .map_err(|error| AppError::Storage(format!("SQLite HA migration guard: {error}")))?;

        // The journal mode is **persisted in the file header**, so a
        // database this crate has already opened is already in WAL
        // mode — and asking for it again is *not* a no-op.
        //
        // `PRAGMA journal_mode = WAL` needs a lock that cannot be
        // granted by waiting, and SQLite's busy handler is **not
        // invoked** for a journal-mode change. So when a second pool
        // opens a file the first one still has open, the pragma fails
        // immediately with "database is locked" — no amount of
        // waiting helps, because waiting is exactly what the pragma
        // refuses to do.
        //
        // So only ask for WAL when we are the ones creating the
        // file. An existing database keeps the mode it has, which is
        // also the right thing to do with a database we did not
        // create.
        let already_initialised = path.exists()
            && std::fs::metadata(path)
                .map(|m| m.len() > 0)
                .unwrap_or(false);

        let mut connect = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .foreign_keys(true)
            .pragma("cache_size", "-16000")
            .pragma("temp_store", "MEMORY")
            .pragma("wal_autocheckpoint", "4000");
        if !already_initialised {
            connect = connect.journal_mode(SqliteJournalMode::Wal);
        }

        let pool = pool_options()
            .max_connections(1) // SQLite single-writer
            .min_connections(1)
            .connect_with(connect)
            .await
            .map_err(|e| AppError::Storage(format!("connect: {e}")))?;

        // This check must happen before sqlx::migrate! is allowed to touch
        // an existing schema. A verified snapshot is the recovery boundary
        // for manual package/binary upgrades as well as `update apply`.
        pre_migrate::snapshot_if_needed(&pool, path).await?;
        let mut state = Self::from_pool(pool).await?;
        state._migration_lease = Some(Arc::new(migration_lease));
        if let Err(error) = pre_migrate::prune_snapshots(path, 2) {
            tracing::warn!(path = %path.display(), %error, "could not prune old pre-migration snapshots");
        }
        Ok(state)
    }

    /// Open an existing SQLite database without running migrations.
    ///
    /// This is for operational tools (for example the P13 soak scenario
    /// driver) that must read and mutate application rows while proving that
    /// the schema version does not change. It refuses missing/empty files and
    /// never creates parent directories or a database file.
    pub async fn open_existing(path: impl AsRef<Path>) -> Result<Self, AppError> {
        let path = path.as_ref();
        if !path.is_file()
            || std::fs::metadata(path)
                .map(|metadata| metadata.len() == 0)
                .unwrap_or(true)
        {
            return Err(AppError::Storage(format!(
                "existing SQLite database is required: {}",
                path.display()
            )));
        }

        let migration_lease = migration_guard::acquire_shared_migration_lease(path)
            .map_err(|error| AppError::Storage(format!("SQLite HA migration guard: {error}")))?;
        let connect = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .foreign_keys(true)
            .pragma("cache_size", "-16000")
            .pragma("temp_store", "MEMORY")
            .pragma("wal_autocheckpoint", "4000");
        let pool = pool_options()
            .max_connections(1)
            .min_connections(1)
            .connect_with(connect)
            .await
            .map_err(|e| AppError::Storage(format!("open existing database: {e}")))?;

        Ok(Self {
            pool,
            max_live_jobs: configured_max_live_jobs()?,
            _migration_lease: Some(Arc::new(migration_lease)),
        })
    }

    /// Open an in-memory database (`:memory:` with a shared cache so
    /// the pool can open multiple connections to the same DB). Used by
    /// tests and the `sovereign doctor` Level 1 sanity check.
    #[instrument(skip_all)]
    pub async fn open_in_memory() -> Result<Self, AppError> {
        // `file::memory:?cache=shared` is the URI form required for an
        // in-memory DB to be visible to multiple connections. Plain
        // `:memory:` is private to the first connection that opens it.
        let connect = SqliteConnectOptions::new()
            .filename("file::memory:?cache=shared")
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .foreign_keys(true)
            .pragma("cache_size", "-16000")
            .pragma("temp_store", "MEMORY")
            .pragma("wal_autocheckpoint", "4000");

        let pool = pool_options()
            .max_connections(4)
            .min_connections(1)
            .connect_with(connect)
            .await
            .map_err(|e| AppError::Storage(format!("connect (memory): {e}")))?;

        Self::from_pool(pool).await
    }

    /// Open a uniquely-named in-memory database. The `name` is included
    /// in the SQLite shared-cache key, so two calls with different
    /// names get completely independent databases. Used by tests that
    /// need full isolation.
    #[instrument(skip_all, fields(name = %name))]
    pub async fn open_in_memory_named(name: &str) -> Result<Self, AppError> {
        let filename = format!("file:{name}:?mode=memory&cache=shared");
        let connect = SqliteConnectOptions::new()
            .filename(&filename)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .foreign_keys(true)
            .pragma("cache_size", "-16000")
            .pragma("temp_store", "MEMORY")
            .pragma("wal_autocheckpoint", "4000");

        let pool = pool_options()
            .max_connections(4)
            .min_connections(1)
            .connect_with(connect)
            .await
            .map_err(|e| AppError::Storage(format!("connect (memory:{name}): {e}")))?;

        Self::from_pool(pool).await
    }

    /// Adopt an already-constructed pool and run migrations. Useful for
    /// tests that want to seed data first.
    ///
    /// This constructor cannot identify or lock the pool's underlying file.
    /// It therefore does not participate in the P21 cross-process migration
    /// freeze. Do not use it with a production file-backed pool; production
    /// paths must use `open` or `open_existing` so the shared lease is held.
    pub async fn from_pool(pool: Pool<Sqlite>) -> Result<Self, AppError> {
        let max_live_jobs = configured_max_live_jobs()?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|e| AppError::Storage(format!("migrate: {e}")))?;
        if let Err(error) = sqlx::query("PRAGMA optimize").execute(&pool).await {
            tracing::debug!(%error, "PRAGMA optimize after migrations was unavailable");
        }
        info!(max_live_jobs, "sqlite state opened and migrated");
        Ok(Self { pool, max_live_jobs, _migration_lease: None })
    }

    /// Borrow the underlying pool. For tests and the doctor check only.
    pub fn pool(&self) -> &Pool<Sqlite> {
        &self.pool
    }

    /// Best-effort statistics refresh before closing the pool. SQLite's
    /// optimizer statistics are useful after schema changes and workload
    /// churn, but optimize/close must never mask the daemon's shutdown path.
    pub async fn optimize_and_close(&self) {
        if let Err(error) = sqlx::query("PRAGMA optimize").execute(&self.pool).await {
            tracing::debug!(%error, "PRAGMA optimize during SQLite shutdown was unavailable");
        }
        if let Err(error) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").fetch_all(&self.pool).await {
            tracing::debug!(%error, "WAL checkpoint during SQLite shutdown was unavailable");
        }
        self.pool.close().await;
    }

    /// Return file, WAL and page accounting plus the ten highest row-count
    /// tables. The query is read-only; all table identifiers are obtained
    /// from sqlite_master and quoted before use.
    pub async fn db_size(&self, path: &Path) -> Result<SqliteDbSize, AppError> {
        let main_file_bytes = std::fs::metadata(path)
            .map_err(|e| AppError::Storage(format!("stat database {}: {e}", path.display())))?
            .len();
        let wal_path = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let wal_file_bytes = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let page_size = pragma_i64(&self.pool, "page_size").await? as u64;
        let page_count = pragma_i64(&self.pool, "page_count").await? as u64;
        let freelist_count = pragma_i64(&self.pool, "freelist_count").await? as u64;
        let cache_size_pragma = pragma_i64(&self.pool, "cache_size").await?;
        let temp_store = pragma_i64(&self.pool, "temp_store").await?;
        let wal_autocheckpoint_pages = pragma_i64(&self.pool, "wal_autocheckpoint").await?;
        let journal_mode = sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&self.pool).await
            .map_err(|e| AppError::Storage(format!("read journal_mode: {e}")))?;
        let tables = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        ).fetch_all(&self.pool).await
            .map_err(|e| AppError::Storage(format!("list SQLite tables: {e}")))?;
        let mut top_tables = Vec::with_capacity(tables.len());
        for table in tables {
            // The name came from sqlite_master; quoting and doubling embedded
            // quotes still prevents it from becoming executable SQL syntax.
            let quoted = format!("\"{}\"", table.replace('\"', "\"\""));
            let query = format!("SELECT COUNT(*) FROM {quoted}");
            let rows = sqlx::query_scalar::<_, i64>(&query).fetch_one(&self.pool).await
                .map_err(|e| AppError::Storage(format!("count rows in SQLite table {table}: {e}")))?;
            top_tables.push(SqliteTableSize { table, rows: rows.max(0) as u64 });
        }
        top_tables.sort_by(|a, b| b.rows.cmp(&a.rows).then_with(|| a.table.cmp(&b.table)));
        top_tables.truncate(10);
        Ok(SqliteDbSize {
            main_file_bytes,
            wal_file_bytes,
            page_size,
            page_count,
            freelist_count,
            database_pages_bytes: page_size.saturating_mul(page_count),
            freelist_bytes: page_size.saturating_mul(freelist_count),
            cache_size_pragma,
            temp_store,
            wal_autocheckpoint_pages,
            journal_mode,
            top_tables,
        })
    }

    /// Cheap operator-facing database footprint. This deliberately avoids
    /// scanning every table with COUNT(*), so `doctor` remains inexpensive on
    /// a large append-only audit ledger.
    pub async fn db_footprint(&self, path: &Path) -> Result<SqliteDbFootprint, AppError> {
        let main_file_bytes = std::fs::metadata(path)
            .map_err(|e| AppError::Storage(format!("stat database {}: {e}", path.display())))?
            .len();
        let wal_path = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let wal_file_bytes = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let page_size = pragma_i64(&self.pool, "page_size").await?.max(0) as u64;
        let page_count = pragma_i64(&self.pool, "page_count").await?.max(0) as u64;
        let freelist_count = pragma_i64(&self.pool, "freelist_count").await?.max(0) as u64;
        let cache_size_pragma = pragma_i64(&self.pool, "cache_size").await?;
        let temp_store = pragma_i64(&self.pool, "temp_store").await?;
        let wal_autocheckpoint_pages = pragma_i64(&self.pool, "wal_autocheckpoint").await?;
        let journal_mode = sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&self.pool).await
            .map_err(|e| AppError::Storage(format!("read journal_mode: {e}")))?;
        Ok(SqliteDbFootprint {
            main_file_bytes, wal_file_bytes, page_size, page_count, freelist_count,
            cache_size_pragma, temp_store, wal_autocheckpoint_pages, journal_mode,
        })
    }

    /// Cheap file/page gauges for the daemon's periodic Prometheus refresh.
    /// Unlike `db_size`, this intentionally avoids per-table COUNT(*) scans.
    pub async fn db_size_metric_values(&self, path: &Path) -> Result<(u64, u64, u64), AppError> {
        let main_bytes = std::fs::metadata(path)
            .map_err(|e| AppError::Storage(format!("stat database {}: {e}", path.display())))?
            .len();
        let wal_path = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let wal_bytes = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let page_size = pragma_i64(&self.pool, "page_size").await?.max(0) as u64;
        let freelist = pragma_i64(&self.pool, "freelist_count").await?.max(0) as u64;
        Ok((main_bytes, wal_bytes, page_size.saturating_mul(freelist)))
    }

    /// Capture table row counts for an exact before/after compaction check.
    pub async fn table_row_counts(&self) -> Result<std::collections::BTreeMap<String, u64>, AppError> {
        let tables = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        ).fetch_all(&self.pool).await?;
        let mut result = std::collections::BTreeMap::new();
        for table in tables {
            let quoted = format!("\"{}\"", table.replace('\"', "\"\""));
            let query = format!("SELECT COUNT(*) FROM {quoted}");
            let count = sqlx::query_scalar::<_, i64>(&query).fetch_one(&self.pool).await?;
            result.insert(table, count.max(0) as u64);
        }
        Ok(result)
    }

    /// SQLite integrity_check must return exactly `ok` for a compacted copy.
    pub async fn integrity_check(&self) -> Result<String, AppError> {
        let rows = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
            .fetch_all(&self.pool).await?;
        Ok(rows.join("\n"))
    }

    /// Count foreign-key violations in the current database.
    pub async fn foreign_key_violation_count(&self) -> Result<u64, AppError> {
        let rows = sqlx::query("PRAGMA foreign_key_check").fetch_all(&self.pool).await?;
        Ok(rows.len() as u64)
    }

    /// Enable persistent WAL mode on an offline candidate database before
    /// publishing it as the live database.
    pub async fn ensure_wal_mode(&self) -> Result<(), AppError> {
        let mode = sqlx::query_scalar::<_, String>("PRAGMA journal_mode=WAL")
            .fetch_one(&self.pool).await
            .map_err(|e| AppError::Storage(format!("enable WAL journal mode: {e}")))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(AppError::Storage(format!("SQLite refused WAL mode (reported {mode})")));
        }
        Ok(())
    }

    /// Returns `true` iff WAL mode is currently active on the connection.
    pub async fn is_wal(&self) -> Result<bool, AppError> {
        let row: (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::from)?;
        Ok(row.0.eq_ignore_ascii_case("wal"))
    }
}

async fn pragma_i64(pool: &Pool<Sqlite>, name: &str) -> Result<i64, AppError> {
    // Only a closed, internal set of names is passed by db_size.
    let sql = format!("PRAGMA {name}");
    sqlx::query_scalar::<_, i64>(&sql).fetch_one(pool).await
        .map_err(|e| AppError::Storage(format!("read {name}: {e}")))
}

#[async_trait]
impl StoragePort for SqliteState {
    #[instrument(skip(self))]
    async fn schema_version(&self) -> Result<Option<i64>, AppError> {
        // `sqlx::migrate!` tracks applied migrations in its own
        // `_sqlx_migrations` table — it does not bump `PRAGMA
        // user_version`. Read the max version from the bookkeeping
        // table; return `None` if migrations have not run yet (the
        // table does not exist before the first migrate).
        let exists: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = '_sqlx_migrations'",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(AppError::from)?;
        if exists.0 == 0 {
            return Ok(None);
        }
        let row: (i64,) = sqlx::query_as("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::from)?;
        Ok(Some(row.0))
    }

    #[instrument(skip(self))]
    async fn core_tables(&self) -> Result<Vec<String>, AppError> {
        // Exclude the `_sqlx_migrations` bookkeeping table; that one
        // belongs to sqlx, not to our domain schema.
        let rows = sqlx::query(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
               AND name != '_sqlx_migrations' \
             ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::from)?;
        Ok(rows.into_iter().map(|r| r.get::<String, _>(0)).collect())
    }

    async fn get_app(&self, id: AppId) -> Result<Option<App>, AppError> {
        row::select_app_by_id(&self.pool, id).await
    }

    async fn get_app_by_name(&self, name: &str) -> Result<Option<App>, AppError> {
        row::select_app_by_name(&self.pool, name).await
    }

    async fn list_apps(&self, owner: Option<&str>) -> Result<Vec<App>, AppError> {
        match owner {
            Some(o) => row::select_apps_by_owner(&self.pool, o).await,
            None => row::select_all_apps(&self.pool).await,
        }
    }

    async fn create_app(&self, new: NewApp, actor: &str) -> Result<App, AppError> {
        app::create(&self.pool, new, actor).await
    }

    async fn update_app(
        &self,
        id: AppId,
        update: AppUpdate,
        expected_version: i64,
        actor: &str,
    ) -> Result<App, AppError> {
        app::update(&self.pool, id, update, expected_version, actor).await
    }

    async fn archive_app(
        &self,
        id: AppId,
        expected_version: i64,
        actor: &str,
    ) -> Result<App, AppError> {
        app::archive(&self.pool, id, expected_version, actor).await
    }

    async fn create_remote_deployment_saga(
        &self,
        new: NewRemoteDeploymentSaga,
    ) -> Result<RemoteDeploymentSaga, AppError> {
        remote_deployment_saga::create(&self.pool, new).await
    }

    async fn advance_remote_deployment_saga(
        &self,
        update: AdvanceRemoteDeploymentSaga,
    ) -> Result<RemoteDeploymentSaga, AppError> {
        remote_deployment_saga::advance(&self.pool, update).await
    }

    async fn get_remote_deployment_saga(
        &self,
        deployment_id: DeploymentId,
    ) -> Result<Option<RemoteDeploymentSaga>, AppError> {
        remote_deployment_saga::get(&self.pool, deployment_id).await
    }

    async fn list_remote_deployment_saga_events(
        &self,
        deployment_id: DeploymentId,
        limit: u32,
    ) -> Result<Vec<RemoteDeploymentSagaEvent>, AppError> {
        remote_deployment_saga::list_events(&self.pool, deployment_id, limit).await
    }

    async fn list_recoverable_remote_deployment_sagas(
        &self,
        limit: u32,
    ) -> Result<Vec<RemoteDeploymentSaga>, AppError> {
        remote_deployment_saga::list_recoverable(&self.pool, limit).await
    }


    async fn record_remote_deployment_step_receipt(
        &self,
        new: NewRemoteDeploymentStepReceipt,
    ) -> Result<RemoteDeploymentStepReceipt, AppError> {
        remote_deployment_saga::record_step_receipt(&self.pool, new).await
    }

    async fn get_remote_deployment_step_receipt(
        &self,
        deployment_id: DeploymentId,
        step_key: &str,
    ) -> Result<Option<RemoteDeploymentStepReceipt>, AppError> {
        remote_deployment_saga::get_step_receipt(&self.pool, deployment_id, step_key).await
    }

    async fn begin_deployment(
        &self,
        new: NewDeployment,
        actor: &str,
    ) -> Result<Deployment, AppError> {
        deployment::begin(&self.pool, new, actor).await
    }

    async fn transition_deployment(
        &self,
        id: DeploymentId,
        event: DeploymentEvent,
        actor: &str,
    ) -> Result<Deployment, AppError> {
        deployment::transition(&self.pool, id, event, actor).await
    }

    async fn get_deployment(&self, id: DeploymentId) -> Result<Option<Deployment>, AppError> {
        row::select_deployment_by_id(&self.pool, id).await
    }

    async fn list_deployments(&self, app: AppId, limit: u32) -> Result<Vec<Deployment>, AppError> {
        row::select_deployments_by_app(&self.pool, app, limit.max(1) as i64).await
    }

    async fn get_current_deployment(&self, app: AppId) -> Result<Option<Deployment>, AppError> {
        row::select_current_deployment(&self.pool, app).await
    }

    async fn list_healthy_deployments_before(
        &self,
        app: AppId,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Deployment>, AppError> {
        row::select_healthy_before(&self.pool, app, before.as_secs(), limit.max(1) as i64).await
    }

    async fn list_healthy_deployments_before_id(
        &self,
        app: AppId,
        before: DeploymentId,
        limit: u32,
    ) -> Result<Vec<Deployment>, AppError> {
        row::select_healthy_before_id(&self.pool, app, before, limit.max(1) as i64).await
    }

    async fn set_rollback_target(
        &self,
        id: DeploymentId,
        target: DeploymentId,
        actor: &str,
    ) -> Result<Deployment, AppError> {
        deployment::set_rollback_target(&self.pool, id, target, actor).await
    }

    async fn set_deployment_host_port(
        &self,
        id: DeploymentId,
        host_port: u16,
        actor: &str,
    ) -> Result<Deployment, AppError> {
        deployment::set_host_port(&self.pool, id, host_port, actor).await
    }

    async fn set_deployment_job_id(
        &self,
        id: DeploymentId,
        job_id: JobId,
    ) -> Result<(), AppError> {
        deployment::set_job_id(&self.pool, id, job_id).await
    }

    async fn get_deployment_by_job_id(
        &self,
        job_id: JobId,
    ) -> Result<Option<Deployment>, AppError> {
        row::select_deployment_by_job_id(&self.pool, job_id).await
    }

    async fn set_deployment_failure(
        &self,
        id: DeploymentId,
        failure: &FailureReport,
    ) -> Result<(), AppError> {
        deployment::set_failure(&self.pool, id, failure).await
    }

    async fn acquire_deploy_lease(&self, app: AppId, holder: &str) -> Result<(), AppError> {
        lease::acquire(&self.pool, app, holder).await
    }

    async fn release_deploy_lease(
        &self,
        app: AppId,
        reason: &str,
        actor: &str,
    ) -> Result<(), AppError> {
        lease::release(&self.pool, app, reason, actor).await
    }

    async fn list_deploy_leases(&self) -> Result<Vec<DeployLease>, AppError> {
        lease::list_held(&self.pool).await
    }

    async fn list_incomplete_deployments(&self) -> Result<Vec<Deployment>, AppError> {
        lease::list_incomplete(&self.pool).await
    }

    async fn add_domain(&self, new: NewDomain, actor: &str) -> Result<Domain, AppError> {
        domain::add(&self.pool, new, actor).await
    }

    async fn remove_domain(&self, id: DomainId, actor: &str) -> Result<(), AppError> {
        domain::remove(&self.pool, id, actor).await
    }

    async fn list_domains(&self, app: AppId) -> Result<Vec<Domain>, AppError> {
        row::select_domains_by_app(&self.pool, app).await
    }

    /// One indexed statement for the complete route-producing inventory.
    /// The correlated subquery follows the same rowid-desc ordering as
    /// `select_current_deployment`; verified domains only are joined, and a
    /// single NULL-domain row supplies the default host fallback.
    async fn route_inventory(&self) -> Result<Vec<RouteInventoryRow>, AppError> {
        let rows = sqlx::query(
            "SELECT a.id AS app_id, a.name AS app_name, a.status AS app_status, \
             d.host_port AS host_port, dm.hostname AS hostname, \
             dm.route_timeout_secs AS route_timeout_secs, \
             dm.rate_limit_rps AS rate_limit_rps, \
             dm.rate_limit_burst AS rate_limit_burst \
             FROM app a \
             JOIN deployment d ON d.rowid = ( \
                 SELECT d2.rowid FROM deployment d2 \
                 WHERE d2.app_id = a.id AND d2.status = 'healthy' \
                 ORDER BY d2.rowid DESC LIMIT 1 \
             ) \
             LEFT JOIN domain dm ON dm.app_id = a.id AND dm.verified_at IS NOT NULL \
             WHERE a.status != 'archived' \
             ORDER BY a.id, dm.hostname",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("route_inventory query: {e}")))?;

        let mut inventory = Vec::with_capacity(rows.len());
        for row in rows {
            let app_id: AppId = row.try_get("app_id").map_err(|e| AppError::Storage(format!("route_inventory app_id: {e}")))?;
            let app_name: String = row.try_get("app_name").map_err(|e| AppError::Storage(format!("route_inventory app_name: {e}")))?;
            let app_status: AppStatus = row.try_get("app_status").map_err(|e| AppError::Storage(format!("route_inventory app_status: {e}")))?;
            let host_port_raw: Option<i64> = row.try_get("host_port").map_err(|e| AppError::Storage(format!("route_inventory host_port: {e}")))?;
            let host_port = host_port_raw.map(|value| {
                u16::try_from(value).map_err(|_| AppError::Storage(format!("route_inventory contains invalid host port {value}")))
            }).transpose()?;
            let hostname: Option<String> = row.try_get("hostname").map_err(|e| AppError::Storage(format!("route_inventory hostname: {e}")))?;
            let route_timeout_secs: Option<i64> = row.try_get("route_timeout_secs").map_err(|e| AppError::Storage(format!("route_inventory timeout: {e}")))?;
            let rate_limit_rps: Option<i64> = row.try_get("rate_limit_rps").map_err(|e| AppError::Storage(format!("route_inventory rate limit: {e}")))?;
            let rate_limit_burst: Option<i64> = row.try_get("rate_limit_burst").map_err(|e| AppError::Storage(format!("route_inventory rate burst: {e}")))?;
            let to_u32 = |field: &str, value: Option<i64>| -> Result<Option<u32>, AppError> {
                value.map(|v| u32::try_from(v).map_err(|_| AppError::Storage(format!("route_inventory {field} is invalid: {v}")))).transpose()
            };
            inventory.push(RouteInventoryRow {
                app_id,
                app_name,
                app_status,
                host_port,
                hostname,
                route_timeout_secs: to_u32("timeout", route_timeout_secs)?,
                rate_limit_rps: to_u32("rate_limit_rps", rate_limit_rps)?,
                rate_limit_burst: to_u32("rate_limit_burst", rate_limit_burst)?,
            });
        }
        Ok(inventory)
    }

    async fn get_domain_by_hostname(&self, hostname: &str) -> Result<Option<Domain>, AppError> {
        row::select_domain_by_hostname(&self.pool, hostname).await
    }

    async fn verify_domain(&self, hostname: &str, method: &str, actor: &str) -> Result<Domain, AppError> {
        domain::verify(&self.pool, hostname, method, actor).await
    }

    async fn update_domain_policy(
        &self,
        hostname: &str,
        timeout_secs: Option<u32>,
        rate_limit_rps: Option<u32>,
        rate_limit_burst: Option<u32>,
        actor: &str,
    ) -> Result<Domain, AppError> {
        domain::update_policy(&self.pool, hostname, timeout_secs, rate_limit_rps, rate_limit_burst, actor).await
    }

    async fn add_preview_domain_from_wildcard(
        &self,
        base_app_id: AppId,
        shadow_app_id: AppId,
        hostname: &str,
        domain_suffix: &str,
        actor: &str,
    ) -> Result<Domain, AppError> {
        domain::add_preview_inherited(&self.pool, base_app_id, shadow_app_id, hostname, domain_suffix, actor).await
    }

    async fn put_secret(&self, new: NewSecret, actor: &str) -> Result<Secret, AppError> {
        secret::put(&self.pool, new, actor).await
    }

    async fn get_secret(&self, id: SecretId) -> Result<Option<Secret>, AppError> {
        row::select_secret_by_id(&self.pool, id).await
    }

    async fn list_secrets(&self, app: AppId) -> Result<Vec<Secret>, AppError> {
        row::select_secrets_by_app(&self.pool, app).await
    }

    async fn delete_secret(&self, id: SecretId, actor: &str) -> Result<(), AppError> {
        secret::delete(&self.pool, id, actor).await
    }

    async fn rotate_secret(
        &self,
        id: SecretId,
        new_ciphertext: Vec<u8>,
        actor: &str,
    ) -> Result<Secret, AppError> {
        secret::rotate(&self.pool, id, new_ciphertext, actor).await
    }

    async fn set_secret_status(
        &self,
        id: SecretId,
        status: SecretStatus,
        actor: &str,
    ) -> Result<Secret, AppError> {
        secret::set_status(&self.pool, id, status, actor).await
    }

    async fn add_server(&self, new: NewServer) -> Result<Server, AppError> {
        server::add(&self.pool, new).await
    }

    async fn get_server(&self, id: ServerId) -> Result<Option<Server>, AppError> {
        row::select_server_by_id(&self.pool, id).await
    }

    async fn list_servers(&self) -> Result<Vec<Server>, AppError> {
        row::select_all_servers(&self.pool).await
    }

    async fn set_server_status(
        &self,
        id: ServerId,
        status: ServerStatus,
        actor: &str,
    ) -> Result<Server, AppError> {
        server::set_status(&self.pool, id, status, actor).await
    }

    async fn touch_server(&self, id: ServerId, at: Timestamp) -> Result<(), AppError> {
        server::touch(&self.pool, id, at).await
    }

    async fn remove_server(&self, id: ServerId, actor: &str) -> Result<(), AppError> {
        server::remove(&self.pool, id, actor).await
    }

    async fn set_server_hosting_mode(
        &self,
        id: ServerId,
        engine: ProxyEngine,
        tls_mode: TlsMode,
        actor: &str,
    ) -> Result<Server, AppError> {
        server::set_hosting_mode(&self.pool, id, engine, tls_mode, actor).await
    }

    async fn update_server_heartbeat(
        &self,
        id: ServerId,
        at: Timestamp,
        agent_version: Option<&str>,
    ) -> Result<(), AppError> {
        server::heartbeat(&self.pool, id, at, agent_version).await
    }

    async fn update_server_heartbeat_protocol(
        &self,
        id: ServerId,
        at: Timestamp,
        agent_version: Option<&str>,
        protocol_version: Option<u32>,
    ) -> Result<(), AppError> {
        server::heartbeat_with_protocol(&self.pool, id, at, agent_version, protocol_version).await
    }

    async fn add_ssh_key(&self, key: NewSshKey) -> Result<SshKey, AppError> {
        ssh_key::add(&self.pool, key).await
    }

    async fn get_ssh_key_by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> Result<Option<SshKey>, AppError> {
        row::select_ssh_key_by_fingerprint(&self.pool, fingerprint).await
    }

    async fn get_ssh_key_by_label(&self, label: &str) -> Result<Option<SshKey>, AppError> {
        row::select_ssh_key_by_label(&self.pool, label).await
    }

    async fn touch_ssh_key(&self, id: SshKeyId, at: Timestamp) -> Result<(), AppError> {
        ssh_key::touch(&self.pool, id, at).await
    }

    async fn create_credential(&self, cred: ServerCredential) -> Result<(), AppError> {
        server::create_credential(&self.pool, cred).await
    }

    async fn get_credential_by_hash(
        &self,
        secret_hash: &str,
    ) -> Result<Option<ServerCredential>, AppError> {
        server::get_credential_by_hash(&self.pool, secret_hash).await
    }

    async fn consume_enroll_credential(
        &self,
        secret_hash: &str,
        at: Timestamp,
    ) -> Result<Option<ServerCredential>, AppError> {
        server::consume_enroll_credential(&self.pool, secret_hash, at).await
    }

    async fn exchange_enroll_credential(
        &self,
        secret_hash: &str,
        agent_credential: ServerCredential,
        at: Timestamp,
        protocol_version: u32,
    ) -> Result<Option<ServerId>, AppError> {
        server::exchange_enroll_credential(
            &self.pool,
            secret_hash,
            agent_credential,
            at,
            protocol_version,
        )
        .await
    }

    async fn revoke_credentials(
        &self,
        server_id: ServerId,
        kind: Option<&str>,
    ) -> Result<(), AppError> {
        server::revoke_credentials(&self.pool, server_id, kind).await
    }

    async fn claim_agent_instance(
        &self, server_id: ServerId, instance_id: uuid::Uuid, at: Timestamp, lease_secs: i64,
    ) -> Result<Option<i64>, AppError> {
        server::claim_agent_instance(&self.pool, server_id, instance_id, at, lease_secs).await
    }

    async fn renew_agent_instance(
        &self, server_id: ServerId, instance_id: uuid::Uuid, instance_epoch: i64, at: Timestamp, lease_secs: i64,
    ) -> Result<bool, AppError> {
        server::renew_agent_instance(&self.pool, server_id, instance_id, instance_epoch, at, lease_secs).await
    }

    async fn verify_agent_instance(
        &self, server_id: ServerId, instance_id: uuid::Uuid, instance_epoch: i64, at: Timestamp,
    ) -> Result<bool, AppError> {
        server::verify_agent_instance(&self.pool, server_id, instance_id, instance_epoch, at).await
    }

    async fn release_agent_instance(
        &self, server_id: ServerId, instance_id: uuid::Uuid, instance_epoch: i64, at: Timestamp,
    ) -> Result<bool, AppError> {
        server::release_agent_instance(&self.pool, server_id, instance_id, instance_epoch, at).await
    }

    async fn touch_credential(&self, id: uuid::Uuid, at: Timestamp) -> Result<(), AppError> {
        server::touch_credential(&self.pool, id, at).await
    }

    async fn upsert_cloud_credential(&self, cred: CloudCredential) -> Result<(), AppError> {
        cloud::upsert(&self.pool, cred).await
    }

    async fn upsert_cloud_credential_audited(
        &self,
        cred: CloudCredential,
        event: AuditEvent,
    ) -> Result<(), AppError> {
        cloud::upsert_audited(&self.pool, cred, event).await
    }

    async fn get_cloud_credential(&self, provider: &str, account: &str) -> Result<Option<CloudCredential>, AppError> {
        cloud::get(&self.pool, provider, account).await
    }

    async fn list_cloud_credentials(&self) -> Result<Vec<CloudCredential>, AppError> {
        cloud::list(&self.pool).await
    }

    async fn delete_cloud_credential(&self, provider: &str, account: &str) -> Result<bool, AppError> {
        cloud::delete(&self.pool, provider, account).await
    }

    async fn delete_cloud_credential_audited(
        &self,
        provider: &str,
        account: &str,
        event: AuditEvent,
    ) -> Result<bool, AppError> {
        cloud::delete_audited(&self.pool, provider, account, event).await
    }

    async fn append_app_metric(&self, m: AppMetric) -> Result<(), AppError> {
        app_metric::append(&self.pool, m).await
    }

    async fn list_app_metrics(&self, app: AppId, limit: u32) -> Result<Vec<AppMetric>, AppError> {
        app_metric::list(&self.pool, app, limit).await
    }

    async fn get_git_source(&self, app_id: AppId) -> Result<Option<sovereign_core::domain::GitSource>, AppError> {
        self.get_git_source_impl(app_id).await
    }

    async fn upsert_git_source(&self, source: sovereign_core::domain::GitSource) -> Result<(), AppError> {
        self.upsert_git_source_impl(source).await
    }

    async fn delete_git_source(&self, app_id: AppId) -> Result<bool, AppError> {
        self.delete_git_source_impl(app_id).await
    }

    async fn list_pollable_sources(&self) -> Result<Vec<sovereign_core::domain::GitSource>, AppError> {
        self.list_pollable_sources_impl().await
    }

    async fn record_observed_commit(
        &self,
        app_id: AppId,
        expected_prev: Option<&str>,
        commit: &str,
        at: Timestamp,
    ) -> Result<bool, AppError> {
        self.record_observed_commit_impl(app_id, expected_prev, commit, at).await
    }

    async fn record_deployed_commit(
        &self,
        app_id: AppId,
        expected_prev: Option<&str>,
        commit: &str,
        at: Timestamp,
    ) -> Result<bool, AppError> {
        self.record_deployed_commit_impl(app_id, expected_prev, commit, at).await
    }

    async fn begin_backup(&self, new: NewBackup, actor: &str) -> Result<Backup, AppError> {
        backup::begin(&self.pool, new, actor).await
    }

    async fn complete_backup(
        &self,
        id: BackupId,
        status: BackupStatus,
        size_bytes: Option<i64>,
        location: Option<String>,
        error: Option<String>,
        actor: &str,
    ) -> Result<Backup, AppError> {
        backup::complete(&self.pool, id, status, size_bytes, location, error, actor).await
    }

    async fn verify_backup(
        &self,
        id: BackupId,
        verify_result: serde_json::Value,
        actor: &str,
    ) -> Result<Backup, AppError> {
        backup::verify(&self.pool, id, verify_result, actor).await
    }

    async fn get_backup(&self, id: BackupId) -> Result<Option<Backup>, AppError> {
        row::select_backup_by_id(&self.pool, id).await
    }

    async fn list_backups(&self, limit: u32) -> Result<Vec<Backup>, AppError> {
        row::select_recent_backups(&self.pool, limit.max(1) as i64).await
    }

    async fn delete_backup(&self, id: BackupId, actor: &str) -> Result<(), AppError> {
        backup::delete(&self.pool, id, actor).await
    }

    async fn prune_backups(
        &self,
        keep_last: Option<u32>,
        older_than: Option<Timestamp>,
        actor: &str,
    ) -> Result<Vec<BackupId>, AppError> {
        backup::prune(&self.pool, keep_last, older_than, actor).await
    }

    async fn create_backup_set(
        &self,
        set: BackupSet,
        artifacts: Vec<BackupArtifact>,
        actor: &str,
    ) -> Result<BackupSet, AppError> {
        backup::create_backup_set(&self.pool, set, artifacts, actor).await
    }

    async fn get_backup_set(&self, id: BackupId) -> Result<Option<BackupSet>, AppError> {
        backup::get_backup_set(&self.pool, id).await
    }

    async fn list_backup_sets(&self, limit: u32) -> Result<Vec<BackupSet>, AppError> {
        backup::list_backup_sets(&self.pool, limit).await
    }

    async fn list_backup_artifacts(&self, set_id: BackupId) -> Result<Vec<BackupArtifact>, AppError> {
        backup::list_backup_artifacts(&self.pool, set_id).await
    }

    async fn update_backup_set_state(
        &self,
        id: BackupId,
        state: BackupSetState,
        actor: &str,
    ) -> Result<BackupSet, AppError> {
        backup::update_backup_set_state(&self.pool, id, state, actor).await
    }

    async fn delete_backup_set(&self, id: BackupId, actor: &str) -> Result<(), AppError> {
        backup::delete_backup_set(&self.pool, id, actor).await
    }

    async fn get_data_epoch(&self) -> Result<i64, AppError> {
        backup::get_data_epoch(&self.pool).await
    }

    async fn increment_data_epoch(&self) -> Result<i64, AppError> {
        backup::increment_data_epoch(&self.pool).await
    }

    async fn prune_operational(
        &self,
        older_than: Timestamp,
    ) -> Result<sovereign_core::domain::RetentionReport, AppError> {
        retention::prune(&self.pool, older_than).await
    }

    async fn create_user(&self, new: NewUser) -> Result<User, AppError> {
        user::create(&self.pool, new).await
    }

    async fn get_user(&self, id: UserId) -> Result<Option<User>, AppError> {
        row::select_user_by_id(&self.pool, id).await
    }

    async fn get_user_by_email(&self, email: &str) -> Result<Option<User>, AppError> {
        row::select_user_by_email(&self.pool, email).await
    }

    async fn list_users(&self) -> Result<Vec<User>, AppError> {
        row::select_all_users(&self.pool).await
    }

    async fn set_user_role(
        &self,
        id: UserId,
        role: UserRole,
        actor: &str,
    ) -> Result<User, AppError> {
        user::set_role(&self.pool, id, role, actor).await
    }

    async fn touch_user(&self, id: UserId, at: Timestamp) -> Result<(), AppError> {
        user::touch(&self.pool, id, at).await
    }

    async fn set_user_password_hash(
        &self,
        id: UserId,
        hash: Option<&str>,
        actor: &str,
    ) -> Result<(), AppError> {
        user::set_password_hash(&self.pool, id, hash, actor).await
    }

    async fn get_user_password_hash(&self, id: UserId) -> Result<Option<String>, AppError> {
        user::get_password_hash(&self.pool, id).await
    }

    async fn set_user_display_name(&self, id: UserId, display_name: &str) -> Result<(), AppError> {
        user::set_display_name(&self.pool, id, display_name).await
    }

    async fn disable_user(&self, id: UserId, at: Timestamp, actor: &str) -> Result<(), AppError> {
        user::disable(&self.pool, id, at, actor).await
    }

    async fn enable_user(&self, id: UserId, actor: &str) -> Result<(), AppError> {
        user::enable(&self.pool, id, actor).await
    }

    async fn get_user_disabled_at(&self, id: UserId) -> Result<Option<Timestamp>, AppError> {
        Ok(user::get_disabled_at(&self.pool, id).await?.map(Timestamp))
    }

    async fn login_throttle_state(
        &self,
        email: &str,
        ip: &str,
        ip_since: Timestamp,
        account_since: Timestamp,
    ) -> Result<LoginThrottleState, AppError> {
        login_throttle::state(&self.pool, email, ip, ip_since, account_since).await
    }

    async fn record_login_failure(
        &self,
        email: &str,
        ip: &str,
        at: Timestamp,
        since: Timestamp,
    ) -> Result<u32, AppError> {
        login_throttle::record(&self.pool, email, ip, at, since).await
    }

    async fn clear_login_failures(
        &self,
        email: &str,
        actor: Option<&str>,
    ) -> Result<u64, AppError> {
        login_throttle::clear(&self.pool, email, actor).await
    }

    async fn get_user_by_oidc_subject(&self, subject: &str) -> Result<Option<User>, AppError> {
        user::get_by_oidc_subject(&self.pool, subject).await
    }

    async fn get_user_oidc_subject(&self, id: UserId) -> Result<Option<String>, AppError> {
        user::get_oidc_subject(&self.pool, id).await
    }

    async fn set_user_oidc_subject(
        &self,
        id: UserId,
        subject: Option<&str>,
        actor: &str,
    ) -> Result<(), AppError> {
        user::set_oidc_subject(&self.pool, id, subject, actor).await
    }

    async fn create_api_token(
        &self,
        user_id: UserId,
        name: &str,
        hash: &str,
        scopes: &str,
        created_at: Timestamp,
        expires_at: Option<Timestamp>,
    ) -> Result<ApiToken, AppError> {
        user::create_api_token(
            &self.pool, user_id, name, hash, scopes, created_at, expires_at,
        )
        .await
    }

    async fn list_api_tokens(&self, user_id: UserId) -> Result<Vec<ApiToken>, AppError> {
        user::list_api_tokens(&self.pool, user_id).await
    }

    async fn list_all_api_tokens(&self) -> Result<Vec<ApiToken>, AppError> {
        user::list_all_api_tokens(&self.pool).await
    }

    async fn get_api_token(
        &self,
        user_id: UserId,
        name: &str,
    ) -> Result<Option<ApiToken>, AppError> {
        user::get_api_token(&self.pool, user_id, name).await
    }

    async fn delete_api_token(
        &self,
        user_id: UserId,
        name: &str,
        actor: &str,
    ) -> Result<(), AppError> {
        user::delete_api_token(&self.pool, user_id, name, actor).await
    }

    async fn prune_expired_api_tokens(&self, now: Timestamp) -> Result<u64, AppError> {
        user::prune_expired_api_tokens(&self.pool, now, "system").await
    }

    async fn get_bootstrap_admin(&self) -> Result<Option<UserId>, AppError> {
        user::get_bootstrap_admin(&self.pool).await
    }

    async fn set_bootstrap_admin(&self, user_id: UserId) -> Result<(), AppError> {
        user::set_bootstrap_admin(&self.pool, user_id).await
    }

    async fn append_audit(&self, event: AuditEvent) -> Result<(), AppError> {
        audit::append(&self.pool, event).await
    }

    async fn query_audit(&self, q: AuditQuery) -> Result<Vec<AuditEvent>, AppError> {
        audit::query(&self.pool, &q).await
    }

    async fn query_audit_page(&self, q: AuditQuery, after_id: i64, through_id: i64) -> Result<Vec<AuditEvent>, AppError> {
        audit::query_after_id(&self.pool, &q, after_id, through_id).await
    }

    async fn count_audit(&self) -> Result<i64, AppError> {
        audit::count(&self.pool).await
    }

    #[instrument(skip(self))]
    async fn vacuum_into(&self, target_path: &Path) -> Result<u64, AppError> {
        pre_migrate::vacuum_into_pool(&self.pool, target_path).await
    }

    async fn record_update(
        &self,
        record: &sovereign_core::ports::UpdateRecord,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT OR REPLACE INTO update_history \
             (sha256, from_version, to_version, channel, applied_at, backup_path, rolled_back_at, rolled_back_from, rollback_reason, rolled_back_by) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.sha256)
        .bind(&record.from_version)
        .bind(&record.to_version)
        .bind(&record.channel)
        .bind(&record.applied_at)
        .bind(&record.backup_path)
        .bind(&record.rolled_back_at)
        .bind(&record.rolled_back_from)
        .bind(&record.rollback_reason)
        .bind(&record.rolled_back_by)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("record_update: {e}")))?;
        Ok(())
    }

    /// V6: `list_updates` no longer filters on `rolled_back_at`.
    ///
    /// It used to be `WHERE rolled_back_at IS NULL`, which made a
    /// rolled-back update disappear from `sovereign update history`
    /// *and* from the JSON envelope — the evidence that an incident
    /// happened was gone from the very command an operator runs to
    /// investigate it. The complete history is the default; the
    /// rollback stamp travels on each row.
    ///
    /// `last_update` is a separate query for the opposite purpose: it
    /// is what `update rollback` picks its target from, and that must
    /// skip rows already undone.
    async fn last_update(&self) -> Result<Option<sovereign_core::ports::UpdateRecord>, AppError> {
        let row = sqlx::query_as::<_, (String, String, String, String, String, String, Option<String>, Option<String>, Option<String>, Option<String>)>(
            "SELECT sha256, from_version, to_version, channel, applied_at, backup_path, rolled_back_at, rolled_back_from, rollback_reason, rolled_back_by \
             FROM update_history \
             WHERE rolled_back_at IS NULL \
             ORDER BY applied_at DESC, sha256 DESC \
             LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("last_update: {e}")))?;
        Ok(row.map(
            |(sha, from, to, channel, applied_at, backup, rolled, rolled_from, reason, actor)| sovereign_core::ports::UpdateRecord {
                from_version: from,
                to_version: to,
                channel,
                sha256: sha,
                applied_at,
                backup_path: backup,
                rolled_back_at: rolled,
                rolled_back_from: rolled_from,
                rollback_reason: reason,
                rolled_back_by: actor,
            },
        ))
    }

    async fn list_updates(
        &self,
        limit: u32,
    ) -> Result<Vec<sovereign_core::ports::UpdateRecord>, AppError> {
        let rows = sqlx::query_as::<_, (String, String, String, String, String, String, Option<String>, Option<String>, Option<String>, Option<String>)>(
            "SELECT sha256, from_version, to_version, channel, applied_at, backup_path, rolled_back_at, rolled_back_from, rollback_reason, rolled_back_by \
             FROM update_history \
             ORDER BY applied_at DESC, sha256 DESC \
             LIMIT ?",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("list_updates: {e}")))?;
        let records = rows
            .into_iter()
            .map(
                |(sha, from, to, channel, applied_at, backup, rolled, rolled_from, reason, actor)| {
                    sovereign_core::ports::UpdateRecord {
                        from_version: from,
                        to_version: to,
                        channel,
                        sha256: sha,
                        applied_at,
                        backup_path: backup,
                        rolled_back_at: rolled,
                        rolled_back_from: rolled_from,
                        rollback_reason: reason,
                        rolled_back_by: actor,
                    }
                },
            )
            .collect();
        Ok(records)
    }

    async fn mark_update_rolled_back(
        &self,
        sha256: &str,
        rolled_back_from: Option<&str>,
        reason: Option<&str>,
        actor: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE update_history SET rolled_back_at = ?, rolled_back_from = ?, rollback_reason = ?, rolled_back_by = ? WHERE sha256 = ?"
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(rolled_back_from)
        .bind(reason)
        .bind(actor)
        .bind(sha256)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Storage(format!("mark_update_rolled_back: {e}")))?;
        Ok(())
    }

    // --- notifier channels (Stream B) -----------------------------------------

    async fn create_notifier_channel(
        &self,
        channel: &sovereign_core::ports::notifier::ChannelRecord,
    ) -> Result<(), AppError> {
        notifier::create_channel(&self.pool, channel).await
    }

    async fn list_notifier_channels(
        &self,
    ) -> Result<Vec<sovereign_core::ports::notifier::ChannelRecord>, AppError> {
        notifier::list_channels(&self.pool).await
    }

    async fn disable_notifier_channel(&self, id: uuid::Uuid) -> Result<(), AppError> {
        notifier::disable_channel(&self.pool, id).await
    }

    async fn log_notifier_delivery(
        &self,
        channel_id: uuid::Uuid,
        severity: &str,
        title: &str,
        body: &str,
        target: Option<&str>,
        status: &str,
        error_message: Option<&str>,
        latency_ms: i64,
    ) -> Result<(), AppError> {
        notifier::log_delivery(
            &self.pool,
            channel_id,
            severity,
            title,
            body,
            target,
            status,
            error_message,
            latency_ms,
        )
        .await
    }

    // --- event inbox ---------------------------------------------------------

    async fn insert_event(
        &self,
        source: &str,
        external_id: &str,
        payload_hash: &str,
        now: Timestamp,
    ) -> Result<sovereign_core::domain::InsertEventOutcome, AppError> {
        self.insert_event_impl(source, external_id, payload_hash, now).await
    }

    async fn attach_job(
        &self,
        source: &str,
        external_id: &str,
        job_id: sovereign_core::domain::JobId,
    ) -> Result<bool, AppError> {
        self.attach_job_impl(source, external_id, job_id).await
    }

    async fn count_inbox_since(
        &self,
        source: &str,
        since: Timestamp,
    ) -> Result<u32, AppError> {
        self.count_inbox_since_impl(source, since).await
    }

    async fn list_recent_events(
        &self,
        limit: u32,
    ) -> Result<Vec<sovereign_core::domain::InboxEvent>, AppError> {
        self.list_recent_events_impl(limit).await
    }

    async fn prune_inbox_before(
        &self,
        cutoff: Timestamp,
    ) -> Result<u64, AppError> {
        self.prune_inbox_before_impl(cutoff).await
    }

    async fn insert_build_record(
        &self,
        record: sovereign_core::domain::NewBuildRecord,
    ) -> Result<sovereign_core::domain::BuildRecord, AppError> {
        self.insert_build_record_impl(record).await
    }

    async fn get_build_record(
        &self,
        id: sovereign_core::domain::BuildId,
    ) -> Result<Option<sovereign_core::domain::BuildRecord>, AppError> {
        self.get_build_record_impl(id).await
    }

    async fn list_build_records(
        &self,
        app_id: AppId,
        limit: u32,
    ) -> Result<Vec<sovereign_core::domain::BuildRecord>, AppError> {
        self.list_build_records_impl(app_id, limit).await
    }

    async fn update_build_record_state(
        &self,
        id: sovereign_core::domain::BuildId,
        state: sovereign_core::domain::BuildState,
        image_digest: Option<&str>,
        error: Option<&str>,
        log_ref: Option<&str>,
        finished_at: Option<Timestamp>,
    ) -> Result<bool, AppError> {
        self.update_build_record_state_impl(id, state, image_digest, error, log_ref, finished_at).await
    }

    async fn enqueue_outbox(
        &self,
        topic: &str,
        payload_json: &str,
        dedupe_key: Option<&str>,
        correlation_id: Option<&str>,
        now: Timestamp,
    ) -> Result<sovereign_core::domain::EnqueueOutcome, AppError> {
        outbox::enqueue(&self.pool, topic, payload_json, dedupe_key, correlation_id, now).await
    }

    async fn claim_outbox_batch(
        &self,
        now: Timestamp,
        lease_secs: i64,
        limit: u32,
    ) -> Result<Vec<sovereign_core::domain::OutboxMessage>, AppError> {
        outbox::claim_batch(&self.pool, now, lease_secs, limit).await
    }

    async fn settle_outbox(
        &self,
        id: sovereign_core::domain::OutboxId,
        success: bool,
        error: Option<&str>,
        next_try_at: Option<Timestamp>,
        dead: bool,
        now: Timestamp,
    ) -> Result<bool, AppError> {
        outbox::settle(&self.pool, id, success, error, next_try_at, dead, now).await
    }

    async fn count_pending_outbox(&self) -> Result<u64, AppError> {
        outbox::count_pending(&self.pool).await
    }

    async fn count_dead_outbox(&self) -> Result<u64, AppError> {
        outbox::count_dead(&self.pool).await
    }

    async fn prune_delivered_outbox(&self, cutoff: Timestamp) -> Result<u64, AppError> {
        outbox::prune_delivered(&self.pool, cutoff).await
    }

    async fn list_outbox_subscriptions(
        &self,
        topic: Option<&str>,
    ) -> Result<Vec<sovereign_core::domain::OutboxSubscription>, AppError> {
        outbox::list_subscriptions(&self.pool, topic).await
    }

    async fn add_outbox_subscription(
        &self,
        topic: &str,
        channel_id: uuid::Uuid,
        min_severity: &str,
        now: Timestamp,
    ) -> Result<sovereign_core::domain::OutboxSubscription, AppError> {
        outbox::add_subscription(&self.pool, topic, channel_id, min_severity, now).await
    }

    async fn remove_outbox_subscription(
        &self,
        topic: &str,
        channel_id: uuid::Uuid,
    ) -> Result<bool, AppError> {
        outbox::remove_subscription(&self.pool, topic, channel_id).await
    }

    // --- preview environments (Phase 15.1) --------------------------------

    async fn get_preview_policy(&self, app_id: AppId) -> Result<Option<PreviewPolicy>, AppError> {
        preview::get_preview_policy(&self.pool, app_id).await
    }

    async fn set_preview_policy(&self, policy: &PreviewPolicy) -> Result<(), AppError> {
        preview::set_preview_policy(&self.pool, policy).await
    }

    async fn create_preview(&self, prev: &PreviewEnvironment) -> Result<(), AppError> {
        preview::create_preview(&self.pool, prev).await
    }

    async fn get_preview(&self, id: PreviewId) -> Result<Option<PreviewEnvironment>, AppError> {
        preview::get_preview(&self.pool, id).await
    }

    async fn get_preview_by_hostname(&self, hostname: &str) -> Result<Option<PreviewEnvironment>, AppError> {
        preview::get_preview_by_hostname(&self.pool, hostname).await
    }

    async fn find_open_preview(&self, base_app_id: AppId, branch: &str) -> Result<Option<PreviewEnvironment>, AppError> {
        preview::find_open_preview(&self.pool, base_app_id, branch).await
    }

    async fn list_previews(&self, base_app_id: AppId) -> Result<Vec<PreviewEnvironment>, AppError> {
        preview::list_previews(&self.pool, base_app_id).await
    }

    async fn list_expired_previews(&self, now: Timestamp) -> Result<Vec<PreviewEnvironment>, AppError> {
        preview::list_expired_previews(&self.pool, now).await
    }

    async fn update_preview_status(
        &self,
        id: PreviewId,
        status: PreviewStatus,
        shadow_app_id: Option<AppId>,
        image_ref: Option<&str>,
        url: Option<&str>,
        job_id: Option<JobId>,
        now: Timestamp,
    ) -> Result<(), AppError> {
        preview::update_preview_status(&self.pool, id, status, shadow_app_id, image_ref, url, job_id, now).await
    }

    async fn set_preview_failure(
        &self,
        id: PreviewId,
        failure: &sovereign_core::domain::FailureReport,
        now: Timestamp,
    ) -> Result<(), AppError> {
        preview::set_preview_failure(&self.pool, id, failure, now).await
    }

    async fn update_preview_revision(
        &self,
        id: PreviewId,
        commit_sha: &str,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> Result<(), AppError> {
        preview::update_preview_revision(&self.pool, id, commit_sha, expires_at, now).await
    }

    async fn update_preview_commit(
        &self,
        id: PreviewId,
        commit_sha: Option<&str>,
        expires_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<(), AppError> {
        preview::update_preview_commit(&self.pool, id, commit_sha, expires_at, now).await
    }

    async fn mark_preview_live(
        &self,
        id: PreviewId,
        expected_commit: Option<&str>,
        shadow_app_id: AppId,
        image_ref: &str,
        url: &str,
        job_id: Option<JobId>,
        now: Timestamp,
        expires_at: Timestamp,
    ) -> Result<(), AppError> {
        preview::mark_preview_live(&self.pool, id, expected_commit, shadow_app_id, image_ref, url, job_id, now, expires_at).await
    }

    async fn set_preview_build(
        &self,
        id: PreviewId,
        requested_commit: Option<&str>,
        built_commit: &str,
        image_ref: &str,
        now: Timestamp,
    ) -> Result<(), AppError> {
        preview::set_preview_build(&self.pool, id, requested_commit, built_commit, image_ref, now).await
    }

    async fn list_apps_by_kind(&self, kind: AppKind) -> Result<Vec<App>, AppError> {
        row::select_apps_by_kind(&self.pool, kind).await
    }
}

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[async_trait]
impl RemoteProxyJournalPort for SqliteState {
    async fn begin_remote_proxy_operation(
        &self,
        transaction: &RemoteProxyTransaction,
    ) -> Result<RemoteProxyJournalRecord, AppError> {
        remote_proxy_journal::begin(&self.pool, transaction).await
    }

    async fn claim_remote_proxy_operation(
        &self,
        operation_id: uuid::Uuid,
        owner_id: uuid::Uuid,
        lease_seconds: u32,
    ) -> Result<RemoteProxyJournalRecord, AppError> {
        remote_proxy_journal::claim(&self.pool, operation_id, owner_id, lease_seconds).await
    }

    async fn persist_remote_proxy_prepared(
        &self,
        transaction: &RemoteProxyTransaction,
        receipt: &RemoteProxyReceipt,
        snapshot_id: uuid::Uuid,
        snapshot_sha256: &str,
        lease: &RemoteProxyJournalLease,
    ) -> Result<RemoteProxyJournalRecord, AppError> {
        remote_proxy_journal::persist_prepared(
            &self.pool, transaction, receipt, snapshot_id, snapshot_sha256, lease,
        ).await
    }

    async fn finish_remote_proxy_operation(
        &self,
        transaction: &RemoteProxyTransaction,
        receipt: &RemoteProxyReceipt,
        lease: &RemoteProxyJournalLease,
    ) -> Result<RemoteProxyJournalRecord, AppError> {
        remote_proxy_journal::finish(&self.pool, transaction, receipt, lease).await
    }

    async fn get_remote_proxy_operation(
        &self,
        operation_id: uuid::Uuid,
    ) -> Result<Option<RemoteProxyJournalRecord>, AppError> {
        remote_proxy_journal::get(&self.pool, operation_id).await
    }

    async fn list_recoverable_remote_proxy_operations(
        &self,
        limit: u32,
    ) -> Result<Vec<RemoteProxyJournalRecord>, AppError> {
        remote_proxy_journal::list_recoverable(&self.pool, limit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{NewUser, Timestamp, UserRole};
    use sovereign_core::ports::{RouteInventoryRow, StoragePort};
    use sovereign_core::ports::UpdateRecord;

    static TEST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The pool must be the **last** to give up, not the first.
    ///
    /// REGRESSION: both timeouts were 5 seconds, so under contention
    /// the pool gave up at exactly the moment SQLite was still
    /// willing to wait for the lock. A transient lock then surfaced
    /// as "pool timed out while waiting for an open connection" —
    /// which says nothing about the database being broken, and got
    /// harder to reproduce the busier the machine got.
    ///
    /// The two guard different things: SQLite waits for a *lock*,
    /// the pool waits for a *connection slot*.
    #[test]
    fn the_pool_waits_longer_than_sqlite_waits_for_a_lock() {
        assert!(
            POOL_ACQUIRE_TIMEOUT > SQLITE_BUSY_TIMEOUT,
            "the pool's acquire timeout ({POOL_ACQUIRE_TIMEOUT:?}) must exceed SQLite's busy \
             timeout ({SQLITE_BUSY_TIMEOUT:?}), or the pool gives up while SQLite is still \
             willing to wait"
        );
    }

    /// The file-backed store must survive contention that the
    /// in-memory one does not have to care about.
    ///
    /// Two stores opening the same file at once is the shape of the
    /// failure: the second one's `journal_mode=WAL` pragma needs a
    /// lock the first one is holding.
    #[tokio::test]
    async fn opening_the_same_file_twice_does_not_time_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sovereign.db");
        // Open, migrate, and hold the first store while the second
        // one opens the same file.
        let first = SqliteState::open(&path).await.expect("first open");
        let second = SqliteState::open(&path).await.expect("second open");
        // Both are usable.
        let _ = first.list_users().await.expect("first usable");
        let _ = second.list_users().await.expect("second usable");
    }

    /// Re-opening a database whose store has been **dropped** must
    /// work.
    ///
    /// This is the shape of every command: open the store, do the
    /// work, return. The next command opens the same file. The
    /// second open must not need a lock the first one might still be
    /// holding — and SQLite's busy handler is not invoked for the
    /// journal-mode pragma, so "wait longer" is not an option there.
    #[tokio::test]
    async fn reopening_a_dropped_store_works() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sovereign.db");
        {
            let first = SqliteState::open(&path).await.expect("first open");
            let _ = first.list_users().await.expect("first usable");
        }
        // The store is dropped here. Reopening must still work.
        let second = SqliteState::open(&path).await.expect("reopen");
        let _ = second.list_users().await.expect("reopen usable");
    }

    /// A database this crate created is in WAL mode, and reopening it
    /// must not change that.
    ///
    /// The journal mode is persisted in the file header, so the
    /// second open must find it already set — and must not try to
    /// set it again.
    #[tokio::test]
    async fn a_reopened_database_is_still_in_wal_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sovereign.db");
        {
            let first = SqliteState::open(&path).await.expect("first open");
            assert!(
                first.is_wal().await.expect("wal"),
                "a new database is in WAL mode"
            );
        }
        let second = SqliteState::open(&path).await.expect("reopen");
        assert!(
            second.is_wal().await.expect("wal"),
            "reopening must not lose the journal mode"
        );
    }

    async fn test_store() -> SqliteState {
        let n = TEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let name = format!("auth-test-{pid}-{n}");
        SqliteState::open_in_memory_named(&name).await.unwrap()
    }

    /// V6 (docs/plans/features/06-version-maintenance.md §06.1.3): a
    /// rolled-back update stays in `list_updates`, stamped, and leaves
    /// `last_update`.
    ///
    /// The two queries deliberately disagree. `list_updates` is what
    /// `update history` renders and it must show the incident;
    /// `last_update` picks the target for `update rollback` and must
    /// not offer a row that has already been undone. Before this, the
    /// `WHERE rolled_back_at IS NULL` lived in `list_updates`, so the
    /// row vanished from history *and* the two concerns were tangled
    /// into one query.
    #[tokio::test]
    async fn a_rolled_back_update_stays_in_history() {
        let store = test_store().await;
        let rec = UpdateRecord {
            from_version: "0.1.0".into(),
            to_version: "0.1.1".into(),
            channel: "stable".into(),
            sha256: "a".repeat(64),
            applied_at: "2026-10-30T02:00:00Z".into(),
            backup_path: "/backups/sovereign-0.1.0".into(),
            rolled_back_at: None,
            rolled_back_from: None,
            rollback_reason: None,
            rolled_back_by: None,
        };
        store.record_update(&rec).await.unwrap();

        assert!(
            store.last_update().await.unwrap().is_some(),
            "a live update is a rollback target"
        );
        let listed = store.list_updates(10).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].rolled_back_at, None, "not rolled back yet");

        store
            .mark_update_rolled_back(&rec.sha256, Some("0.1.1"), Some("test"), Some("tester"))
            .await
            .unwrap();

        assert!(
            store.last_update().await.unwrap().is_none(),
            "an already-undone update must not be offered as a rollback target again"
        );
        let listed = store.list_updates(10).await.unwrap();
        assert_eq!(
            listed.len(),
            1,
            "a rolled-back update must not vanish from `update history`"
        );
        assert!(
            listed[0].rolled_back_at.is_some(),
            "the rollback column must carry its timestamp"
        );
        assert_eq!(listed[0].to_version, "0.1.1");
    }

    // --- 06.2: the host remembers what it is allowed to follow (D5) ---

    use sovereign_core::ports::update::{
        ApplyPolicy, HostUpdatePolicy, UpdateChannel, UpdatePolicyPort,
    };

    /// The 06.2 exit criterion: a policy survives a restart.
    ///
    /// This is the whole point of moving the channel out of the CLI
    /// flag and into a row. A host that forgets it is following `rc`
    /// the moment the process exits is exactly as untrustworthy as one
    /// with no opinion at all.
    #[tokio::test]
    async fn a_set_policy_survives_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sovereign.db");
        let policy = HostUpdatePolicy {
            channel: UpdateChannel::Rc,
            pinned_version: Some("0.5.0".into()),
            apply_policy: ApplyPolicy::OnRequest,
            check_interval_secs: 7_200,
            updated_at: 1_700_000_000,
            updated_by: "alice@example.com".into(),
        };
        {
            let store = SqliteState::open(&path).await.expect("open");
            store.set_policy(&policy).await.expect("set");
        }
        let reopened = SqliteState::open(&path).await.expect("reopen");
        let read = reopened.policy().await.expect("read");
        assert_eq!(read, policy, "the policy must be byte-identical after a restart");
    }

    /// A host that has never run `update policy set` gets the documented
    /// defaults rather than an error: "no row yet" is a valid state, not
    /// a fault, and every update command must work on a fresh install.
    #[tokio::test]
    async fn an_unset_policy_is_the_documented_default() {
        let store = test_store().await;
        assert_eq!(store.policy().await.unwrap(), HostUpdatePolicy::default());
        assert_eq!(HostUpdatePolicy::default().channel, UpdateChannel::Stable);
        assert_eq!(HostUpdatePolicy::default().apply_policy, ApplyPolicy::OnRequest);
    }

    /// The exit criterion "the singleton refuses a second row".
    ///
    /// `CHECK (id = 1)` makes this a constraint violation rather than
    /// an arbitrary `LIMIT 1` read that silently picks one — and the
    /// UPSERT in `set_policy` never trips it, so this reaches for the
    /// raw SQL a buggy writer would have to use.
    #[tokio::test]
    async fn the_policy_table_refuses_a_second_row() {
        let store = test_store().await;
        let err = sqlx::query(
            "INSERT INTO host_update_policy \
                (id, channel, apply_policy, check_interval_secs, updated_at, updated_by) \
             VALUES (2, 'stable', 'on_request', 86400, 0, 'bob@example.com')",
        )
        .execute(&store.pool)
        .await
        .expect_err("a second policy row must violate CHECK (id = 1)");
        assert!(
            err.to_string().contains("CHECK"),
            "expected a CHECK constraint violation, got: {err}"
        );
    }

    /// Setting the policy twice must *update*, not duplicate: the
    /// operator's second command must be the one that wins.
    #[tokio::test]
    async fn setting_the_policy_twice_overwrites_it() {
        let store = test_store().await;
        let first = HostUpdatePolicy {
            channel: UpdateChannel::Stable,
            ..HostUpdatePolicy::default()
        };
        let second = HostUpdatePolicy {
            channel: UpdateChannel::Nightly,
            pinned_version: Some("0.9.0".into()),
            ..HostUpdatePolicy::default()
        };
        store.set_policy(&first).await.unwrap();
        store.set_policy(&second).await.unwrap();
        assert_eq!(store.policy().await.unwrap(), second);
    }

    /// The schema's `apply_policy` CHECK accepts `auto` — that is the
    /// point of persisting an unimplemented policy: enabling it later
    /// is a code change, not a migration.
    #[tokio::test]
    async fn the_schema_accepts_an_auto_policy_it_refuses_to_act_on() {
        let store = test_store().await;
        let policy = HostUpdatePolicy {
            apply_policy: ApplyPolicy::Auto,
            ..HostUpdatePolicy::default()
        };
        store.set_policy(&policy).await.expect("auto must be storable");
        assert_eq!(store.policy().await.unwrap().apply_policy, ApplyPolicy::Auto);
    }

    #[tokio::test]
    async fn a_pin_survives_a_restart_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sovereign.db");
        {
            let store = SqliteState::open(&path).await.expect("open");
            store
                .set_policy(&HostUpdatePolicy {
                    pinned_version: Some("0.5.0".into()),
                    ..HostUpdatePolicy::default()
                })
                .await
                .unwrap();
        }
        let reopened = SqliteState::open(&path).await.expect("reopen");
        assert_eq!(
            reopened.policy().await.unwrap().pinned_version.as_deref(),
            Some("0.5.0"),
            "a pin that evaporates on restart is not a pin"
        );
    }

    #[tokio::test]
    async fn bootstrap_first_user_becomes_owner() {
        let store = test_store().await;

        // No users yet.
        let users = store.list_users().await.unwrap();
        assert!(users.is_empty());

        // No bootstrap admin yet.
        assert!(store.get_bootstrap_admin().await.unwrap().is_none());

        // Create first user with Owner role (CLI promotes first user to Owner).
        let user = store
            .create_user(NewUser {
                email: "admin@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();
        assert_eq!(user.role, UserRole::Owner);

        // Set bootstrap state.
        store.set_bootstrap_admin(user.id).await.unwrap();

        // Bootstrap admin is set.
        let bootstrap_id = store.get_bootstrap_admin().await.unwrap();
        assert!(bootstrap_id.is_some());
        assert_eq!(bootstrap_id.unwrap(), user.id);
    }

    #[tokio::test]
    async fn second_user_gets_specified_role() {
        let store = test_store().await;

        // First user = Owner (CLI promotes).
        let admin = store
            .create_user(NewUser {
                email: "admin@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();
        assert_eq!(admin.role, UserRole::Owner);

        // Second user = Developer (as requested).
        let dev = store
            .create_user(NewUser {
                email: "dev@example.com".into(),
                role: UserRole::Developer,
            })
            .await
            .unwrap();
        assert_eq!(dev.role, UserRole::Developer);

        // Third user = Readonly.
        let viewer = store
            .create_user(NewUser {
                email: "viewer@example.com".into(),
                role: UserRole::Readonly,
            })
            .await
            .unwrap();
        assert_eq!(viewer.role, UserRole::Readonly);
    }

    #[tokio::test]
    async fn password_hash_roundtrip() {
        let store = test_store().await;

        let user = store
            .create_user(NewUser {
                email: "alice@example.com".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();
        // No password yet.
        assert!(store
            .get_user_password_hash(user.id)
            .await
            .unwrap()
            .is_none());

        // Set password hash.
        let hash = sovereign_auth::password::hash_password("hunter2").unwrap();
        store
            .set_user_password_hash(user.id, Some(&hash), "test")
            .await
            .unwrap();

        // Verify it's stored.
        let stored = store.get_user_password_hash(user.id).await.unwrap();
        assert!(stored.is_some());
        assert!(
            sovereign_auth::password::verify_password("hunter2", stored.as_ref().unwrap()).unwrap()
        );
        assert!(
            !sovereign_auth::password::verify_password("wrong", stored.as_ref().unwrap()).unwrap()
        );

        // Clear password.
        store
            .set_user_password_hash(user.id, None, "test")
            .await
            .unwrap();
        assert!(store
            .get_user_password_hash(user.id)
            .await
            .unwrap()
            .is_none());

        // Both mutations are audited — and the payload must never
        // contain the hash itself.
        let events = store.query_audit(Default::default()).await.unwrap();
        let modes: Vec<&str> = events
            .iter()
            .filter(|e| e.payload.get("event").and_then(|v| v.as_str()) == Some("set_password"))
            .map(|e| {
                e.payload
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
            })
            .collect();
        // newest-first ordering => clear comes before set
        assert_eq!(modes, ["clear", "set"], "set + clear both audited");
        for e in &events {
            assert!(
                !e.payload.to_string().contains(&hash),
                "password hash leaked into audit payload: {e:?}"
            );
        }
    }

    // --- OIDC identity links (S3.7) -------------------------------------------

    #[tokio::test]
    async fn oidc_subject_bind_unbind_roundtrip() {
        let store = test_store().await;
        let user = store
            .create_user(NewUser {
                email: "oidc@example.com".into(),
                role: UserRole::Developer,
            })
            .await
            .unwrap();

        // Unbound at creation; lookup by subject finds nothing.
        assert!(store
            .get_user_oidc_subject(user.id)
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get_user_by_oidc_subject("google:42")
            .await
            .unwrap()
            .is_none());

        store
            .set_user_oidc_subject(user.id, Some("google:42"), "oidc:flow")
            .await
            .unwrap();

        // Roundtrip through the lookup (also proves the 0023 index works).
        let bound = store
            .get_user_by_oidc_subject("google:42")
            .await
            .unwrap()
            .expect("binding must be findable by subject");
        assert_eq!(bound.id, user.id);
        assert_eq!(bound.email, "oidc@example.com");
        assert_eq!(
            store.get_user_oidc_subject(user.id).await.unwrap(),
            Some("google:42".to_string())
        );

        // A different provider namespace can share the raw subject id.
        assert!(store
            .get_user_by_oidc_subject(&sovereign_auth::oidc::subject_key(
                sovereign_auth::oidc::Provider::GitHub,
                "42"
            ))
            .await
            .unwrap()
            .is_none());

        // Unbind clears the column and is audited.
        store
            .set_user_oidc_subject(user.id, None, "cli:test")
            .await
            .unwrap();
        assert!(store
            .get_user_oidc_subject(user.id)
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get_user_by_oidc_subject("google:42")
            .await
            .unwrap()
            .is_none());

        let events = store.query_audit(Default::default()).await.unwrap();
        let mut bind_events: Vec<&str> = events
            .iter()
            .filter(|e| {
                e.payload.get("event").and_then(|v| v.as_str()) == Some("bind_oidc")
                    || e.payload.get("event").and_then(|v| v.as_str()) == Some("unbind_oidc")
            })
            .map(|e| e.payload["event"].as_str().unwrap_or("?"))
            .collect();
        bind_events.sort_unstable();
        assert_eq!(bind_events, ["bind_oidc", "unbind_oidc"]);
    }

    #[tokio::test]
    async fn oidc_subject_is_unique_across_users() {
        let store = test_store().await;

        let a = store
            .create_user(NewUser {
                email: "a@example.com".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();
        let b = store
            .create_user(NewUser {
                email: "b@example.com".into(),
                role: UserRole::Readonly,
            })
            .await
            .unwrap();

        store
            .set_user_oidc_subject(b.id, Some("github:7"), "test")
            .await
            .unwrap();

        // Binding the same subject to another user must fail loudly —
        // otherwise the login flow could silently re-point a subject
        // from the legitimate holder to an attacker-controlled row.
        let err = store
            .set_user_oidc_subject(a.id, Some("github:7"), "test")
            .await;
        assert!(err.is_err(), "double-bind must be rejected");

        // The legitimate holder keeps the subject, unchanged.
        let still_b = store
            .get_user_by_oidc_subject("github:7")
            .await
            .unwrap()
            .expect("original binding survives");
        assert_eq!(still_b.id, b.id);
        assert!(store.get_user_oidc_subject(a.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oidc_subject_set_fails_for_unknown_user() {
        let store = test_store().await;
        let result = store
            .set_user_oidc_subject(sovereign_core::domain::UserId::generate(), Some("g:1"), "t")
            .await;
        assert!(result.is_err());
        assert!(store
            .get_user_disabled_at(sovereign_core::domain::UserId::generate())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn oidc_disabled_at_roundtrip() {
        let store = test_store().await;
        let user = store
            .create_user(NewUser {
                email: "dis@example.com".into(),
                role: UserRole::Developer,
            })
            .await
            .unwrap();

        assert!(store.get_user_disabled_at(user.id).await.unwrap().is_none());

        let at = Timestamp::now();
        store.disable_user(user.id, at, "test").await.unwrap();
        assert_eq!(store.get_user_disabled_at(user.id).await.unwrap(), Some(at));

        store.enable_user(user.id, "test").await.unwrap();
        assert!(store.get_user_disabled_at(user.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn user_disable_enable() {
        let store = test_store().await;

        let user = store
            .create_user(NewUser {
                email: "bob@example.com".into(),
                role: UserRole::Developer,
            })
            .await
            .unwrap();

        // Disable.
        store
            .disable_user(user.id, Timestamp::now(), "test")
            .await
            .unwrap();

        // Enable.
        store.enable_user(user.id, "test").await.unwrap();

        // Disable again.
        store
            .disable_user(user.id, Timestamp::now(), "test")
            .await
            .unwrap();

        // Double-disable fails.
        let result = store.disable_user(user.id, Timestamp::now(), "test").await;
        assert!(result.is_err());

        // disable/enable are audited (account lifecycle events).
        let events = store.query_audit(Default::default()).await.unwrap();
        let lifecycle: Vec<&str> = events
            .iter()
            .filter_map(|e| e.payload.get("event").and_then(|v| v.as_str()))
            .filter(|ev| *ev == "disable" || *ev == "enable")
            .collect();
        assert_eq!(lifecycle, ["disable", "enable", "disable"]);
        assert!(events
            .iter()
            .any(
                |e| e.payload.get("event").and_then(|v| v.as_str()) == Some("disable")
                    && e.actor == "test"
            ));
    }

    #[tokio::test]
    async fn api_token_crud() {
        let store = test_store().await;

        let user = store
            .create_user(NewUser {
                email: "ci@example.com".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();

        let now = Timestamp::now();

        // Create token.
        let tok = store
            .create_api_token(
                user.id,
                "deploy-key",
                "abc123hash",
                "app.deploy,secret.read",
                now,
                None,
            )
            .await
            .unwrap();
        assert_eq!(tok.name, "deploy-key");
        assert_eq!(tok.scopes, "app.deploy,secret.read");

        // List tokens.
        let tokens = store.list_api_tokens(user.id).await.unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].name, "deploy-key");

        // Get by name.
        let found = store.get_api_token(user.id, "deploy-key").await.unwrap();
        assert!(found.is_some());

        // Duplicate name fails.
        let dup = store
            .create_api_token(user.id, "deploy-key", "otherhash", "app.deploy", now, None)
            .await;
        assert!(dup.is_err());

        // Delete.
        store
            .delete_api_token(user.id, "deploy-key", "test")
            .await
            .unwrap();
        let tokens = store.list_api_tokens(user.id).await.unwrap();
        assert!(tokens.is_empty());

        // Revocation is a security event: audited in the same tx.
        let events = store.query_audit(Default::default()).await.unwrap();
        assert!(
            events.iter().any(|e| {
                e.payload.get("event").and_then(|v| v.as_str()) == Some("token_revoke")
                    && e.target.as_deref() == Some("token:deploy-key")
                    && e.actor == "test"
            }),
            "expected token_revoke audit event, got {events:?}"
        );

        // Delete nonexistent fails.
        let result = store.delete_api_token(user.id, "nonexistent", "test").await;
        assert!(result.is_err());
    }

    /// Expired login tokens are pruned; future and never-expiring ones
    /// survive. Regression guard for the unbounded `api_token` growth:
    /// every login mints a 30-day row, so without pruning the table grew
    /// forever. Safe because the auth middleware rejects expired rows.
    #[tokio::test]
    async fn prune_expired_api_tokens_removes_only_expired() {
        let store = test_store().await;

        let user = store
            .create_user(NewUser {
                email: "prune@example.com".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();

        let now = Timestamp::now();
        let past = now - Timestamp(3600); // expired an hour ago
        let future = now + Timestamp(3600 * 24 * 30); // 30 days out

        // An expired login token (the accumulating case).
        store
            .create_api_token(
                user.id,
                "login-old",
                "h1",
                "api",
                now - Timestamp(86_400),
                Some(past),
            )
            .await
            .unwrap();
        // A still-valid login token.
        store
            .create_api_token(user.id, "login-live", "h2", "api", now, Some(future))
            .await
            .unwrap();
        // A never-expiring operator token (expires_at = NULL) — must survive.
        store
            .create_api_token(user.id, "ci-deploy-key", "h3", "app.deploy", now, None)
            .await
            .unwrap();

        // Prune as of `now`: only `login-old` is expired.
        let pruned = store.prune_expired_api_tokens(now).await.unwrap();
        assert_eq!(pruned, 1, "exactly the one expired token is pruned");

        let remaining: Vec<String> = store
            .list_api_tokens(user.id)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(
            remaining.contains(&"login-live".to_string()),
            "future token kept"
        );
        assert!(
            remaining.contains(&"ci-deploy-key".to_string()),
            "NULL-expiry token kept"
        );
        assert!(
            !remaining.contains(&"login-old".to_string()),
            "expired token removed"
        );

        // Pruning again is a no-op and does not write a second audit event.
        let pruned_again = store.prune_expired_api_tokens(now).await.unwrap();
        assert_eq!(pruned_again, 0, "idempotent: nothing left to prune");

        // The prune wrote exactly one summary audit event (not one per run).
        let events = store.query_audit(Default::default()).await.unwrap();
        let prune_events = events
            .iter()
            .filter(|e| {
                e.payload.get("event").and_then(|v| v.as_str()) == Some("token_prune_expired")
            })
            .count();
        assert_eq!(
            prune_events, 1,
            "one audit event for the single non-empty prune"
        );
    }

    #[tokio::test]
    async fn duplicate_email_rejected() {
        let store = test_store().await;

        store
            .create_user(NewUser {
                email: "dup@example.com".into(),
                role: UserRole::Admin,
            })
            .await
            .unwrap();

        let result = store
            .create_user(NewUser {
                email: "dup@example.com".into(),
                role: UserRole::Readonly,
            })
            .await;
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod vacuum_into_path_tests {
    //! Regression tests for audit item 1.3: vacuum_into path safety.
    //!
    //! The previous implementation embedded the target path in a
    //! SQL string literal with only single-quote escaping, allowing
    //! a malicious caller to redirect VACUUM INTO to arbitrary
    //! filesystem locations. The new implementation rejects
    //! non-absolute paths, paths with traversal segments, paths
    //! with control characters, and paths that would clobber the
    //! live database.

    use super::*;

    async fn test_store(label: &str) -> SqliteState {
        // Each test gets its own in-memory named DB so the
        // migration runner doesn't race with sibling tests.
        let name = format!("vacuum_test_{}_{}", label, std::process::id());
        SqliteState::open_in_memory_named(&name).await.unwrap()
    }

    #[tokio::test]
    async fn rejects_relative_path() {
        let store = test_store("rejects_relative").await;
        let result = store
            .vacuum_into(std::path::Path::new("rel/backup.db"))
            .await;
        assert!(result.is_err(), "relative path must be rejected");
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("must be absolute"), "got: {msg}");
    }

    #[tokio::test]
    async fn rejects_parent_dir_traversal() {
        let store = test_store("rejects_traversal").await;
        let result = store
            .vacuum_into(std::path::Path::new("/tmp/../etc/passwd"))
            .await;
        assert!(result.is_err(), "traversal path must be rejected");
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("'..'"), "got: {msg}");
    }

    #[tokio::test]
    async fn rejects_newline_in_path() {
        let store = test_store("rejects_newline").await;
        let result = store
            .vacuum_into(std::path::Path::new("/tmp/bad\npath.db"))
            .await;
        assert!(result.is_err(), "newline-bearing path must be rejected");
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("NUL or newline"), "got: {msg}");
    }

    #[tokio::test]
    async fn rejects_live_db_filename() {
        let store = test_store("rejects_live_db").await;
        let result = store
            .vacuum_into(std::path::Path::new("/tmp/sovereign.db"))
            .await;
        assert!(
            result.is_err(),
            "path ending in sovereign.db must be rejected"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("live database"), "got: {msg}");
    }

    // --- authorization invariants (Slice 0-C) -------------------------

    #[tokio::test]
    async fn disabling_a_user_revokes_every_token() {
        let store = test_store("disable_revokes").await;
        let user = store
            .create_user(NewUser {
                email: "revoke@example.com".into(),
                role: UserRole::Developer,
            })
            .await
            .unwrap();
        let (_raw, hash) = sovereign_auth_token_hash_for_test();
        store
            .create_api_token(
                user.id,
                "t",
                &hash,
                "app.deploy",
                Timestamp::now(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(store.list_api_tokens(user.id).await.unwrap().len(), 1);

        store
            .disable_user(user.id, Timestamp::now(), "test")
            .await
            .unwrap();
        assert!(
            store.list_api_tokens(user.id).await.unwrap().is_empty(),
            "disabled accounts must not keep live tokens"
        );
    }

    /// A deterministic 64-hex string stands in for sha256(token); the
    /// storage layer never interprets it.
    fn sovereign_auth_token_hash_for_test() -> (String, String) {
        ("raw-token".to_string(), "a".repeat(64))
    }

    #[tokio::test]
    async fn last_active_owner_cannot_be_disabled_or_demoted() {
        let store = test_store("last_owner").await;
        let owner = store
            .create_user(NewUser {
                email: "owner@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();

        let err = store
            .disable_user(owner.id, Timestamp::now(), "test")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("last active Owner"), "got: {err}");

        let err = store
            .set_user_role(owner.id, UserRole::Readonly, "test")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("last active Owner"), "got: {err}");

        // With a second owner both operations become legal.
        let second = store
            .create_user(NewUser {
                email: "owner2@example.com".into(),
                role: UserRole::Owner,
            })
            .await
            .unwrap();
        store
            .set_user_role(owner.id, UserRole::Readonly, "test")
            .await
            .unwrap();
        // `second` is now the only active Owner, so it is protected.
        assert!(store
            .disable_user(second.id, Timestamp::now(), "test")
            .await
            .is_err());
        // Promoting the demoted user back restores two owners.
        store
            .set_user_role(owner.id, UserRole::Owner, "test")
            .await
            .unwrap();
        store
            .disable_user(second.id, Timestamp::now(), "test")
            .await
            .unwrap();
    }

    /// W4 regression: pruning used to `DELETE FROM audit_event`, which
    /// the append-only trigger rejects — so any prune that selected a
    /// row failed. Prune must delete the backup row and keep the trail.
    #[tokio::test]
    async fn pruning_backups_preserves_the_audit_trail() {
        let store = test_store("prune_audit").await;
        let first = store
            .begin_backup(
                sovereign_core::domain::NewBackup {
                    target: "s3://bucket/first".into(),
                },
                "test",
            )
            .await
            .unwrap();
        store
            .begin_backup(
                sovereign_core::domain::NewBackup {
                    target: "s3://bucket/second".into(),
                },
                "test",
            )
            .await
            .unwrap();

        let deleted = store
            .prune_backups(Some(1), None, "test")
            .await
            .expect("prune must not fight the append-only audit trigger");
        assert_eq!(deleted.len(), 1, "keep_last=1 must delete exactly one");

        let events = store.query_audit(Default::default()).await.unwrap();
        // Both rows share a timestamp; whichever was pruned, its audit
        // events must still be present.
        let target = format!("backup:{}", deleted[0]);
        let _ = first;
        assert!(
            events
                .iter()
                .any(|e| e.target.as_deref() == Some(target.as_str())),
            "the pruned backup's audit events must survive: {events:?}"
        );
        assert!(
            events.iter().any(|e| e.kind == sovereign_core::domain::kind::BACKUP_PRUNE),
            "the prune itself must be audited"
        );
    }

    #[tokio::test]
    async fn backup_set_and_epoch_guard_lifecycle() {
        use sovereign_core::domain::{
            ArtifactKind, BackupArtifact, BackupArtifactId, BackupScope, BackupSet,
            BackupSetId, BackupSetState,
        };

        let store = test_store("backup_set_lifecycle").await;

        // 1. Check data epoch starts at 0
        let epoch = store.get_data_epoch().await.unwrap();
        assert_eq!(epoch, 0);

        // 2. Increment data epoch
        let next_epoch = store.increment_data_epoch().await.unwrap();
        assert_eq!(next_epoch, 1);

        // 3. Create a BackupSet with 3 artifacts
        let set_id = BackupSetId::generate();
        let set = BackupSet {
            id: set_id,
            scope: BackupScope::State,
            app_id: None,
            data_epoch: 1,
            state: BackupSetState::Complete,
            manifest_json: "{\"test\":true}".to_string(),
            created_at: Timestamp::now(),
            completed_at: Some(Timestamp::now()),
            verified_at: None,
        };

        let artifacts = vec![
            BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Sqlite,
                target: "state".to_string(),
                sink_key: format!("{set_id}/state.db"),
                sha256: "a".repeat(64),
                size_bytes: 1024,
                created_at: Timestamp::now(),
            },
            BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Config,
                target: "config".to_string(),
                sink_key: format!("{set_id}/config.tar"),
                sha256: "b".repeat(64),
                size_bytes: 2048,
                created_at: Timestamp::now(),
            },
            BackupArtifact {
                id: BackupArtifactId::generate(),
                set_id,
                kind: ArtifactKind::Volume,
                target: "volume:data".to_string(),
                sink_key: format!("{set_id}/vol.tar"),
                sha256: "c".repeat(64),
                size_bytes: 4096,
                created_at: Timestamp::now(),
            },
        ];

        let created = store
            .create_backup_set(set, artifacts.clone(), "test")
            .await
            .unwrap();
        assert_eq!(created.id, set_id);

        // 4. Retrieve and verify
        let fetched = store.get_backup_set(set_id).await.unwrap().unwrap();
        assert_eq!(fetched.state, BackupSetState::Complete);

        let listed_artifacts = store.list_backup_artifacts(set_id).await.unwrap();
        assert_eq!(listed_artifacts.len(), 3);

        // 5. Update state to Verified
        let updated = store
            .update_backup_set_state(set_id, BackupSetState::Verified, "test")
            .await
            .unwrap();
        assert_eq!(updated.state, BackupSetState::Verified);
        assert!(updated.verified_at.is_some());

        // 6. Delete backup set (cascades to artifacts)
        store.delete_backup_set(set_id, "test").await.unwrap();
        assert!(store.get_backup_set(set_id).await.unwrap().is_none());
        assert!(store.list_backup_artifacts(set_id).await.unwrap().is_empty());
    }

    /// T5: the operational retention sweep removes old rows from the
    /// bounded-growth tables, keeps fresh rows, keeps the newest
    /// update-history rows rollback needs, and never touches the
    /// append-only audit trail.
    #[tokio::test]
    async fn retention_prunes_operational_tables_and_preserves_audit() {
        use sovereign_core::domain::{
            kind, AppEnv, AppMetric, AuditEvent, NewApp,
        };
        use sovereign_core::ports::UpdateRecord;

        let store = test_store("retention").await;
        let app = store
            .create_app(
                NewApp {
                    name: "retention".into(),
                    owner: "test".into(),
                    env: AppEnv::Dev,
                    config_yaml: "name: retention".into(),
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();

        let now = Timestamp::now();
        let old = now - Timestamp(90 * 24 * 3600);
        let cutoff = now - Timestamp(30 * 24 * 3600);

        for (window_end, cpu) in [(old, 1.0f32), (now, 2.0f32)] {
            store
                .append_app_metric(AppMetric {
                    id: None,
                    app_id: app.id,
                    window_start: window_end - Timestamp(300),
                    window_end,
                    p50_cpu_pct: cpu,
                    p95_cpu_pct: cpu,
                    p99_cpu_pct: cpu,
                    p50_rss_mib: 10,
                    p95_rss_mib: 10,
                    p99_rss_mib: 10,
                    p99_rps: 0.0,
                    throttle_count: 0,
                })
                .await
                .unwrap();
        }

        let channel = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO notifier_channel (id, label, kind, config_json, enabled, created_at) \
             VALUES (?, 'retention-test', 'log', '{}', 1, ?)",
        )
        .bind(&channel.as_bytes()[..])
        .bind(now.as_secs())
        .execute(&store.pool)
        .await
        .unwrap();
        for ts in [old, now] {
            sqlx::query(
                "INSERT INTO notifier_event \
                 (channel_id, severity, title, body, status, latency_ms, ts) \
                 VALUES (?, 'info', 't', 'b', 'ok', 1, ?)",
            )
            .bind(&channel.as_bytes()[..])
            .bind(ts.as_secs())
            .execute(&store.pool)
            .await
            .unwrap();
        }

        // 13 update rows: 12 old, 1 recent. The ten newest must
        // survive regardless of age; three old ones are pruned.
        for i in 0..12 {
            store
                .record_update(&UpdateRecord {
                    from_version: format!("0.0.{i}"),
                    to_version: format!("0.0.{}", i + 1),
                    channel: "stable".into(),
                    sha256: format!("{i:064}"),
                    applied_at: chrono::DateTime::from_timestamp(old.as_secs() + i, 0)
                        .unwrap()
                        .to_rfc3339(),
                    backup_path: format!("/backups/{i}"),
                    rolled_back_at: None,
                    rolled_back_from: None,
                    rollback_reason: None,
                    rolled_back_by: None,
                })
                .await
                .unwrap();
        }
        store
            .record_update(&UpdateRecord {
                from_version: "0.0.12".into(),
                to_version: "0.0.13".into(),
                channel: "stable".into(),
                sha256: "f".repeat(64),
                applied_at: chrono::DateTime::from_timestamp(now.as_secs(), 0)
                    .unwrap()
                    .to_rfc3339(),
                backup_path: "/backups/13".into(),
                rolled_back_at: None,
                rolled_back_from: None,
                rollback_reason: None,
                rolled_back_by: None,
            })
            .await
            .unwrap();

        // Login-throttle ledger rows (B8): only the old one prunes.
        for ts in [old, now] {
            sqlx::query(
                "INSERT INTO login_failure (email, ip, ts) \
                 VALUES ('alice@example.com', '203.0.113.9', ?)",
            )
            .bind(ts.as_secs())
            .execute(&store.pool)
            .await
            .unwrap();
        }

        store
            .append_audit(AuditEvent {
                id: None,
                ts: old,
                actor: "test".into(),
                kind: kind::UPDATE_APPLY,
                target: Some("update:0.0.1".into()),
                payload: serde_json::json!({"action": "apply"}),
                policy_decision: None,
            })
            .await
            .unwrap();
        let audit_before = store.count_audit().await.unwrap();

        let report = store.prune_operational(cutoff).await.unwrap();
        assert_eq!(report.app_metric, 1, "only the 90-day-old window");
        assert_eq!(report.notifier_event, 1, "only the 90-day-old delivery");
        assert_eq!(report.join_token, 0, "no join tokens seeded");
        assert_eq!(report.certificate_operations, 0, "no certificate ops seeded");
        assert_eq!(
            report.update_history, 3,
            "old rows outside the newest-10 floor are pruned"
        );
        assert_eq!(
            report.login_failure, 1,
            "only the 90-day-old throttle row prunes"
        );
        assert_eq!(report.total(), 6);

        assert_eq!(
            store.count_audit().await.unwrap(),
            audit_before,
            "retention must never delete audit evidence"
        );
        assert_eq!(
            store.list_updates(100).await.unwrap().len(),
            10,
            "the rollback floor keeps the ten newest updates"
        );
        let metrics = store.list_app_metrics(app.id, 10).await.unwrap();
        assert_eq!(metrics.len(), 1, "the fresh metric survives");
    }

    /// B8: failed logins are durable rows (a restart cannot reset
    /// them), the account window is independent of the IP window, and
    /// an administrative clear is audited while the success reset is
    /// not.
    #[tokio::test]
    async fn login_failures_are_durable_and_clear_is_audited() {
        use sovereign_core::domain::LoginThrottleState;

        let store = test_store("login_throttle").await;
        let now = Timestamp::now();
        let hour_ago = now - Timestamp(3600);
        let quarter_ago = now - Timestamp(900);
        let email = "alice@example.com";
        let ip = "198.51.100.7";

        let fresh = store
            .login_throttle_state(email, ip, hour_ago, quarter_ago)
            .await
            .unwrap();
        assert_eq!(fresh, LoginThrottleState::default());

        // A failure 20 minutes old is outside the account window but
        // inside the IP window: it counts for the IP only.
        store
            .record_login_failure(email, ip, now - Timestamp(1200), quarter_ago)
            .await
            .unwrap();

        let mut count = 0;
        for _ in 0..9 {
            count = store
                .record_login_failure(email, ip, now, quarter_ago)
                .await
                .unwrap();
        }
        assert_eq!(count, 9, "the 20-minute-old row is outside the window");

        // Re-reading after the writes is the restart test: the counts
        // come from rows, not process memory.
        let state = store
            .login_throttle_state(email, ip, hour_ago, quarter_ago)
            .await
            .unwrap();
        assert_eq!(state.account_failures, 9);
        assert_eq!(state.ip_failures, 10, "includes the older attempt");
        assert_eq!(state.last_account_failure, Some(now));

        let count = store
            .record_login_failure(email, ip, now, quarter_ago)
            .await
            .unwrap();
        assert_eq!(count, 10, "the tenth recent failure trips lockout");

        let cleared = store
            .clear_login_failures(email, Some("cli"))
            .await
            .unwrap();
        assert_eq!(cleared, 11, "every row for the account is removed");
        assert_eq!(
            store
                .login_throttle_state(email, ip, hour_ago, quarter_ago)
                .await
                .unwrap(),
            LoginThrottleState::default()
        );

        let events = store.query_audit(Default::default()).await.unwrap();
        let unlock = events
            .iter()
            .find(|e| e.payload.get("event").and_then(|v| v.as_str()) == Some("unlock"))
            .unwrap_or_else(|| panic!("unlock must be audited; got {events:?}"));
        assert_eq!(unlock.actor, "cli");
        assert_eq!(unlock.payload["cleared_failures"], 11);

        // The self-service reset on a successful login clears without
        // writing an unlock audit event.
        store
            .record_login_failure(email, ip, now, quarter_ago)
            .await
            .unwrap();
        assert_eq!(store.clear_login_failures(email, None).await.unwrap(), 1);
        let events = store.query_audit(Default::default()).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.payload.get("event").and_then(|v| v.as_str()) == Some("unlock"))
                .count(),
            1,
            "a success reset is not an administrative unlock"
        );
    }
}

#[cfg(test)]
mod p19_queue_capacity_tests {
    use super::*;
    use sovereign_core::domain::NewJob;
    use sovereign_core::error::AppError;
    use sovereign_core::ports::jobs::JobPort;

    #[tokio::test]
    async fn global_live_job_cap_refuses_before_insert_but_preserves_idempotent_retry() {
        let mut store = SqliteState::open_in_memory().await.unwrap();
        store.max_live_jobs = 1;

        let first = store
            .submit_job(NewJob::new("test.capacity", "operator").idempotent("capacity-idem-key"))
            .await
            .unwrap();
        let duplicate = store
            .submit_job(NewJob::new("test.capacity", "operator").idempotent("capacity-idem-key"))
            .await
            .unwrap();
        assert_eq!(duplicate.id, first.id);

        let error = store
            .submit_job(NewJob::new("test.capacity", "operator").idempotent("different-key"))
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Overloaded { capacity: "jobs", .. }));
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job WHERE state = 'queued'")
            .fetch_one(store.pool()).await.unwrap();
        assert_eq!(queued, 1, "rejected job must not be inserted");
    }
}
