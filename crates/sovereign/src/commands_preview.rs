//! `sovereign preview` — ephemeral preview environments CLI suite (Phase 15.4).

use std::sync::Arc;

use sovereign_core::domain::{
    job_kind, preview_app_name, preview_hostname, AppKind, NewJob, PreviewEnvironment,
    PreviewId, PreviewJobParams, PreviewPolicy, PreviewSource, PreviewStatus, Timestamp,
};
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_storage_sqlite::SqliteState;

use crate::cli::PreviewCmd;
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

pub async fn run(cmd: &PreviewCmd, out: &Output) -> Dispatch {
    let db_path = connect::default_db_path();
    let state = match SqliteState::open(&db_path).await {
        Ok(s) => s,
        Err(e) => {
            return err(out, AppExit::Upstream, &format!("cannot open database: {e}"));
        }
    };
    let storage: Arc<dyn StoragePort> = Arc::new(state.clone());
    let jobs: Arc<dyn JobPort> = Arc::new(state);
    run_with_ports(storage, jobs, cmd, out).await
}

pub async fn run_with_ports(
    storage: Arc<dyn StoragePort>,
    jobs: Arc<dyn JobPort>,
    cmd: &PreviewCmd,
    out: &Output,
) -> Dispatch {
    match cmd {
        PreviewCmd::Enable {
            app,
            domain_suffix,
            max_live,
            ttl_hours,
            with_secrets,
        } => {
            enable(
                &storage,
                app,
                domain_suffix,
                *max_live,
                *ttl_hours,
                *with_secrets,
                out,
            )
            .await
        }
        PreviewCmd::Disable { app, destroy_now } => {
            disable(&storage, &jobs, app, *destroy_now, out).await
        }
        PreviewCmd::Create {
            app,
            branch,
            commit,
            hostname,
            with_secrets,
            ttl_hours,
        } => {
            create(
                &storage,
                &jobs,
                app,
                branch.as_deref(),
                commit.as_deref(),
                hostname.as_deref(),
                *with_secrets,
                *ttl_hours,
                out,
            )
            .await
        }
        PreviewCmd::List { app, json } => list(&storage, app.as_deref(), *json, out).await,
        PreviewCmd::Destroy { target, app } => {
            destroy(&storage, &jobs, target, app.as_deref(), out).await
        }
    }
}

async fn enable(
    storage: &Arc<dyn StoragePort>,
    app_name: &str,
    domain_suffix: &str,
    max_live: u32,
    ttl_hours: u32,
    with_secrets: bool,
    out: &Output,
) -> Dispatch {
    let app = match storage.get_app_by_name(app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(out, AppExit::Generic, &format!("app `{app_name}` not found")),
        Err(e) => return err(out, AppExit::Upstream, &format!("database error: {e}")),
    };

    let suffix = domain_suffix.trim().trim_start_matches('.').to_ascii_lowercase();
    if !(1..=20).contains(&max_live) {
        return err(out, AppExit::Usage, "--max-live must be between 1 and 20");
    }
    if !(1..=720).contains(&ttl_hours) {
        return err(out, AppExit::Usage, "--ttl-hours must be between 1 and 720");
    }
    if preview_hostname("preview-probe", &suffix).is_err() {
        return err(out, AppExit::Usage, "invalid --domain-suffix; use a lowercase DNS suffix such as previews.example.com");
    }

    // A preview suffix is not merely a string: it must be backed by a verified
    // wildcard or exact suffix domain owned by this app before policy is enabled.
    let wildcard = format!("*.{suffix}");
    let parent = match storage.get_domain_by_hostname(&wildcard).await {
        Ok(Some(domain)) => Some(domain),
        Ok(None) => match storage.get_domain_by_hostname(&suffix).await {
            Ok(domain) => domain,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot inspect preview parent domain: {e}")),
        },
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot inspect wildcard preview domain: {e}")),
    };
    match parent {
        Some(domain) if domain.app_id == app.id && domain.is_verified() => {}
        Some(domain) if domain.app_id != app.id => {
            return err(out, AppExit::Usage, "preview suffix is registered to a different app");
        }
        Some(_) => return err(out, AppExit::Usage, "preview parent domain must be verified first"),
        None => return err(out, AppExit::Usage, "add and verify the wildcard or suffix domain before enabling previews"),
    }

    let policy = PreviewPolicy {
        app_id: app.id,
        enabled: true,
        domain_suffix: suffix,
        max_live,
        ttl_hours,
        with_secrets,
        updated_at: Timestamp::now(),
    };
    if let Err(e) = storage.set_preview_policy(&policy).await {
        return err(out, AppExit::Upstream, &format!("failed to set preview policy: {e}"));
    }
    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!(
            "Preview environments enabled for `{}` (domain suffix: .{}, max live: {}, TTL: {}h, webhook secret copying: {})",
            app.name, policy.domain_suffix, policy.max_live, policy.ttl_hours, policy.with_secrets
        ));
    } else {
        let _ = out.success(&Envelope::ok(policy));
    }
    Dispatch::Ok
}

