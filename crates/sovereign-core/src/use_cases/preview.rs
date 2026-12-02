// Preview environments use case: lifecycle, convergence, step machine, and reaper (Phase 15.2, 15.4).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::domain::app::{App, AppEnv, AppKind, AppStatus, AppUpdate, NewApp};
use crate::domain::deployment::{Deployment, DeploymentEvent, DeploymentStatus, NewDeployment, Strategy};
use crate::domain::failure::{DeployStep, FailureCode, FailureReport};
use crate::domain::id::{AppId, DeploymentId, PreviewId};
use crate::domain::job::ErrorClass;
use crate::domain::preview::{
    preview_app_name, PreviewEnvironment, PreviewStatus,
};
use crate::domain::timestamp::Timestamp;
use crate::error::AppError;
use crate::ports::container_name;
use crate::ports::storage::StoragePort;
use crate::state::AppState;
use crate::use_cases::deploy::DEFAULT_HEALTH_TIMEOUT;

pub mod preview_step {
    pub const ADMITTED: &str = "admitted";
    pub const SHADOW: &str = "shadow";
    pub const SECRETS: &str = "secrets";
    pub const BUILT: &str = "built";
    pub const DEPLOYED: &str = "deployed";
    pub const ROUTED: &str = "routed";
    pub const LIVE: &str = "live";

    pub fn order(step: &str) -> u8 {
        match step {
            ADMITTED => 1,
            SHADOW => 2,
            SECRETS => 3,
            BUILT => 4,
            DEPLOYED => 5,
            ROUTED => 6,
            LIVE => 7,
            _ => 0,
        }
    }

    pub fn reached(current: Option<&str>, want: &str) -> bool {
        current.map(order).unwrap_or(0) >= order(want)
    }
}

pub mod down_step {
    pub const DRAINING: &str = "draining";
    pub const UNROUTED: &str = "unrouted";
    pub const SECRETS: &str = "secrets";
    pub const ARCHIVED: &str = "archived";

    pub fn order(step: &str) -> u8 {
        match step {
            DRAINING => 1,
            UNROUTED => 2,
            SECRETS => 3,
            ARCHIVED => 4,
            _ => 0,
        }
    }

    pub fn reached(current: Option<&str>, want: &str) -> bool {
        current.map(order).unwrap_or(0) >= order(want)
    }
}

/// Resume point for `preview.up` checkpoints.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreviewResume {
    pub step: Option<String>,
    pub preview_id: Option<PreviewId>,
    pub base_app_id: Option<AppId>,
    pub shadow_app_id: Option<AppId>,
    pub copied_secrets: Vec<String>,
    pub image_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub deployment_id: Option<DeploymentId>,
    pub host_port: Option<u16>,
    pub hostname: Option<String>,
    pub url: Option<String>,
}

impl PreviewResume {
    pub fn fresh() -> Self {
        Self::default()
    }

    pub fn from_progress(progress: &serde_json::Value) -> Self {
        serde_json::from_value(progress.clone()).unwrap_or_default()
    }

    pub fn reached(&self, want: &str) -> bool {
        preview_step::reached(self.step.as_deref(), want)
    }
}

/// Resume point for `preview.down` checkpoints.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreviewDownResume {
    pub step: Option<String>,
}

impl PreviewDownResume {
    pub fn fresh() -> Self {
        Self::default()
    }

    pub fn from_progress(progress: &serde_json::Value) -> Self {
        serde_json::from_value(progress.clone()).unwrap_or_default()
    }

    pub fn reached(&self, want: &str) -> bool {
        down_step::reached(self.step.as_deref(), want)
    }
}

#[async_trait::async_trait]
pub trait PreviewProgress: Send + Sync {
    async fn checkpoint(&self, at: &PreviewResume) -> Result<(), AppError>;
}

pub struct NoPreviewProgress;

#[async_trait::async_trait]
impl PreviewProgress for NoPreviewProgress {
    async fn checkpoint(&self, _: &PreviewResume) -> Result<(), AppError> {
        Ok(())
    }
}

#[async_trait::async_trait]
pub trait PreviewDownProgress: Send + Sync {
    async fn checkpoint(&self, at: &PreviewDownResume) -> Result<(), AppError>;
}

