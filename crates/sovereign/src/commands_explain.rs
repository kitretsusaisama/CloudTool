// `sovereign explain` — diagnose why a deployment or job failed (Phase 14.1).

use std::sync::Arc;

use sovereign_core::domain::{DeploymentId, JobId};
use sovereign_core::error::AppError;
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::commands::Dispatch;
use crate::commands_deploy::default_db_path;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

#[instrument(skip(out))]
pub async fn run(id_str: &str, json: bool, out: &Output) -> Dispatch {
    let db_path = default_db_path();
    let state = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            let error = AppError::Storage(e.to_string());
            return err_app(out, AppExit::Upstream, &error, "cannot open storage", id_str);
        }
    };
    run_with_state(state.clone(), state, id_str, json, out).await
}

pub async fn run_with_state(
    storage: Arc<dyn StoragePort>,
    jobs: Arc<dyn JobPort>,
    id_str: &str,
    json: bool,
    out: &Output,
) -> Dispatch {
    // The id could be a DeploymentId or a JobId.
    let parsed_uuid = match uuid::Uuid::parse_str(id_str) {
        Ok(u) => u,
        Err(_) => {
            let error = AppError::validation("identifier must be a UUID");
            return err_app(out, AppExit::Usage, &error, format!("invalid UUID: {id_str}"), id_str);
        }
    };

    let dep_id = DeploymentId::from(parsed_uuid);
    let job_id = JobId::from(parsed_uuid);

    // 1. Try finding deployment by dep_id
    let mut deployment = match storage.get_deployment(dep_id).await {
        Ok(value) => value,
        Err(error) => return err_app(out, AppExit::Upstream, &error, "failed to read deployment", id_str),
    };
    let mut job = match jobs.get_job(job_id).await {
        Ok(value) => value,
        Err(error) => return err_app(out, AppExit::Upstream, &error, "failed to read job", id_str),
    };

    if deployment.is_none() && job.is_some() {
        // Id was a JobId; resolve linked deployment.
        deployment = match storage.get_deployment_by_job_id(job_id).await {
            Ok(value) => value,
            Err(error) => return err_app(out, AppExit::Upstream, &error, "failed to resolve linked deployment", id_str),
        };
    } else if let Some(dep) = &deployment {
        // Id was a DeploymentId; if job not loaded, resolve linked job.
        if job.is_none() {
            if let Some(jid) = dep.job_id {
                job = match jobs.get_job(jid).await {
                    Ok(value) => value,
                    Err(error) => return err_app(out, AppExit::Upstream, &error, "failed to resolve linked job", id_str),
                };
            }
        }
    }

    if deployment.is_none() && job.is_none() {
        let error = AppError::not_found("deployment or job");
        return err_app(
            out,
            AppExit::Usage,
            &error,
            format!("no deployment or job found with id `{id_str}`"),
            id_str,
        );
    }

    let failure_report = deployment.as_ref().and_then(|d| d.failure.clone());

    if out.format() == crate::output::Format::Text && !json {
        let _ = out.text(&format!("Explain for id: {id_str}"));
        if let Some(dep) = &deployment {
            let _ = out.text(&format!("  deployment: {} ({})", dep.id, dep.status));
        }
        if let Some(j) = &job {
            let _ = out.text(&format!("  job:        {} ({})", j.id, j.state));
            if let Some(err_class) = j.error_class {
                let _ = out.text(&format!("  error_class: {}", err_class.as_str()));
            }
        }
        if let Some(report) = &failure_report {
            let _ = out.text(&format!("  step:       {}", report.step.as_str()));
            let _ = out.text(&format!("  code:       {}", report.code.as_str()));
            let _ = out.text(&format!("  class:      {}", report.class.as_str()));
            let _ = out.text(&format!("  message:    {}", report.message));
            if let Some(hint) = &report.hint {
                let _ = out.text(&format!("  hint:       {hint}"));
            }
            if let Some(upstream) = &report.upstream {
                let _ = out.text(&format!("  upstream:   {upstream}"));
            }
        } else if let Some(dep) = &deployment {
            if let Some(err_msg) = &dep.error {
                let _ = out.text(&format!("  error:      {err_msg}"));
            }
        }
    } else {
        let env = Envelope::ok(serde_json::json!({
            "id": id_str,
            "deployment": deployment.as_ref().map(|d| serde_json::json!({
                "id": d.id,
                "status": d.status,
                "job_id": d.job_id,
                "error": d.error,
                "failure": d.failure,
            })),
            "job": job.as_ref().map(|j| serde_json::json!({
                "id": j.id,
                "state": j.state,
                "error": j.error,
                "error_class": j.error_class.map(|c| c.as_str()),
                "checkpoint": j.checkpoint_json,
            })),
            "failure": failure_report,
        }));
        let _ = out.success(&env);
    }

    Dispatch::Ok
}

