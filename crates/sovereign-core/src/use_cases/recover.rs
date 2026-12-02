// Startup reconciliation (the "Apps & Deploy" recovery contract).
//
// A deployment is a durable workflow: `Pending -> Building -> ... ->
// Healthy` rows live in one SQLite file, but the heavy steps (Docker,
// Caddy) happen OUTSIDE that transaction. A daemon restart (or an
// operator crash) between two steps leaves a row that says
// `building/starting` while nothing is moving it — the app looks
// forever in-progress: the per-app deploy lease stays held, so no new
// deploy is possible, and every status view lies.
//
// On daemon start (and only when the container runtime is reachable —
// the same fail-safe the prober supervisor uses: we do not mark rows
// Failed against infrastructure we cannot verify against) this use
// case:
//
//   1. sweeps every non-terminal deployment row,
//   2. stops and removes the candidate container that row spawned
//      (best-effort; interruptions may predate the container), AND
//      never touches the previously serving version — blue-green kept
//      it alive until the candidate was promoted,
//   3. closes the row out as `Failed` with an explicit recovery
//      message and one explicit recovery audit event,
//   4. releases per-app deploy leases older than the grace period (a
//      crashed operator/daemon holds them beyond any plausible deploy),
//
// producing a summary the daemon logs once at boot.
//
// What this deliberately does NOT do: it does not replay an interrupted
// deploy. The candidate's liveness cannot be re-verified across a
// restart, and a half-moved traffic switch must not be double-applied.
// A `Failed` row and a clean lease mean the operator redeploys — which
// is cheaper than either lie (phantom-healthy rows, silently wedged
// apps). An "inspect the actual external state, then resume" path can
// extend this in V0.7; it must be built on a container-inspect port.

use std::time::Duration;

use tracing::{info, warn};

use crate::domain::{AuditEvent, Deployment, DeploymentEvent, DeploymentStatus, Timestamp};
use crate::error::AppError;
use crate::state::AppState;

/// Leases held longer than this are considered wedged by a crash and
/// are released at startup reconciliation. It must comfortably exceed
/// the deploy probe budget (`use_cases::deploy::DEFAULT_HEALTH_TIMEOUT`)
/// plus image-pull time, so a live-but-slow CLI deploy is never stolen.
pub const STALE_LEASE_SECONDS: i64 = 900;

/// Counts of what the reconciliation did. Small enough to log fully.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoverSummary {
    /// Non-terminal deployment rows closed out as `Failed`.
    pub deployments_failed: u32,
    /// Wedged leases released (the release itself already audits).
    pub leases_released: u32,
}

/// Run the startup reconciliation. Idempotent: running it again right
/// away is a no-op scan (an honest property, tested).
pub async fn reconcile_on_start(state: &AppState) -> Result<RecoverSummary, AppError> {
    let mut summary = RecoverSummary::default();

    // 1. Non-terminal deployment rows.
    let incomplete = state.storage.list_incomplete_deployments().await?;
    for dep in incomplete {
        if fail_interrupted_deployment(state, &dep).await {
            summary.deployments_failed += 1;
        }
    }

    // 2. Wedged leases.
    let now = Timestamp::now().as_secs();
    let held = state.storage.list_deploy_leases().await?;
    for lease in held {
        let age = now - lease.started_at.as_secs();
        if age < STALE_LEASE_SECONDS {
            continue; // plausibly a live deploy; leave it alone
        }
        match state
            .storage
            .release_deploy_lease(
                lease.app_id,
                "stale lease released by startup reconciliation (previous operator crashed?)",
                "system:recovery",
            )
            .await
        {
            Ok(()) => {
                summary.leases_released += 1;
                info!(
                    app = %lease.app_name,
                    age_secs = age,
                    holder = %lease.holder,
                    "recovery: released a wedged per-app deploy lease"
                );
            }
            Err(e) => {
                warn!(
                    app = %lease.app_name,
                    error = %e,
                    "recovery: could not release the wedged deploy lease"
                );
            }
        }
    }

    if summary.deployments_failed > 0 || summary.leases_released > 0 {
        info!(
            deployments_failed = summary.deployments_failed,
            leases_released = summary.leases_released,
            "startup reconciliation finished"
        );
    }

    Ok(summary)
}

/// Close one interrupted deployment: stop and remove the candidate
/// container, transition the row to `Failed`, and append one explicit
/// recovery audit event. Returns `true` when the row actually moved
/// (so the counter stays honest); `false` when the row resolved in the
/// meantime — that is safe, not an error.
async fn fail_interrupted_deployment(state: &AppState, dep: &Deployment) -> bool {
    let container = crate::ports::container_name(dep.app_id, dep.id);

    // Candidate cleanup. Failures are expected (the container may not
    // exist — the interrupt could predate `create_container`); log
    // and proceed: the DB row is closed out regardless.
    if let Err(e) = state
        .runtime
        .stop_container(&container, Duration::from_secs(5))
        .await
    {
        warn!(
            deployment = %dep.id,
            error = %e,
            "recovery: stopping the interrupted candidate failed (it may never have been created)"
        );
    }
    if let Err(e) = state.runtime.remove_container(&container).await {
        warn!(
            deployment = %dep.id,
            error = %e,
            "recovery: removing the interrupted candidate failed (it may never have been created)"
        );
    }

    let msg = "recovered: deployment was interrupted (daemon restart or crash) \
               before activation; the candidate container was stopped and removed, \
               and the previously serving version was untouched"
        .to_string();

    match state
        .storage
        .transition_deployment(
            dep.id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some(msg),
                failure: None,
                actor: "system:recovery".to_string(),
            },
            "system:recovery",
        )
        .await
    {
        Ok(_) => {
            // One explicit reconciliation audit event per closed row —
            // `transition` already recorded the state change; this adds
            // the "why" without overloading the FSM payload.
            let _ = state
                .storage
                .append_audit(AuditEvent {
                    id: None,
                    ts: Timestamp::now(),
                    actor: "system:recovery".to_string(),
                    kind: crate::domain::kind::DEPLOY_TRANSITION,
                    target: Some(format!("deployment:{}", dep.id)),
                    payload: serde_json::json!({
                        "event": "startup_reconciliation",
                        "app_id": dep.app_id.to_string(),
                        "interrupted_status": dep.status.to_string(),
                        "action": "failed_with_cleanup",
                    }),
                    policy_decision: None,
                })
                .await;

            metrics::counter!(
                "sovereign_deployments_total",
                "app" => dep.app_id.to_string(),
                "result" => "recovered"
            )
            .increment(1);

            info!(
                deployment = %dep.id,
                interrupted_status = %dep.status,
                "recovery: closed an interrupted deployment as Failed"
            );
            true
        }
        Err(e) => {
            warn!(
                deployment = %dep.id,
                error = %e,
                "recovery: interrupted deployment could not be closed (already resolved?)"
            );
            false
        }
    }
}