async fn disable(
    storage: &Arc<dyn StoragePort>,
    jobs: &Arc<dyn JobPort>,
    app_name: &str,
    destroy_now: bool,
    out: &Output,
) -> Dispatch {
    let app = match storage.get_app_by_name(app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(out, AppExit::Generic, &format!("app `{app_name}` not found")),
        Err(e) => return err(out, AppExit::Upstream, &format!("database error: {e}")),
    };
    let mut policy = match storage.get_preview_policy(app.id).await {
        Ok(Some(p)) => p,
        Ok(None) => PreviewPolicy { app_id: app.id, ..Default::default() },
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot read preview policy: {e}")),
    };
    policy.enabled = false;
    policy.updated_at = Timestamp::now();
    if let Err(e) = storage.set_preview_policy(&policy).await {
        return err(out, AppExit::Upstream, &format!("failed to update policy: {e}"));
    }

    let mut queued = 0usize;
    if destroy_now {
        let previews = match storage.list_previews(app.id).await {
            Ok(rows) => rows,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot list previews for teardown: {e}")),
        };
        for preview in previews.into_iter().filter(|p| p.status.is_open() && p.status != PreviewStatus::Destroying) {
            let params = PreviewJobParams {
                preview_id: preview.id,
                base_app_id: app.id,
                branch: preview.branch.clone(),
                commit_sha: preview.commit_sha.clone(),
            };
            let job = NewJob::new(job_kind::PREVIEW_DOWN, "cli")
                .scoped(format!("preview:{}", preview.id))
                .idempotent(format!("preview-down:{}", preview.id))
                .attempts(3)
                .params(serde_json::to_value(params).expect("preview down params serialize"));
            let submitted = match jobs.submit_job(job).await {
                Ok(job) => job,
                Err(e) => return err(out, AppExit::Upstream, &format!("failed to enqueue teardown for preview {}: {e}", preview.id)),
            };
            if let Err(e) = storage.update_preview_status(
                preview.id,
                PreviewStatus::Destroying,
                preview.shadow_app_id,
                preview.image_ref.as_deref(),
                preview.url.as_deref(),
                Some(submitted.id),
                Timestamp::now(),
            ).await {
                return err(out, AppExit::Upstream, &format!("queued teardown job {} but could not persist preview state: {e}", submitted.id));
            }
            queued += 1;
        }
    }
    let message = if destroy_now {
        format!("Preview environments disabled for `{}` (queued teardown of {queued} previews)", app.name)
    } else {
        format!("Preview environments disabled for `{}`", app.name)
    };
    if out.format() == crate::output::Format::Text {
        let _ = out.text(&message);
    } else {
        let _ = out.success(&Envelope::ok(serde_json::json!({
            "app": app.name, "enabled": false, "queued_teardowns": queued
        })));
    }
    Dispatch::Ok
}