fn err_app(
    out: &Output,
    exit: AppExit,
    error: &AppError,
    message: impl Into<String>,
    instance: &str,
) -> Dispatch {
    let message = message.into();
    if out.format() == crate::output::Format::Text {
        let _ = out.err(&message);
    } else {
        let env = Envelope::<serde_json::Value>::err_app(
            exit,
            serde_json::Value::Null,
            error,
            message,
            Some(instance.to_string()),
        );
        let _ = out.error(&env);
    }
    Dispatch::Err(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::{
        AppEnv, AppKind, DeployStep, DeploymentEvent, DeploymentStatus, ErrorClass, FailureCode,
        FailureReport, NewApp, NewDeployment, NewJob, Strategy,
    };

    async fn fresh() -> SqliteState {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        SqliteState::open_in_memory_named(&format!("test-explain-{pid}-{n}"))
            .await
            .expect("open in-memory")
    }

    #[tokio::test]
    async fn test_explain_not_found() {
        let out = Output::new(crate::output::Format::Text, false);
        let s = Arc::new(fresh().await);
        let res = run_with_state(
            s.clone(),
            s,
            "00000000-0000-0000-0000-000000000000",
            false,
            &out,
        )
        .await;
        assert!(matches!(res, Dispatch::Err(AppExit::Usage)));
    }

    #[tokio::test]
    async fn test_explain_deployment_and_linked_job() {
        let s = Arc::new(fresh().await);
        let out = Output::new(crate::output::Format::Json, false);

        let app = s
            .create_app(
                NewApp {
                    name: "explain-app".into(),
                    owner: "user:alice".into(),
                    env: AppEnv::Dev,
                    git_repo: None,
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

        let job = s.submit_job(NewJob::new("deploy", "user:alice")).await.expect("submit job");

        let dep = s
            .begin_deployment(
                NewDeployment {
                    app_id: app.id,
                    image_ref: "app:v1".into(),
                    strategy: Strategy::BlueGreen,
                    triggered_by: "user:alice".into(),
                    risk_score: None,
                    job_id: Some(job.id),
                },
                "user:alice",
            )
            .await
            .expect("begin_deployment");

        let report = FailureReport::new(
            DeployStep::Healthy,
            FailureCode::HealthTimeout,
            ErrorClass::Retryable,
            "timed out waiting for 200 OK from /healthz",
        )
        .with_hint("verify port bindings in app.yaml");

        s.transition_deployment(
            dep.id,
            DeploymentEvent {
                to: DeploymentStatus::Failed,
                error: Some("health check timeout".into()),
                failure: Some(report),
                actor: "user:alice".into(),
            },
            "user:alice",
        )
        .await
        .expect("transition");

        // 1. Explain via deployment ID
        let res_dep = run_with_state(s.clone(), s.clone(), &dep.id.to_string(), true, &out).await;
        assert!(matches!(res_dep, Dispatch::Ok));

        // 2. Explain via job ID
        let res_job = run_with_state(s.clone(), s.clone(), &job.id.to_string(), false, &out).await;
        assert!(matches!(res_job, Dispatch::Ok));
    }
}

