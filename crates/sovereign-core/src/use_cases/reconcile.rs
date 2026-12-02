// The routing reconciler (V0.6 hosting blueprint §5.3) — the daemon's
// background convergence loop.
//
// Deploys and rollbacks patch the proxy one route at a time; the
// reconciler is what makes the *system* correct rather than the last
// command correct. On every tick it:
//
//   1. derives the route set the inventory implies
//      (apps x hostnames x the current healthy deployment's host
//      port) — the inventory is the single source of truth;
//   2. compares against the persisted intent (`ProxyStatePort`);
//   3. checkpoints a new generation BEFORE touching the engine
//      (invariant 1 — a crash mid-apply resumes from the checkpoint,
//      not from a guess);
//   4. delivers the whole set via `ProxyPort::apply_candidate` — one
//      atomic converge, never per-route patching;
//   5. verifies the engine's own observation (`inspect`) matches the
//      intent, and only then credits the generation as applied. A
//      failed apply or a failed verification leaves
//      `applied_generation < generation`, which the next tick
//      re-attempts; the working configuration stays live throughout
//      (invariant 5's route-side twin).
//
// The certificate renewal sweep (§4.3) rides the same tick: an
// `Active` certificate whose `not_after` has entered the renewal
// window moves to `RenewalDue` durably, so the (future) issuance
// worker can be stateless and the daemon can crash between sweeps
// without losing the intent.
//
// Unit tests for this module live in
// `sovereign-storage-sqlite/tests/route_reconcile_integration.rs` —
// the loop needs a real `StoragePort` and a real checkpoint table,
// and sovereign-core must not depend on the storage adapter.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::domain::{
    AppStatus, AuditEvent, AuditKind, CertificateStatus, DeploymentStatus, RouteObservation,
    Timestamp,
};
use crate::error::AppError;
use crate::ports::{
    default_v0_host, ensure_upstream_port_allowed, CertificateEvent, CertificateStorePort,
    DesiredRoute, ProxyPort, ProxyStatePort, RateLimit, StoragePort,
};

/// The audit actor for everything this module writes.
pub const RECONCILE_ACTOR: &str = "system:reconciler";

/// How long before `not_after` a certificate enters renewal. ACME
/// certificates are 90 days; 20 days is the conventional "renew at
/// ~30 days remaining" margin, and it is generous enough that a
/// daemon restarting daily still has days of runway.
pub const RENEWAL_WINDOW_SECS: i64 = 20 * 24 * 3600;

#[derive(Debug, Clone)]
pub struct ReconcileConfig {
    /// Time between ticks when the last tick succeeded.
    pub interval: Duration,
    /// Ceiling for the exponential backoff after failing ticks.
    pub max_backoff: Duration,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(15),
            max_backoff: Duration::from_secs(5 * 60),
        }
    }
}

/// What one `reconcile_once` tick did. Returned instead of logged so
/// the tests (and a future `sovereign hosting status`) can assert on
/// the behavior, not the prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Nothing has ever been checkpointed and the inventory implies
    /// no routes — the engine is left completely untouched.
    NothingToDo,
    /// The engine was already serving the persisted intent; no write
    /// and no apply happened.
    InSync { generation: i64 },
    /// This tick checkpointed and/or delivered `generation` and the
    /// engine was verified serving it afterwards.
    Applied { generation: i64, routes: usize },
}

