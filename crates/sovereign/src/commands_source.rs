//! `sovereign source` — manage git repository source and auto-pull tracking.
//!
//! Subcommands:
//! - `add`: Attach or update git source configuration for an app
//! - `list`: Display configured git sources
//! - `sync`: Fetch remote commit and record observed state without deploying
//! - `remove`: Detach git source from an app

use sovereign_core::domain::{AppId, GitSource, SecretStatus, Timestamp};
use sovereign_core::ports::StoragePort;

use crate::cli::SourceCmd;
use crate::commands::Dispatch;
use crate::commands_daemon::build_store;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// Dispatch `sovereign source` subcommands.
pub async fn run(cmd: &SourceCmd, out: &Output) -> Dispatch {
    let store = match build_store().await {
        Some(s) => s,
        None => return Dispatch::Err(AppExit::Generic),
    };

    match cmd {
        SourceCmd::Add {
            app,
            repo_url,
            git_ref,
            key_secret,
            subpath,
            auto_pull,
            poll,
            force_push_redeploys,
        } => {
            run_add(
                store.as_ref(),
                app,
                repo_url,
                git_ref,
                key_secret.as_deref(),
                subpath.as_deref(),
                *auto_pull,
                *poll,
                *force_push_redeploys,
                out,
            )
            .await
        }
        SourceCmd::List { app } => run_list(store.as_ref(), app.as_deref(), out).await,
        SourceCmd::Sync { app } => run_sync(store.as_ref(), app, out).await,
        SourceCmd::Remove { app } => run_remove(store.as_ref(), app, out).await,
    }
}