#[allow(clippy::too_many_arguments)]
async fn create(
    storage: &Arc<dyn StoragePort>,
    jobs: &Arc<dyn JobPort>,
    app_name: &str,
    branch_opt: Option<&str>,
    commit_opt: Option<&str>,
    hostname_opt: Option<&str>,
    with_secrets: bool,
    ttl_hours_opt: Option<u32>,
    out: &Output,
) -> Dispatch {
    let app = match storage.get_app_by_name(app_name).await {
        Ok(Some(a)) => a,
        Ok(None) => return err(out, AppExit::Generic, &format!("app `{app_name}` not found")),
        Err(e) => return err(out, AppExit::Upstream, &format!("database error: {e}")),
    };
    let policy = match storage.get_preview_policy(app.id).await {
        Ok(Some(p)) if p.enabled => p,
        Ok(_) => return err(out, AppExit::Usage, &format!("preview environments are not enabled for `{app_name}`")),
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot read preview policy: {e}")),
    };
    let ttl_hours = ttl_hours_opt.unwrap_or(policy.ttl_hours);
    if !(1..=720).contains(&ttl_hours) {
        return err(out, AppExit::Usage, "--ttl-hours must be between 1 and 720");
    }

    let git_source = match storage.get_git_source(app.id).await {
        Ok(source) => source,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot read git source: {e}")),
    };
    let default_branch = git_source.as_ref().map(|s| s.git_ref.strip_prefix("refs/heads/").unwrap_or(&s.git_ref).to_string());
    let branch = branch_opt.map(str::to_string).or(default_branch).unwrap_or_else(|| "manual".to_string());
    if branch != "manual" {
        if let Err(e) = sovereign_git::validate_ref(&branch) {
            return err(out, AppExit::Usage, &format!("invalid branch ref: {e}"));
        }
        if git_source.is_none() {
            return err(out, AppExit::Usage, "branch-based previews require a configured git source");
        }
    }
    let commit_sha = commit_opt.map(str::to_string);
    if let Some(sha) = &commit_sha {
        if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return err(out, AppExit::Usage, "--commit must be a hexadecimal Git commit SHA (7–64 characters)");
        }
        if git_source.is_none() {
            return err(out, AppExit::Usage, "commit-specific previews require a configured git source");
        }
    }

    let suffix = policy.domain_suffix.trim_start_matches('.');
    let preview_name = preview_app_name(&app.name, &branch, None);
    let hostname = match hostname_opt {
        None => match preview_hostname(&preview_name, suffix) {
            Ok(h) => h,
            Err(e) => return err(out, AppExit::Usage, &format!("invalid preview hostname: {e}")),
        },
        Some(raw) => {
            let expected_suffix = format!(".{suffix}");
            let host = raw.trim_end_matches('.');
            if host != raw || !host.ends_with(&expected_suffix) {
                return err(out, AppExit::Usage, "--hostname must be a lowercase child hostname beneath the configured preview suffix");
            }
            let label = &host[..host.len() - expected_suffix.len()];
            match preview_hostname(label, suffix) {
                Ok(canonical) if canonical == host => canonical,
                _ => return err(out, AppExit::Usage, "--hostname is not a valid preview DNS name"),
            }
        }
    };

    let previews = match storage.list_previews(app.id).await {
        Ok(rows) => rows,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot inspect preview capacity: {e}")),
    };
    let mut active: Vec<_> = previews.into_iter().filter(|p| p.status.occupies_capacity()).collect();
    active.sort_by_key(|p| p.created_at);
    if active.len() as u32 >= policy.max_live {
        let oldest = &active[0];
        let params = PreviewJobParams {
            preview_id: oldest.id, base_app_id: app.id,
            branch: oldest.branch.clone(), commit_sha: oldest.commit_sha.clone(),
        };
        let job = NewJob::new(job_kind::PREVIEW_DOWN, "cli")
            .scoped(format!("preview:{}", oldest.id))
            .idempotent(format!("preview-down:{}", oldest.id))
            .attempts(3)
            .params(serde_json::to_value(params).expect("preview down params serialize"));
        let submitted = match jobs.submit_job(job).await {
            Ok(job) => job,
            Err(e) => return err(out, AppExit::Upstream, &format!("max-live cap reached; failed to enqueue oldest preview teardown: {e}")),
        };
        if let Err(e) = storage.update_preview_status(
            oldest.id, PreviewStatus::Destroying, oldest.shadow_app_id,
            oldest.image_ref.as_deref(), oldest.url.as_deref(), Some(submitted.id), Timestamp::now()
        ).await {
            return err(out, AppExit::Upstream, &format!("queued cap teardown {} but failed to persist preview state: {e}", submitted.id));
        }
    }

    let now = Timestamp::now();
    let preview = PreviewEnvironment {
        id: PreviewId::generate(), base_app_id: app.id, shadow_app_id: None,
        source: PreviewSource::Cli, repo: git_source.as_ref().map(|s| s.repo_url.clone()),
        pr_number: None, branch: branch.clone(), commit_sha: commit_sha.clone(),
        hostname, status: PreviewStatus::Pending, image_ref: None, url: None, job_id: None,
        created_at: now, updated_at: now, expires_at: Some(now + Timestamp(ttl_hours as i64 * 3600)),
        with_secrets, failure: None,
    };
    if let Err(e) = storage.create_preview(&preview).await {
        return err(out, AppExit::Upstream, &format!("failed to create preview row: {e}"));
    }

    let params = PreviewJobParams {
        preview_id: preview.id, base_app_id: app.id, branch,
        commit_sha: commit_sha.clone(),
    };
    let commit_tag = commit_sha.as_deref().unwrap_or("head");
    let new_job = NewJob::new(job_kind::PREVIEW_UP, "cli")
        .scoped(format!("preview:{}", preview.id))
        .idempotent(format!("preview-up:{}:{}", preview.id, commit_tag))
        .attempts(3)
        .params(serde_json::to_value(params).expect("preview up params serialize"));
    let submitted = match jobs.submit_job(new_job).await {
        Ok(job) => job,
        Err(e) => {
            let failure = sovereign_core::domain::FailureReport::new(
                sovereign_core::domain::DeployStep::Resolved,
                sovereign_core::domain::FailureCode::UpstreamUnreachable,
                sovereign_core::domain::ErrorClass::Retryable,
                "preview job could not be queued",
            ).with_upstream(e.to_string());
            let _ = storage.set_preview_failure(preview.id, &failure, Timestamp::now()).await;
            return err(out, AppExit::Upstream, &format!("preview row {} was created but its job was not queued: {e}", preview.id));
        }
    };
    if let Err(e) = storage.update_preview_status(
        preview.id, PreviewStatus::Pending, None, None, None, Some(submitted.id), Timestamp::now()
    ).await {
        return err(out, AppExit::Upstream, &format!("job {} was queued but preview job id could not be persisted: {e}", submitted.id));
    }

    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("Preview environment {} created (hostname: {}, job: {})", preview.id, preview.hostname, submitted.id));
    } else {
        let _ = out.success(&Envelope::ok(serde_json::json!({
            "preview_id": preview.id, "hostname": preview.hostname,
            "status": preview.status.as_str(), "job_id": submitted.id,
            "with_secrets": preview.with_secrets,
        })));
    }
    Dispatch::Ok
}

