//! Durable route-desired state for the reconciler loop (V0.6
//! hosting blueprint §5.3, invariant 1).
//!
//! The reconciler's core promise is *checkpoint-before-attempt*:
//! before any call that mutates the proxy engine, the desired route
//! set and its generation are persisted. A crash between "wrote the
//! config" and "recorded that I did" then surfaces on the next tick
//! as "applied_generation < generation", not as silent divergence
//! between the database and the serving configuration.
//!
//! Deliberately a separate port from [`crate::ports::StoragePort`],
//! for the same reason [`crate::ports::CertificateStorePort`] is:
//! the storage trait is already the widest surface in the system and
//! every test mock implements it; a two-method durability contract
//! for exactly one background loop should not force every mock to
//! grow the methods.
//!
//! The state is a per-daemon singleton: the daemon runs one
//! reconciler against one ingress engine (invariant: one engine per
//! public listener), so there is nothing to key rows by.

use async_trait::async_trait;

use crate::error::AppError;
use crate::ports::proxy::DesiredRoute;

/// The persisted route intent.
///
/// * `generation` — the generation of the last checkpointed desired
///   set. Monotonically increasing; a new desired content always
///   bumps it.
/// * `applied_generation` — the highest generation an engine has
///   been *verified* serving (via `ProxyPort::inspect`, not merely
///   "the apply call returned Ok"). Less than `generation` means
///   either an interrupted attempt or a failed one; the reconciler
///   re-attempts on every tick until they match.
/// * `desired` — the checkpointed route set itself, so a re-attempt
///   after a restart delivers what was intended before the crash,
///   not whatever the inventory happens to derive at resume time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteState {
    pub generation: i64,
    pub applied_generation: i64,
    pub desired: Vec<DesiredRoute>,
}

#[async_trait]
pub trait ProxyStatePort: Send + Sync {
    /// The singleton row, or `None` when this daemon has never
    /// checkpointed a route set.
    async fn load_route_state(&self) -> Result<Option<RouteState>, AppError>;

    /// Persist `routes` as the desired set for `generation` BEFORE
    /// any engine mutation. Semantics:
    ///   * `generation` equal to the stored one replaces the stored
    ///     set (re-checkpointing the same pending intent — allowed so
    ///     a retry path stays uniform);
    ///   * `generation` lower than the stored one is refused with
    ///     `Validation` — intent never moves backwards, and since
    ///     `applied_generation <= generation`, a backwards write
    ///     could only claim credit for superseded intent.
    async fn save_desired_routes(&self, generation: i64, routes: &[DesiredRoute])
        -> Result<(), AppError>;

    /// Record that an engine has been verified serving `generation`.
    /// Idempotent (never moves `applied_generation` backwards);
    /// refuses with `Validation` when `generation` exceeds the
    /// stored `generation` — claiming credit for an intent that was
    /// never checkpointed is exactly the lie invariant 1 prevents.
    async fn mark_routes_applied(&self, generation: i64) -> Result<(), AppError>;
}