/// Derive the route set the inventory implies.
///
/// A route exists for `(host, host_port)` when:
///   * the app is not `Archived` (`Draining` still serves traffic —
///     its last version must stay reachable);
///   * the app has a current deployment (by definition `Healthy`,
///     see `select_current_deployment`) with a recorded `host_port`;
///   * the host port passes `ensure_upstream_port_allowed` — a
///     deployment that somehow captured a platform-reserved port is
///     skipped with a warning, not published to the internet.
///
/// Hosts are the app's registered domains, falling back to the
/// `default_v0_host` name so an app with no explicit domain is still
/// reachable. Output is sorted by host: two runs of the same
/// inventory produce the same bytes, which is what makes
/// generation-vs-content comparison meaningful.
pub async fn derive_desired_routes(
    storage: &dyn StoragePort,
) -> Result<Vec<DesiredRoute>, AppError> {
    let inventory = storage.route_inventory().await?;
    let mut routes = Vec::with_capacity(inventory.len());
    for row in inventory {
        if row.app_status == AppStatus::Archived {
            continue;
        }
        let Some(host_port) = row.host_port else {
            continue;
        };
        if let Err(error) = ensure_upstream_port_allowed(host_port) {
            warn!(
                app = %row.app_name,
                host_port,
                error = %error,
                "reconciler: deployment host port is platform-reserved; refusing to route it"
            );
            continue;
        }
        let host = match row.hostname {
            Some(hostname) => hostname,
            None => default_v0_host(&row.app_id.to_string()),
        };
        let host = crate::ports::proxy::normalize_host(&host)?;
        let limit = match (row.rate_limit_rps, row.rate_limit_burst) {
            (Some(rps), Some(burst)) => Some(RateLimit { rps, burst }),
            _ => None,
        };
        routes.push(DesiredRoute {
            host,
            upstream_port: host_port,
            timeout_secs: row.route_timeout_secs,
            limit,
        });
    }
    // Refuse duplicate hosts pointing to conflicting upstream ports (T10 conformance row 3).
    let mut seen = std::collections::HashMap::new();
    let mut deduped = Vec::with_capacity(routes.len());
    for route in routes {
        if let Some(&existing_port) = seen.get(&route.host) {
            if existing_port != route.upstream_port {
                return Err(AppError::ConflictMessage {
                    resource: "route host",
                    reason: format!("duplicate host {} points to conflicting upstream ports", route.host),
                });
            }
        } else {
            seen.insert(route.host.clone(), route.upstream_port);
            deduped.push(route);
        }
    }
    deduped.sort_by(|a, b| a.host.cmp(&b.host).then(a.upstream_port.cmp(&b.upstream_port)));
    Ok(deduped)
}

/// `(host, port)` set of what the engine says it is serving, for
/// drift comparison. Hostnames are lowercased on both sides (the
/// engine normalizes; the inventory may predate that); an
/// observation whose upstream cannot be parsed to a port keeps its
/// host with `None` so it still shows up as drift rather than being
/// silently dropped.
type RouteComparisonTuple = (String, Option<u16>, Option<u32>, Option<RateLimit>);

fn observed_set(
    observations: &[RouteObservation],
) -> BTreeSet<RouteComparisonTuple> {
    observations
        .iter()
        .map(|o| {
            let port = o
                .upstream
                .as_deref()
                .and_then(|u| u.rsplit(':').next())
                .and_then(|p| p.parse::<u16>().ok());
            (o.host.to_lowercase(), port, o.timeout_secs, o.limit)
        })
        .collect()
}

fn desired_set(
    routes: &[DesiredRoute],
) -> BTreeSet<RouteComparisonTuple> {
    routes
        .iter()
        .map(|r| {
            (
                r.host.to_lowercase(),
                Some(r.upstream_port),
                r.timeout_secs,
                r.limit,
            )
        })
        .collect()
}

/// The reconciler itself. Cheap to construct; `run` loops until the
/// cancel token is tripped.
pub struct RoutingReconciler {
    storage: Arc<dyn StoragePort>,
    route_state: Arc<dyn ProxyStatePort>,
    proxy: Arc<dyn ProxyPort>,
    /// When set, every tick also sweeps the certificate inventory
    /// for renewal-window entries (§4.3). The sweep rides the route
    /// loop: one background task, one lifetime, one cancel token.
    certs: Option<Arc<dyn CertificateStorePort>>,
    config: ReconcileConfig,
    wake: Arc<tokio::sync::Notify>,
}