async fn list(
    storage: &Arc<dyn StoragePort>,
    app_name_opt: Option<&str>,
    json: bool,
    out: &Output,
) -> Dispatch {
    let previews = if let Some(app_name) = app_name_opt {
        let app = match storage.get_app_by_name(app_name).await {
            Ok(Some(a)) => a,
            Ok(None) => return err(out, AppExit::Generic, &format!("app `{app_name}` not found")),
            Err(e) => return err(out, AppExit::Upstream, &format!("database error: {e}")),
        };
        match storage.list_previews(app.id).await {
            Ok(rows) => rows,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot list previews: {e}")),
        }
    } else {
        let apps = match storage.list_apps_by_kind(AppKind::Primary).await {
            Ok(rows) => rows,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot list apps: {e}")),
        };
        let mut all = Vec::new();
        for app in apps {
            match storage.list_previews(app.id).await {
                Ok(rows) => all.extend(rows),
                Err(e) => return err(out, AppExit::Upstream, &format!("cannot list previews for `{}`: {e}", app.name)),
            }
        }
        all.sort_by_key(|p| std::cmp::Reverse(p.created_at));
        all
    };
    if json || out.format() != crate::output::Format::Text {
        let _ = out.success(&Envelope::ok(&previews));
        return Dispatch::Ok;
    }
    if previews.is_empty() {
        let _ = out.text("No preview environments found.");
        return Dispatch::Ok;
    }
    let mut lines = vec![format!("{:<36} {:<15} {:<12} {:<30} {:<10} {:<12}", "PREVIEW ID", "BRANCH", "STATUS", "HOSTNAME", "EXPIRES", "JOB")];
    let now = Timestamp::now();
    for preview in previews {
        let expires = match preview.expires_at {
            Some(exp) if exp > now => format!("{}h", (exp.as_secs() - now.as_secs()) / 3600),
            Some(_) => "expired".into(), None => "never".into(),
        };
        lines.push(format!("{:<36} {:<15} {:<12} {:<30} {:<10} {:<12}",
            preview.id, preview.branch, preview.status.as_str(), preview.hostname, expires,
            preview.job_id.map(|id| id.to_string()).unwrap_or_else(|| "-".into())));
        if let Some(failure) = &preview.failure {
            lines.push(format!("  failure: {} — {}", failure.code.as_str(), failure.message));
            if let Some(hint) = &failure.hint { lines.push(format!("  hint: {hint}")); }
        }
    }
    let _ = out.text(&lines.join("\n"));
    Dispatch::Ok
}