async fn resolve_app_id(store: &dyn StoragePort, app_str: &str) -> Result<AppId, String> {
    if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
        let app_id = AppId::from(uuid);
        if store.get_app(app_id).await.map_err(|e| e.to_string())?.is_some() {
            return Ok(app_id);
        }
    }
    match store.get_app_by_name(app_str).await.map_err(|e| e.to_string())? {
        Some(app) => Ok(app.id),
        None => Err(format!("app '{app_str}' not found")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_add(
    store: &dyn StoragePort,
    app: &str,
    repo_url: &str,
    git_ref: &str,
    key_secret: Option<&str>,
    subpath: Option<&str>,
    auto_pull: bool,
    poll: Option<u32>,
    force_push_redeploys: bool,
    out: &Output,
) -> Dispatch {
    if let Err(e) = sovereign_git::validate_ref(git_ref) {
        let _ = out.err(&format!("invalid git ref '{git_ref}': {e}"));
        return Dispatch::Err(AppExit::Usage);
    }

    let app_id = match resolve_app_id(store, app).await {
        Ok(id) => id,
        Err(e) => {
            let _ = out.err(&e);
            return Dispatch::Err(AppExit::Generic);
        }
    };

    let now = Timestamp::now();
    let existing = store.get_git_source(app_id).await.unwrap_or(None);

    let source = GitSource {
        app_id,
        repo_url: repo_url.to_string(),
        git_ref: git_ref.to_string(),
        key_secret_ref: key_secret.map(|s| s.to_string()),
        subpath: subpath.map(|s| s.to_string()),
        auto_pull,
        poll_interval_secs: poll,
        last_observed_commit: existing.as_ref().and_then(|s| s.last_observed_commit.clone()),
        last_deployed_commit: existing.as_ref().and_then(|s| s.last_deployed_commit.clone()),
        force_push_redeploys,
        created_at: existing.as_ref().map(|s| s.created_at).unwrap_or(now),
        updated_at: now,
    };

    if let Err(e) = store.upsert_git_source(source.clone()).await {
        let _ = out.err(&format!("failed to save git source: {e}"));
        return Dispatch::Err(AppExit::Generic);
    }

    if matches!(out.format(), crate::output::Format::Text) {
        let _ = out.ok(&format!(
            "git source configured for app '{app}' ({repo_url} @ {git_ref})"
        ));
    } else {
        let env = Envelope::ok(source);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

async fn run_list(store: &dyn StoragePort, app_filter: Option<&str>, out: &Output) -> Dispatch {
    let mut sources = Vec::new();
    if let Some(app_str) = app_filter {
        let app_id = match resolve_app_id(store, app_str).await {
            Ok(id) => id,
            Err(e) => {
                let _ = out.err(&e);
                return Dispatch::Err(AppExit::Generic);
            }
        };
        if let Ok(Some(src)) = store.get_git_source(app_id).await {
            sources.push(src);
        }
    } else {
        match store.list_apps(None).await {
            Ok(apps) => {
                for app in apps {
                    if let Ok(Some(src)) = store.get_git_source(app.id).await {
                        sources.push(src);
                    }
                }
            }
            Err(e) => {
                let _ = out.err(&format!("failed to list apps: {e}"));
                return Dispatch::Err(AppExit::Generic);
            }
        }
    }

    if matches!(out.format(), crate::output::Format::Text) {
        if sources.is_empty() {
            let _ = out.text("No git sources configured.");
        } else {
            for src in &sources {
                let _ = out.text(&format!(
                    "App: {}\n  Repo: {}\n  Ref:  {}\n  Auto-pull: {}\n  Poll: {:?}s\n  Observed: {}\n  Deployed: {}",
                    src.app_id,
                    src.repo_url,
                    src.git_ref,
                    src.auto_pull,
                    src.poll_interval_secs,
                    src.last_observed_commit.as_deref().unwrap_or("none"),
                    src.last_deployed_commit.as_deref().unwrap_or("none")
                ));
            }
        }
    } else {
        let env = Envelope::ok(sources);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

#[derive(serde::Serialize)]
struct SyncReport {
    git_ref: String,
    observed_commit: String,
    deployed_commit: Option<String>,
    would_deploy: bool,
}

async fn run_sync(store: &dyn StoragePort, app: &str, out: &Output) -> Dispatch {
    let app_id = match resolve_app_id(store, app).await {
        Ok(id) => id,
        Err(e) => {
            let _ = out.err(&e);
            return Dispatch::Err(AppExit::Generic);
        }
    };

    let source = match store.get_git_source(app_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            let _ = out.err(&format!("no git source configured for app '{app}'"));
            return Dispatch::Err(AppExit::Generic);
        }
        Err(e) => {
            let _ = out.err(&format!("failed to query git source: {e}"));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    // Resolve ssh key if configured
    let ssh_key_bytes: Option<Vec<u8>> = if let Some(secret_name) = &source.key_secret_ref {
        let secrets_port = match connect::connect_secrets().await {
            Some(s) => s,
            None => {
                let _ = out.err("master key not available; cannot decrypt ssh key secret");
                return Dispatch::Err(AppExit::Upstream);
            }
        };
        let app_secrets = match store.list_secrets(app_id).await {
            Ok(s) => s,
            Err(e) => {
                let _ = out.err(&format!("failed to list secrets: {e}"));
                return Dispatch::Err(AppExit::Generic);
            }
        };
        let row = app_secrets
            .into_iter()
            .find(|s| &s.key == secret_name && s.status == SecretStatus::Active);

        match row {
            Some(secret) => match secrets_port.decrypt(&secret.ciphertext) {
                Ok(plain) => Some(plain),
                Err(e) => {
                    let _ = out.err(&format!("failed to decrypt ssh key secret: {e}"));
                    return Dispatch::Err(AppExit::Generic);
                }
            },
            None => {
                let _ = out.err(&format!("ssh key secret '{secret_name}' not found for app"));
                return Dispatch::Err(AppExit::Generic);
            }
        }
    } else {
        None
    };

    let remote_refs = match sovereign_git::ls_remote(&source.repo_url, ssh_key_bytes.as_deref()) {
        Ok(refs) => refs,
        Err(e) => {
            let _ = out.err(&format!("git ls-remote failed: {e}"));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    // Find the commit for source.git_ref (or matching branch name)
    let matched_commit = remote_refs.iter().find_map(|(r_name, r_sha)| {
        if r_name == &source.git_ref || r_name == &format!("refs/heads/{}", source.git_ref) {
            Some(r_sha.clone())
        } else {
            None
        }
    });

    let observed_commit = match matched_commit {
        Some(sha) => sha,
        None => {
            let _ = out.err(&format!("ref '{}' not found on remote", source.git_ref));
            return Dispatch::Err(AppExit::Generic);
        }
    };

    let now = Timestamp::now();
    // Update observed commit in storage via CAS
    let _ = store
        .record_observed_commit(
            app_id,
            source.last_observed_commit.as_deref(),
            &observed_commit,
            now,
        )
        .await;

    let would_deploy = source.auto_pull
        && source.last_deployed_commit.as_deref() != Some(&observed_commit);

    let report = SyncReport {
        git_ref: source.git_ref,
        observed_commit,
        deployed_commit: source.last_deployed_commit,
        would_deploy,
    };

    if matches!(out.format(), crate::output::Format::Text) {
        let _ = out.text(&format!(
            "ref: {}\nobserved_commit: {}\ndeployed_commit: {}\nwould_deploy: {}",
            report.git_ref,
            report.observed_commit,
            report.deployed_commit.as_deref().unwrap_or("none"),
            report.would_deploy
        ));
    } else {
        let env = Envelope::ok(report);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

async fn run_remove(store: &dyn StoragePort, app: &str, out: &Output) -> Dispatch {
    let app_id = match resolve_app_id(store, app).await {
        Ok(id) => id,
        Err(e) => {
            let _ = out.err(&e);
            return Dispatch::Err(AppExit::Generic);
        }
    };

    if let Err(e) = store.delete_git_source(app_id).await {
        let _ = out.err(&format!("failed to remove git source: {e}"));
        return Dispatch::Err(AppExit::Generic);
    }

    if matches!(out.format(), crate::output::Format::Text) {
        let _ = out.ok(&format!("git source removed for app '{app}'"));
    } else {
        let env = Envelope::ok(serde_json::json!({ "removed": true }));
        let _ = out.success(&env);
    }
    Dispatch::Ok
}