impl RoutingReconciler {
    pub fn new(
        storage: Arc<dyn StoragePort>,
        route_state: Arc<dyn ProxyStatePort>,
        proxy: Arc<dyn ProxyPort>,
        config: ReconcileConfig,
    ) -> Self {
        Self {
            storage,
            route_state,
            proxy,
            certs: None,
            config,
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Wake notification handle so route events can wake the reconciler immediately.
    pub fn wake_handle(&self) -> Arc<tokio::sync::Notify> {
        self.wake.clone()
    }

    /// Attach the certificate inventory this loop will sweep.
    pub fn with_certificate_store(mut self, certs: Arc<dyn CertificateStorePort>) -> Self {
        self.certs = Some(certs);
        self
    }

    /// One full tick. Public so the tests and `sovereign hosting
    /// reconcile` (one-shot CLI) can drive it without a loop.
    pub async fn reconcile_once(&self) -> Result<ReconcileOutcome, AppError> {
        let derived = derive_desired_routes(self.storage.as_ref()).await?;
        let stored = self.route_state.load_route_state().await?;

        // Decide the generation to deliver, and whether delivery is
        // needed at all.
        let (generation, desired) = match stored {
            None => {
                if derived.is_empty() {
                    return Ok(ReconcileOutcome::NothingToDo);
                }
                (1i64, derived)
            }
            Some(s) if s.desired == derived => {
                if s.applied_generation == s.generation && self.live_matches(&s.desired).await? {
                    return Ok(ReconcileOutcome::InSync {
                        generation: s.generation,
                    });
                }
                // Either the last attempt failed before it could be
                // credited, or the engine drifted from what it was
                // verified serving. Re-deliver the SAME generation:
                // the intent did not change, only the world did.
                (s.generation, derived)
            }
            Some(s) => (s.generation + 1, derived),
        };

        // Invariant 1: the checkpoint is written before the engine
        // is touched, so a crash here is resumable, not invisible.
        self.route_state
            .save_desired_routes(generation, &desired)
            .await?;

        self.deliver(generation, &desired).await?;

        self.route_state.mark_routes_applied(generation).await?;
        // Best-effort: the generation is already credited, and
        // failing the tick over a lost audit row would re-attempt a
        // delivery that is verified live.
        let _ = self.audit(
            "route_applied",
            serde_json::json!({
                "generation": generation,
                "routes": desired.len(),
            }),
        )
        .await;

        Ok(ReconcileOutcome::Applied {
            generation,
            routes: desired.len(),
        })
    }

    /// Ask the engine what it serves and compare against intent.
    async fn live_matches(&self, desired: &[DesiredRoute]) -> Result<bool, AppError> {
        let snapshot = self.proxy.inspect().await?;
        Ok(observed_set(&snapshot.routes) == desired_set(desired))
    }

    /// Deliver + verify. On any failure the audit records WHY and
    /// the applied generation is deliberately NOT credited, so the
    /// next tick re-attempts the same generation.
    async fn deliver(&self, generation: i64, desired: &[DesiredRoute]) -> Result<(), AppError> {
        if let Err(e) = self
            .proxy
            .apply_candidate(generation as u64, desired)
            .await
        {
            let _ = self
                .audit(
                    "route_apply_failed",
                    serde_json::json!({
                        "generation": generation,
                        "routes": desired.len(),
                        "error": e.to_string(),
                    }),
                )
                .await;
            return Err(e);
        }
        if !self.live_matches(desired).await? {
            let e = AppError::upstream(format!(
                "engine does not serve generation {generation} after apply_candidate \
                 reported success; refusing to credit it"
            ));
            let _ = self
                .audit(
                    "route_apply_unverified",
                    serde_json::json!({
                        "generation": generation,
                        "routes": desired.len(),
                    }),
                )
                .await;
            return Err(e);
        }
        Ok(())
    }

    async fn audit(&self, event: &str, mut payload: serde_json::Value) -> Result<(), AppError> {
        payload["event"] = serde_json::Value::String(event.to_string());
        self.storage
            .append_audit(AuditEvent {
                id: None,
                ts: Timestamp::now(),
                actor: RECONCILE_ACTOR.to_string(),
                kind: AuditKind::Domain,
                target: Some("proxy:routes".to_string()),
                payload,
                policy_decision: None,
            })
            .await
    }

    /// Run the loop until `cancel` is tripped. Failing ticks back off
    /// exponentially (`interval` doubling to `max_backoff`); any
    /// success resets it. The loop never exits on a failed tick —
    /// divergence from intent is exactly what a long-lived watcher is
    /// for.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), AppError> {
        info!(
            interval = ?self.config.interval,
            "routing reconciler started"
        );
        let mut backoff = self.config.interval;
        let mut failed_last_tick = false;
        loop {
            if failed_last_tick {
                // A failed engine/proxy operation establishes a hard retry
                // floor. Consume and ignore wake permits during the backoff
                // window so repeated deploy events cannot hammer a broken
                // proxy or leave a stale permit that fires immediately after
                // the backoff expires.
                let delay = sleep(backoff);
                tokio::pin!(delay);
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            info!("routing reconciler cancelled");
                            return Ok(());
                        }
                        _ = self.wake.notified() => {}
                        _ = &mut delay => break,
                    }
                }
            } else {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        info!("routing reconciler cancelled");
                        return Ok(());
                    }
                    _ = self.wake.notified() => {}
                    _ = sleep(self.config.interval) => {}
                }
            }
            match self.reconcile_once().await {
                Ok(ReconcileOutcome::Applied { generation, routes }) => {
                    info!(generation, routes, "routing reconciler delivered a generation");
                    backoff = self.config.interval;
                    failed_last_tick = false;
                }
                Ok(_) => {
                    backoff = self.config.interval;
                    failed_last_tick = false;
                }
                Err(e) => {
                    warn!(error = %e, backoff = ?backoff, "reconcile tick failed");
                    backoff = (backoff * 2).min(self.config.max_backoff);
                    failed_last_tick = true;
                }
            }
            // The certificate sweep rides the tick and never gates
            // on the route result: certs are the other consumer of
            // "the daemon wakes up periodically and makes the
            // inventory tell the truth".
            if let Some(certs) = &self.certs {
                if let Err(e) =
                    sweep_certificate_renewals(certs.as_ref(), Timestamp::now()).await
                {
                    warn!(error = %e, "certificate renewal sweep failed to read the inventory");
                }
            }
        }
    }
}