async fn destroy(
    storage: &Arc<dyn StoragePort>,
    jobs: &Arc<dyn JobPort>,
    target: &str,
    app_name_opt: Option<&str>,
    out: &Output,
) -> Dispatch {
    let preview = if let Ok(uuid) = uuid::Uuid::parse_str(target) {
        match storage.get_preview(PreviewId::from(uuid)).await {
            Ok(value) => value,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot read preview: {e}")),
        }
    } else {
        let Some(app_name) = app_name_opt else {
            return err(out, AppExit::Usage, "destroying a preview by branch name requires --app <name>");
        };
        let app = match storage.get_app_by_name(app_name).await {
            Ok(Some(app)) => app,
            Ok(None) => return err(out, AppExit::Generic, &format!("app `{app_name}` not found")),
            Err(e) => return err(out, AppExit::Upstream, &format!("database error: {e}")),
        };
        match storage.find_open_preview(app.id, target).await {
            Ok(value) => value,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot find preview: {e}")),
        }
    };
    let Some(preview) = preview else {
        return err(out, AppExit::Generic, &format!("preview `{target}` not found"));
    };
    if preview.status == PreviewStatus::Destroyed {
        if out.format() == crate::output::Format::Text { let _ = out.text(&format!("Preview {} is already destroyed.", preview.id)); }
        else { let _ = out.success(&Envelope::ok(serde_json::json!({"preview_id": preview.id, "status": "destroyed"}))); }
        return Dispatch::Ok;
    }
    let params = PreviewJobParams {
        preview_id: preview.id, base_app_id: preview.base_app_id,
        branch: preview.branch.clone(), commit_sha: preview.commit_sha.clone(),
    };
    let down = NewJob::new(job_kind::PREVIEW_DOWN, "cli")
        .scoped(format!("preview:{}", preview.id))
        .idempotent(format!("preview-down:{}", preview.id))
        .attempts(3)
        .params(serde_json::to_value(params).expect("preview down params serialize"));
    let submitted = match jobs.submit_job(down).await {
        Ok(job) => job,
        Err(e) => return err(out, AppExit::Upstream, &format!("failed to enqueue preview teardown: {e}")),
    };
    if preview.status != PreviewStatus::Destroying {
        if let Err(e) = storage.update_preview_status(
            preview.id, PreviewStatus::Destroying, preview.shadow_app_id,
            preview.image_ref.as_deref(), preview.url.as_deref(), Some(submitted.id), Timestamp::now()
        ).await {
            return err(out, AppExit::Upstream, &format!("teardown job {} queued but preview state update failed: {e}", submitted.id));
        }
    }
    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("Preview environment {} marked for teardown (job: {})", preview.id, submitted.id));
    } else {
        let _ = out.success(&Envelope::ok(serde_json::json!({"preview_id": preview.id, "status": "destroying", "job_id": submitted.id})));
    }
    Dispatch::Ok
}