pub struct NoPreviewDownProgress;

#[async_trait::async_trait]
impl PreviewDownProgress for NoPreviewDownProgress {
    async fn checkpoint(&self, _: &PreviewDownResume) -> Result<(), AppError> {
        Ok(())
    }
}

/// The result of driving a preview up.
#[derive(Debug, Clone)]
pub struct PreviewUpResult {
    pub preview: PreviewEnvironment,
    pub shadow_app: App,
    pub deployment: Deployment,
    pub url: String,
}

/// Execute `preview.up` convergent step machine.
pub async fn execute_preview_up(
    state: &AppState,
    preview_id: PreviewId,
    resume: &PreviewResume,
    progress: &dyn PreviewProgress,
) -> Result<PreviewUpResult, AppError> {
    let now = Timestamp::now();
    let mut done = resume.clone();
    let preview = state
        .storage
        .get_preview(preview_id)
        .await?
        .ok_or_else(|| AppError::not_found("preview_environment"))?;

    // Desired-state convergence: a close/destroy wins over a queued or
    // reclaimed up. Complete teardown and settle this up job successfully.
    if matches!(preview.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
        execute_preview_down(state, preview_id, &PreviewDownResume::fresh(), &NoPreviewDownProgress).await?;
        return Err(AppError::ConflictMessage {
            resource: "preview",
            reason: "destroying_or_destroyed".to_string(),
        });
    }

    let policy = state
        .storage
        .get_preview_policy(preview.base_app_id)
        .await?
        .ok_or_else(|| AppError::validation("no preview policy configured for base app"))?;
    if !policy.enabled {
        return Err(AppError::validation("preview policy is disabled for base app"));
    }

    let base_app = state
        .storage
        .get_app(preview.base_app_id)
        .await?
        .ok_or_else(|| AppError::not_found("base_app"))?;

    if !done.reached(preview_step::ADMITTED) {
        done.preview_id = Some(preview_id);
        done.base_app_id = Some(preview.base_app_id);
        done.step = Some(preview_step::ADMITTED.to_string());
        progress.checkpoint(&done).await?;
    }

    // Persist the shadow identity before any later external effect. Reclaimed
    // workers reuse the same app instead of creating another one.
    let shadow_app = if let Some(shadow_id) = preview.shadow_app_id.or(done.shadow_app_id) {
        state.storage.get_app(shadow_id).await?
            .ok_or_else(|| AppError::internal("preview shadow app is missing"))?
    } else {
        let shadow_name = preview_app_name(&base_app.name, &preview.branch, preview.pr_number);
        let existing = state.storage.get_app_by_name(&shadow_name).await?;
        let shadow = match existing {
            Some(app) if app.kind == AppKind::Preview => app,
            Some(_) => return Err(AppError::ConflictMessage {
                resource: "preview_app_name",
                reason: "the deterministic preview app name is already owned by a primary app".into(),
            }),
            None => {
                let new_shadow = NewApp {
                    name: shadow_name,
                    owner: base_app.owner.clone(),
                    env: AppEnv::Dev,
                    git_repo: base_app.git_repo.clone(),
                    image_ref: base_app.image_ref.clone(),
                    config_yaml: base_app.config_yaml.clone(),
                    health_path: base_app.health_path.clone(),
                    port: base_app.port,
                    deploy_mode: base_app.deploy_mode,
                    source_repo: base_app.source_repo.clone(),
                    source_branch: Some(preview.branch.clone()),
                    auto_deploy: false,
                    auto_deploy_window: None,
                    max_auto_deploys_per_hour: 0,
                    kind: AppKind::Preview,
                };
                state.storage.create_app(new_shadow, "system:preview").await?
            }
        };
        state.storage.update_preview_status(
            preview_id, PreviewStatus::Building, Some(shadow.id), None, None, preview.job_id, now,
        ).await?;
        done.shadow_app_id = Some(shadow.id);
        done.step = Some(preview_step::SHADOW.to_string());
        progress.checkpoint(&done).await?;
        shadow
    };

    // Copy only active values. Ciphertext is bound to the source encryption
    // identity in some adapters, so decrypt/re-encrypt rather than copying
    // bytes between app records. Any error aborts the preview; no partial
    // success is reported as a working environment.
    if !done.reached(preview_step::SECRETS) {
        let mut copied = Vec::new();
        if preview.with_secrets {
            let secrets_port = state.secrets.as_ref()
                .ok_or_else(|| AppError::unsupported("preview policy requests secrets but the secrets provider is unavailable"))?;
            let base_secrets = state.storage.list_secrets(preview.base_app_id).await?;
            let shadow_secrets = state.storage.list_secrets(shadow_app.id).await?;
            let existing_keys: std::collections::HashSet<String> = shadow_secrets
                .into_iter().filter(|s| s.status == crate::domain::SecretStatus::Active)
                .map(|s| s.key).collect();
            for source_secret in base_secrets.into_iter()
                .filter(|secret| secret.status == crate::domain::SecretStatus::Active)
            {
                if existing_keys.contains(&source_secret.key) {
                    copied.push(source_secret.key);
                    continue;
                }
                let plaintext = zeroize::Zeroizing::new(secrets_port.decrypt(&source_secret.ciphertext)?);
                let ciphertext = secrets_port.encrypt(plaintext.as_slice())?;
                state.storage.put_secret(
                    crate::domain::NewSecret {
                        app_id: shadow_app.id,
                        key: source_secret.key.clone(),
                        ciphertext,
                    },
                    "system:preview",
                ).await?;
                copied.push(source_secret.key);
            }
        }
        done.copied_secrets = copied;
        done.step = Some(preview_step::SECRETS.to_string());
        progress.checkpoint(&done).await?;
    }

    // A branch/commit preview must have an immutable source-built image
    // persisted by PreviewHandler. Never synthesize a tag that may not exist.
    let fresh_preview = state.storage.get_preview(preview_id).await?
        .ok_or_else(|| AppError::not_found("preview_environment"))?;
    let commit_sha = fresh_preview.commit_sha.clone().or(preview.commit_sha.clone());
    if let Some(desired_commit) = commit_sha.as_deref() {
        if fresh_preview.built_commit_sha.as_deref() != Some(desired_commit) {
            return Err(AppError::ConflictMessage {
                resource: "preview_revision",
                reason: "the image was not built from the currently requested commit".into(),
            });
        }
    }
    let image_ref = match fresh_preview.image_ref.clone() {
        Some(image) => image,
        None if commit_sha.is_none() => base_app.image_ref.clone()
            .ok_or_else(|| AppError::validation("preview has no image; configure a Git build or provide a base image"))?,
        None => return Err(AppError::unsupported(
            "commit-specific preview has no built image; configure Git source and a build engine",
        )),
    };

    // A synchronize event can change the target commit while a job is
    // running. If the revision changed, discard only the previous deployment
    // checkpoint; deterministic shadow identity and copied secrets remain.
    let revision_changed = done.commit_sha.as_deref() != commit_sha.as_deref();
    if revision_changed {
        done.deployment_id = None;
        done.host_port = None;
        done.hostname = None;
        done.url = None;
        if done.reached(preview_step::BUILT) {
            done.step = Some(preview_step::SECRETS.to_string());
        }
    }
    if !done.reached(preview_step::BUILT) {
        state.storage.update_preview_status(
            preview_id, PreviewStatus::Building, Some(shadow_app.id), Some(&image_ref), None, preview.job_id, now,
        ).await?;
        done.image_ref = Some(image_ref.clone());
        done.commit_sha = commit_sha.clone();
        done.step = Some(preview_step::BUILT.to_string());
        progress.checkpoint(&done).await?;
    }

    // Use the exact same deployment use case as primary apps. This gives
    // previews deploy leases, resource isolation, secret injection, startup
    // checks, health probes, structured deployment failures and reconciliation.
    let deployment = if let (Some(dep_id), Some(_)) = (done.deployment_id, done.host_port) {
        let dep = state.storage.get_deployment(dep_id).await?
            .ok_or_else(|| AppError::internal("checkpointed preview deployment is missing"))?;
        if dep.image_ref != image_ref || dep.status != DeploymentStatus::Healthy {
            return Err(AppError::ConflictMessage {
                resource: "preview_deployment_checkpoint",
                reason: "checkpointed deployment does not match the requested healthy revision".into(),
            });
        }
        dep
    } else {
        // Observe an already-completed effect before starting another one.
        let prior = state.storage.list_deployments(shadow_app.id, 20).await?
            .into_iter()
            .find(|d| d.image_ref == image_ref
                && d.status == DeploymentStatus::Healthy
                && (preview.job_id.is_none() || d.job_id == preview.job_id));
        match prior {
            Some(dep) => dep,
            None => {
                let result = crate::use_cases::deploy::start_deploy(state, crate::use_cases::deploy::DeployRequest {
                    app_id: shadow_app.id,
                    image_ref: Some(image_ref.clone()),
                    strategy: Strategy::Recreate,
                    wait: true,
                    actor: "system:preview".to_string(),
                    job_id: preview.job_id,
                    progress: None,
                }).await?;
                result.deployment
            }
        }
    };
    let host_port = deployment.host_port
        .ok_or_else(|| AppError::internal("healthy preview deployment has no verified host port"))?;
    done.deployment_id = Some(deployment.id);
    done.host_port = Some(host_port);
    done.step = Some(preview_step::DEPLOYED.to_string());
    progress.checkpoint(&done).await?;

    // Close can race a long build/deploy. Re-read desired state at each
    // externally visible boundary; a close wins and teardown is converged
    // before this up job settles.
    let current = state.storage.get_preview(preview_id).await?
        .ok_or_else(|| AppError::not_found("preview_environment"))?;
    if matches!(current.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
        execute_preview_down(state, preview_id, &PreviewDownResume::fresh(), &NoPreviewDownProgress).await?;
        return Err(AppError::ConflictMessage { resource: "preview", reason: "destroying_or_destroyed".into() });
    }

    // The wildcard policy must have been validated when previews were
    // enabled. The adapter creates a verified inherited child-domain row.
    let url = format!("https://{}", fresh_preview.hostname);
    if !done.reached(preview_step::ROUTED) {
        let existing_domain = state.storage.get_domain_by_hostname(&fresh_preview.hostname).await?;
        match existing_domain {
            Some(domain) if domain.app_id == shadow_app.id && domain.is_verified() => {}
            Some(_) => return Err(AppError::ConflictMessage {
                resource: "preview_hostname",
                reason: "hostname is already owned by another or unverified domain".into(),
            }),
            None => {
                state.storage.add_preview_domain_from_wildcard(
                    preview.base_app_id,
                    shadow_app.id,
                    &fresh_preview.hostname,
                    &policy.domain_suffix,
                    "system:preview",
                ).await?;
            }
        }
        done.hostname = Some(fresh_preview.hostname.clone());
        done.url = Some(url.clone());
        done.step = Some(preview_step::ROUTED.to_string());
        progress.checkpoint(&done).await?;
    }

    let current = state.storage.get_preview(preview_id).await?
        .ok_or_else(|| AppError::not_found("preview_environment"))?;
    if matches!(current.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
        execute_preview_down(state, preview_id, &PreviewDownResume::fresh(), &NoPreviewDownProgress).await?;
        return Err(AppError::ConflictMessage { resource: "preview", reason: "destroying_or_destroyed".into() });
    }

    let expires_at = now + Timestamp(policy.ttl_hours as i64 * 3600);
    // One storage CAS publishes the final revision, URL and finite expiry.
    // A synchronize or close event racing this write wins; an old build is
    // never marked Live after the desired commit has advanced or teardown began.
    if let Err(error) = state.storage.mark_preview_live(
        preview_id, commit_sha.as_deref(), shadow_app.id, &image_ref, &url,
        preview.job_id, now, expires_at,
    ).await {
        let latest = state.storage.get_preview(preview_id).await?
            .ok_or_else(|| AppError::not_found("preview_environment"))?;
        if matches!(latest.status, PreviewStatus::Destroying | PreviewStatus::Destroyed) {
            execute_preview_down(state, preview_id, &PreviewDownResume::fresh(), &NoPreviewDownProgress).await?;
            return Err(AppError::ConflictMessage {
                resource: "preview",
                reason: "destroying_or_destroyed".to_string(),
            });
        }
        return Err(error);
    }
    done.step = Some(preview_step::LIVE.to_string());
    progress.checkpoint(&done).await?;

    let final_preview = state.storage.get_preview(preview_id).await?
        .ok_or_else(|| AppError::internal("preview vanished after becoming live"))?;
    info!(preview_id = %preview_id, hostname = %final_preview.hostname, url = %url, "preview is live");

    Ok(PreviewUpResult { preview: final_preview, shadow_app, deployment, url })
}