/// Move `Active` certificates that have entered the renewal window
/// to `RenewalDue`, durably. Returns how many moved.
///
/// This is the inventory port's first consumer, and deliberately the
/// only *policy* in the sweep: it does not issue, does not know about
/// ACME, and does not touch rows that already carry a retry schedule
/// (`RenewalDue` / `RenewalFailed` stay where they are — the
/// issuance worker owns them once moved). `not_after` missing on an
/// `Active` row is a data bug, not a renewal signal: it is reported
/// and skipped.
pub async fn sweep_certificate_renewals(
    certs: &dyn CertificateStorePort,
    now: Timestamp,
) -> Result<usize, AppError> {
    let window_end = now.as_secs() + RENEWAL_WINDOW_SECS;
    let mut moved = 0;
    for cert in certs.list_certificates(None).await? {
        if cert.status != CertificateStatus::Active {
            continue;
        }
        let Some(not_after) = cert.not_after else {
            warn!(
                certificate = %cert.id,
                "certificate sweep: Active row has no not_after; skipping (inventory bug?)"
            );
            continue;
        };
        if not_after > window_end {
            continue;
        }
        match certs
            .transition_certificate(
                cert.id,
                CertificateEvent {
                    to: CertificateStatus::RenewalDue,
                    error: None,
                    retry_after: None,
                    actor: RECONCILE_ACTOR.to_string(),
                },
            )
            .await
        {
            Ok(_) => {
                info!(
                    certificate = %cert.id,
                    hostnames = %cert.hostnames.join(","),
                    not_after,
                    "certificate sweep: entered the renewal window, marked RenewalDue"
                );
                moved += 1;
            }
            Err(e) => {
                warn!(certificate = %cert.id, error = %e, "certificate sweep: transition refused");
            }
        }
    }
    Ok(moved)
}