fn err(out: &Output, exit: AppExit, message: &str) -> Dispatch {
    let _ = out.err(message);
    Dispatch::Err(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{AppEnv, AppKind, GitSource, NewApp, NewDomain};

    async fn fresh() -> SqliteState {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        SqliteState::open_in_memory_named(&format!("test-preview-cmd-{pid}-{n}"))
            .await
            .expect("open in-memory")
    }

    #[tokio::test]
    async fn test_preview_cli_lifecycle() {
        let s = Arc::new(fresh().await);
        let storage: Arc<dyn StoragePort> = s.clone();
        let jobs: Arc<dyn JobPort> = s.clone();
        let out = Output::new(crate::output::Format::Json, false);

        // 1. Create base app
        let app = storage
            .create_app(
                NewApp {
                    name: "my-web".into(),
                    owner: "user:alice".into(),
                    env: AppEnv::Dev,
                    git_repo: Some("https://github.com/my/web.git".into()),
                    image_ref: None,
                    config_yaml: "kind: app\n".into(),
                    health_path: Some("/healthz".into()),
                    kind: AppKind::Primary,
                    ..Default::default()
                },
                "user:alice",
            )
            .await
            .expect("create app");

        let parent = storage.add_domain(NewDomain::new(app.id, "*.previews.local"), "user:alice").await.unwrap();
        assert_eq!(parent.hostname, "*.previews.local");
        storage.verify_domain("*.previews.local", "manual", "user:alice").await.unwrap();
        let now = Timestamp::now();
        storage.upsert_git_source(GitSource {
            app_id: app.id,
            repo_url: "https://github.com/my/web.git".into(),
            git_ref: "main".into(),
            key_secret_ref: None,
            subpath: None,
            auto_pull: true,
            poll_interval_secs: Some(60),
            last_observed_commit: None,
            last_deployed_commit: None,
            force_push_redeploys: false,
            created_at: now,
            updated_at: now,
        }).await.unwrap();

        // 2. Enable preview environments
        let enable_cmd = PreviewCmd::Enable {
            app: "my-web".into(),
            domain_suffix: "previews.local".into(),
            max_live: 3,
            ttl_hours: 48,
            with_secrets: false,
        };
        let res_enable = run_with_ports(storage.clone(), jobs.clone(), &enable_cmd, &out).await;
        assert!(matches!(res_enable, Dispatch::Ok));

        let policy = storage.get_preview_policy(app.id).await.unwrap().unwrap();
        assert!(policy.enabled);
        assert_eq!(policy.domain_suffix, "previews.local");
        assert_eq!(policy.max_live, 3);

        // 3. Create a preview
        let create_cmd = PreviewCmd::Create {
            app: "my-web".into(),
            branch: Some("feat/login".into()),
            commit: Some("c0ffee1".into()),
            hostname: None,
            with_secrets: true,
            ttl_hours: None,
        };
        let res_create = run_with_ports(storage.clone(), jobs.clone(), &create_cmd, &out).await;
        assert!(matches!(res_create, Dispatch::Ok));

        // 4. List previews
        let list_cmd = PreviewCmd::List {
            app: Some("my-web".into()),
            json: true,
        };
        let res_list = run_with_ports(storage.clone(), jobs.clone(), &list_cmd, &out).await;
        assert!(matches!(res_list, Dispatch::Ok));

        let previews = storage.list_previews(app.id).await.unwrap();
        assert_eq!(previews.len(), 1);
        let prev = &previews[0];
        assert_eq!(prev.branch, "feat/login");
        assert_eq!(prev.commit_sha.as_deref(), Some("c0ffee1"));
        assert!(prev.with_secrets, "the create-level --with-secrets flag must be persisted per preview");

        // 5. Destroy preview
        let destroy_cmd = PreviewCmd::Destroy {
            target: prev.id.to_string(),
            app: Some("my-web".into()),
        };
        let res_destroy = run_with_ports(storage.clone(), jobs.clone(), &destroy_cmd, &out).await;
        assert!(matches!(res_destroy, Dispatch::Ok));

        // 6. Disable preview policy
        let disable_cmd = PreviewCmd::Disable {
            app: "my-web".into(),
            destroy_now: false,
        };
        let res_disable = run_with_ports(storage.clone(), jobs.clone(), &disable_cmd, &out).await;
        assert!(matches!(res_disable, Dispatch::Ok));

        let policy_after = storage.get_preview_policy(app.id).await.unwrap().unwrap();
        assert!(!policy_after.enabled);
    }
}