/// Execute `preview.down` teardown.
pub async fn execute_preview_down(
    state: &AppState,
    preview_id: PreviewId,
    resume: &PreviewDownResume,
    progress: &dyn PreviewDownProgress,
) -> Result<(), AppError> {
    let now = Timestamp::now();
    let mut done = resume.clone();
    let preview = match state.storage.get_preview(preview_id).await? {
        Some(p) => p,
        None => return Ok(()),
    };
    // Job target-scope serialization ensures an up/down pair for this preview
    // cannot run concurrently. A terminal row is therefore already converged.
    if preview.status == PreviewStatus::Destroyed {
        return Ok(());
    }
    state.storage.update_preview_status(
        preview_id, PreviewStatus::Destroying, preview.shadow_app_id,
        preview.image_ref.as_deref(), preview.url.as_deref(), preview.job_id, now,
    ).await?;

    // 1. Drain exact containers belonging to recorded deployments. An
    // authoritative inspect distinguishes absent containers from runtime
    // transport/permission failures; only confirmed absence is a no-op.
    if !done.reached(down_step::DRAINING) {
        if let Some(shadow_id) = preview.shadow_app_id {
            let deployments = state.storage.list_deployments(shadow_id, 100).await?;
            for deployment in deployments {
                let name = container_name(shadow_id, deployment.id);
                if let Some(observation) = state.runtime.inspect_container(&name).await? {
                    use crate::ports::runtime::ContainerLifecycleState;
                    if matches!(observation.state,
                        ContainerLifecycleState::Running
                        | ContainerLifecycleState::Paused
                        | ContainerLifecycleState::Restarting
                        | ContainerLifecycleState::Created
                    ) {
                        state.runtime.stop_container(&observation.id, Duration::from_secs(10)).await?;
                    }
                    state.runtime.remove_container(&observation.id).await?;
                }
            }
            if let Some(app) = state.storage.get_app(shadow_id).await? {
                if app.status != crate::domain::AppStatus::Archived
                    && app.status != crate::domain::AppStatus::Draining
                {
                    state.storage.update_app(
                        shadow_id,
                        AppUpdate { status: Some(AppStatus::Draining), ..Default::default() },
                        app.version,
                        "system:preview",
                    ).await?;
                }
            }
        }
        done.step = Some(down_step::DRAINING.to_string());
        progress.checkpoint(&done).await?;
    }

    // 2. Remove only the exact preview route. A foreign hostname owner is a
    // hard conflict and must not be removed as collateral damage.
    if !done.reached(down_step::UNROUTED) {
        if let Some(domain) = state.storage.get_domain_by_hostname(&preview.hostname).await? {
            if Some(domain.app_id) != preview.shadow_app_id {
                return Err(AppError::ConflictMessage {
                    resource: "preview_hostname",
                    reason: "refusing to remove a domain not owned by this preview shadow app".into(),
                });
            }
            state.storage.remove_domain(domain.id, "system:preview").await?;
        }
        done.step = Some(down_step::UNROUTED.to_string());
        progress.checkpoint(&done).await?;
    }

    // 3. Delete every copied secret. A failed delete keeps the job retryable
    // and the preview Destroying; never report destruction while a secret row
    // remains accessible.
    if !done.reached(down_step::SECRETS) {
        if let Some(shadow_id) = preview.shadow_app_id {
            for secret in state.storage.list_secrets(shadow_id).await? {
                state.storage.delete_secret(secret.id, "system:preview").await?;
            }
        }
        done.step = Some(down_step::SECRETS.to_string());
        progress.checkpoint(&done).await?;
    }

    // 4. Archive the shadow identity, then publish Destroyed last.
    if !done.reached(down_step::ARCHIVED) {
        if let Some(shadow_id) = preview.shadow_app_id {
            if let Some(app) = state.storage.get_app(shadow_id).await? {
                if app.status != crate::domain::AppStatus::Archived {
                    state.storage.archive_app(shadow_id, app.version, "system:preview").await?;
                }
            }
        }
        done.step = Some(down_step::ARCHIVED.to_string());
        progress.checkpoint(&done).await?;
    }

    // Publish the terminal state on every attempt after all effects have
    // converged. This deliberately sits outside the final checkpoint guard:
    // a crash after the `archived` checkpoint but before this write must not
    // leave a permanently Destroying preview on the next retry.
    state.storage.update_preview_status(
        preview_id, PreviewStatus::Destroyed, preview.shadow_app_id,
        preview.image_ref.as_deref(), preview.url.as_deref(), preview.job_id, now,
    ).await?;

    info!(preview_id = %preview_id, "preview destroyed");
    Ok(())
}

/// Calculate preview environments due for reaping in global priority order:
/// 1. Expired previews (`expires_at <= now`)
/// 2. Interrupted `destroying` rows past the recovery grace
/// 3. Oldest previews above `max_live`
/// Stuck `pending|building` rows are marked failed after the same grace; their
/// finite TTL remains the cleanup bound.
pub async fn reap_due(
    storage: &dyn StoragePort,
    now: Timestamp,
) -> Result<Vec<PreviewId>, AppError> {
    // Preserve priority order: TTL-expired rows first, stale teardown recovery
    // second, then oldest-over-cap rows. A BTreeSet silently reordered UUIDs
    // and defeated the operator's expected expiry-first behavior.
    let mut to_destroy = Vec::new();
    let mut stale_teardowns = Vec::new();
    let mut over_cap = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // 1. Expired previews (storage returns expires_at ascending).
    let expired = storage.list_expired_previews(now).await?;
    let recovery_grace_secs = (2 * DEFAULT_HEALTH_TIMEOUT.as_secs() + 600) as i64;
    for p in expired {
        // An active teardown owns the row until its worker has had the full
        // recovery window. Expiry must not enqueue a competing down job.
        if p.status == PreviewStatus::Destroying
            && now.as_secs().saturating_sub(p.updated_at.as_secs()) <= recovery_grace_secs
        {
            continue;
        }
        if seen.insert(p.id) {
            to_destroy.push(p.id);
        }
    }

    // 2. Over-cap, stuck-build and interrupted-teardown recovery per base app
    // We check all apps with AppKind::Primary
    let apps = storage.list_apps_by_kind(AppKind::Primary).await?;
    for app in apps {
        let policy = match storage.get_preview_policy(app.id).await? {
            Some(p) => p,
            None => continue,
        };

        let previews = storage.list_previews(app.id).await?;
        let open_previews: Vec<_> = previews
            .into_iter()
            .filter(|p| p.status.is_open())
            .collect();

        // Two full health windows plus the documented ten-minute recovery grace.
        let stuck_cutoff_secs = recovery_grace_secs;
        for p in &open_previews {
            let age_secs = now.as_secs().saturating_sub(p.updated_at.as_secs());
            if matches!(p.status, PreviewStatus::Pending | PreviewStatus::Building)
                && age_secs > stuck_cutoff_secs
            {
                warn!(preview_id = %p.id, "preview stuck in pending/building; marking failed");
                let failure = FailureReport::new(
                    DeployStep::Shadow,
                    FailureCode::PreviewStuck,
                    ErrorClass::NeedsOperator,
                    "preview remained pending/building beyond the recovery deadline",
                ).with_hint("inspect the associated job and runtime; retry or destroy the preview after resolving the cause");
                storage.set_preview_failure(p.id, &failure, now).await?;
            }
            if p.status == PreviewStatus::Destroying
                && age_secs > stuck_cutoff_secs
                && seen.insert(p.id)
            {
                warn!(preview_id = %p.id, "preview teardown exceeded recovery grace; scheduling reconciliation");
                stale_teardowns.push(p.id);
            }
        }

        // Cap enforcement: if remaining open count exceeds max_live, reap oldest
        let mut active_open: Vec<_> = open_previews
            .into_iter()
            .filter(|p| p.status.occupies_capacity() && !seen.contains(&p.id))
            .collect();

        if active_open.len() > policy.max_live as usize {
            // Sort by created_at ASC (oldest first)
            active_open.sort_by_key(|p| p.created_at);
            let excess = active_open.len() - policy.max_live as usize;
            for p in active_open.into_iter().take(excess) {
                if seen.insert(p.id) {
                    over_cap.push(p.id);
                }
            }
        }
    }

    // Keep global priority stable across applications, not just within one
    // app's sweep: TTL expiry > interrupted teardown > oldest over-cap.
    to_destroy.extend(stale_teardowns);
    to_destroy.extend(over_cap);
    Ok(to_destroy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::app::{AppStatus, DeployMode};
    use crate::domain::id::AppId;
    use crate::domain::preview::{PreviewPolicy, PreviewSource};
    use crate::use_cases::test_store::StubStore;

    #[test]
    fn test_preview_step_machine_ordering() {
        assert!(preview_step::order(preview_step::ADMITTED) < preview_step::order(preview_step::SHADOW));
        assert!(preview_step::order(preview_step::SHADOW) < preview_step::order(preview_step::SECRETS));
        assert!(preview_step::order(preview_step::SECRETS) < preview_step::order(preview_step::BUILT));
        assert!(preview_step::order(preview_step::BUILT) < preview_step::order(preview_step::DEPLOYED));
        assert!(preview_step::order(preview_step::DEPLOYED) < preview_step::order(preview_step::ROUTED));
        assert!(preview_step::order(preview_step::ROUTED) < preview_step::order(preview_step::LIVE));

        assert!(preview_step::reached(Some(preview_step::LIVE), preview_step::BUILT));
        assert!(!preview_step::reached(Some(preview_step::BUILT), preview_step::LIVE));
        assert!(!preview_step::reached(None, preview_step::ADMITTED));
    }

    #[test]
    fn test_down_step_machine_ordering() {
        assert!(down_step::order(down_step::DRAINING) < down_step::order(down_step::UNROUTED));
        assert!(down_step::order(down_step::UNROUTED) < down_step::order(down_step::SECRETS));
        assert!(down_step::order(down_step::SECRETS) < down_step::order(down_step::ARCHIVED));

        assert!(down_step::reached(Some(down_step::ARCHIVED), down_step::UNROUTED));
        assert!(!down_step::reached(Some(down_step::DRAINING), down_step::ARCHIVED));
    }

    #[tokio::test]
    async fn test_reaper_ttl_expiry_and_max_live_cap() {
        let store = StubStore::new();

        let app_id = AppId::generate();
        let app = App {
            id: app_id,
            name: "test-app".into(),
            owner: "user:alice".into(),
            env: AppEnv::Dev,
            git_repo: None,
            image_ref: None,
            config_yaml: "".into(),
            health_path: None,
            port: 8080,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
            version: 1,
            status: AppStatus::Active,
            deploy_mode: DeployMode::Pull,
            source_repo: None,
            source_branch: None,
            auto_deploy: false,
            auto_deploy_window: None,
            max_auto_deploys_per_hour: 0,
            kind: AppKind::Primary,
        };
        store.apps.lock().unwrap().push(app);

        // Policy: max 2 live previews
        let policy = PreviewPolicy {
            app_id,
            enabled: true,
            domain_suffix: "previews.example.com".into(),
            max_live: 2,
            ttl_hours: 24,
            with_secrets: false,
            updated_at: Timestamp::now(),
        };
        store.preview_policies.lock().unwrap().insert(app_id, policy);

        let now = Timestamp::now();

        // P1: Created 3h ago, not expired
        let p1 = PreviewEnvironment {
            id: PreviewId::generate(),
            base_app_id: app_id,
            shadow_app_id: None,
            source: PreviewSource::Cli,
            repo: None,
            pr_number: None,
            branch: "p1".into(),
            commit_sha: None,
            built_commit_sha: None,
            hostname: "p1.previews.example.com".into(),
            status: PreviewStatus::Live,
            image_ref: None,
            url: None,
            job_id: None,
            created_at: Timestamp(now.0 - 10800),
            updated_at: Timestamp(now.0 - 10800),
            expires_at: Some(Timestamp(now.0 + 50000)),
            with_secrets: false,
            failure: None,
        };

        // P2: Created 2h ago, not expired
        let p2 = PreviewEnvironment {
            id: PreviewId::generate(),
            base_app_id: app_id,
            shadow_app_id: None,
            source: PreviewSource::Cli,
            repo: None,
            pr_number: None,
            branch: "p2".into(),
            commit_sha: None,
            built_commit_sha: None,
            hostname: "p2.previews.example.com".into(),
            status: PreviewStatus::Live,
            image_ref: None,
            url: None,
            job_id: None,
            created_at: Timestamp(now.0 - 7200),
            updated_at: Timestamp(now.0 - 7200),
            expires_at: Some(Timestamp(now.0 + 60000)),
            with_secrets: false,
            failure: None,
        };

        // P3: Created 1h ago, not expired
        let p3 = PreviewEnvironment {
            id: PreviewId::generate(),
            base_app_id: app_id,
            shadow_app_id: None,
            source: PreviewSource::Cli,
            repo: None,
            pr_number: None,
            branch: "p3".into(),
            commit_sha: None,
            built_commit_sha: None,
            hostname: "p3.previews.example.com".into(),
            status: PreviewStatus::Live,
            image_ref: None,
            url: None,
            job_id: None,
            created_at: Timestamp(now.0 - 3600),
            updated_at: Timestamp(now.0 - 3600),
            expires_at: Some(Timestamp(now.0 + 70000)),
            with_secrets: false,
            failure: None,
        };

        // P4: Expired 10s ago
        let p4 = PreviewEnvironment {
            id: PreviewId::generate(),
            base_app_id: app_id,
            shadow_app_id: None,
            source: PreviewSource::Cli,
            repo: None,
            pr_number: None,
            branch: "p4".into(),
            commit_sha: None,
            built_commit_sha: None,
            hostname: "p4.previews.example.com".into(),
            status: PreviewStatus::Live,
            image_ref: None,
            url: None,
            job_id: None,
            created_at: Timestamp(now.0 - 90000),
            updated_at: Timestamp(now.0 - 90000),
            expires_at: Some(Timestamp(now.0 - 10)),
            with_secrets: false,
            failure: None,
        };

        // P5: a teardown interrupted long enough ago to require reconciliation.
        let p5 = PreviewEnvironment {
            id: PreviewId::generate(),
            base_app_id: app_id,
            shadow_app_id: None,
            source: PreviewSource::Cli,
            repo: None,
            pr_number: None,
            branch: "p5".into(),
            commit_sha: None,
            built_commit_sha: None,
            hostname: "p5.previews.example.com".into(),
            status: PreviewStatus::Destroying,
            image_ref: None,
            url: None,
            job_id: None,
            created_at: Timestamp(now.0 - 10000),
            updated_at: Timestamp(now.0 - 3600),
            expires_at: Some(Timestamp(now.0 + 90000)),
            with_secrets: false,
            failure: None,
        };

        {
            let mut list = store.previews.lock().unwrap();
            list.push(p1.clone());
            list.push(p2.clone());
            list.push(p3.clone());
            list.push(p4.clone());
            list.push(p5.clone());
        }

        let to_reap = reap_due(&store, now).await.expect("reap_due");

        // Expiry is first, interrupted teardown recovery second, over-cap last.
        assert_eq!(to_reap.first(), Some(&p4.id), "expired previews retain first priority");
        assert_eq!(to_reap.get(1), Some(&p5.id), "stale teardown is reconciled before cap enforcement");
        assert!(to_reap.contains(&p4.id), "P4 must be reaped due to TTL expiry");
        assert!(to_reap.contains(&p5.id), "P5 must be reaped after interrupted teardown");
        assert!(to_reap.contains(&p1.id), "P1 must be reaped due to max_live capacity cap");

        // P2 and P3 should not be reaped
        assert!(!to_reap.contains(&p2.id), "P2 should not be reaped");
        assert!(!to_reap.contains(&p3.id), "P3 should not be reaped");
    }
}
