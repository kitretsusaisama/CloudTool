// MCP tool definitions and implementations.

use futures::StreamExt;
use serde_json::json;
use sovereign_core::domain::{App, AppId, JobId, JobState, PreviewId, RouteObservation, Timestamp};
use sovereign_core::error::AppError;
use sovereign_core::ports::{DesiredRoute, LogOptions};
use sovereign_core::rbac::{self, Action, Actor, UserRole};
use std::time::Duration;

use crate::{ToolContext, ToolDef, ToolOutput};

fn check_app_access(ctx: &ToolContext, app: &App) -> Result<(), AppError> {
    rbac::check_app_access(&ctx.actor, &app.owner)
        .map_err(|error| AppError::Unauthorized(error.to_string()))
}

fn is_global_operator(ctx: &ToolContext) -> bool {
    matches!(
        &ctx.actor,
        Actor::Operator | Actor::System | Actor::User {
            role: UserRole::Owner | UserRole::Admin,
            ..
        }
    )
}

fn live_routes_match_desired(desired: &[DesiredRoute], observed: &[RouteObservation]) -> bool {
    if desired.len() != observed.len() {
        return false;
    }
    desired.iter().all(|expected| {
        let expected_upstream = format!("127.0.0.1:{}", expected.upstream_port);
        observed.iter().any(|actual| {
            actual.host == expected.host
                && actual.upstream.as_deref() == Some(expected_upstream.as_str())
                && actual.timeout_secs == expected.timeout_secs
                && actual.limit == expected.limit
        })
    })
}

async fn can_read_job(ctx: &ToolContext, job: &sovereign_core::domain::Job) -> Result<bool, AppError> {
    match job.target_scope.as_deref() {
        Some(scope) if scope.starts_with("app:") => {
            let id = uuid::Uuid::parse_str(&scope[4..])
                .map_err(|_| AppError::validation("job has malformed app scope"))?;
            let Some(app) = ctx.state.storage.get_app(AppId::from(id)).await? else {
                return Ok(false);
            };
            Ok(rbac::check_app_access(&ctx.actor, &app.owner).is_ok())
        }
        Some(_) | None => Ok(is_global_operator(ctx)),
    }
}

fn safe_failure_report(report: Option<sovereign_core::domain::FailureReport>) -> serde_json::Value {
    match report {
        Some(report) => json!({
            "step": report.step.as_str(),
            "code": report.code.as_str(),
            "class": report.class.as_str(),
            "message": report.message,
            "hint": report.hint,
            // Upstream data can contain credentials or request fragments. It is
            // deliberately not exposed on the agent-facing interface.
            "upstream": null,
            "upstream_redacted": report.upstream.is_some(),
        }),
        None => serde_json::Value::Null,
    }
}

pub static REGISTRY: std::sync::LazyLock<Vec<ToolDef>> = std::sync::LazyLock::new(|| vec![
    ToolDef {
        name: "sovereign_status",
        description: "Get sovereign engine status, app count, and fleet summary",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, _args| {
            Box::pin(async move {
                let apps = ctx.state.storage.list_apps(None).await?;
                let visible_apps = apps.iter().filter(|app| rbac::check_app_access(&ctx.actor, &app.owner).is_ok()).count();
                let jobs = match &ctx.jobs {
                    Some(jobs) => jobs.list_jobs(None, None, 100).await?,
                    None => Vec::new(),
                };
                // Never derive a tenant-visible aggregate from the global
                // queue before applying the same app boundary as job/list.
                let mut visible_jobs = Vec::new();
                for job in jobs {
                    if can_read_job(ctx, &job).await? {
                        visible_jobs.push(job);
                    }
                }
                let oldest_queued = visible_jobs.iter()
                    .filter(|job| job.state.as_str() == "queued")
                    .min_by_key(|job| job.created_at)
                    .map(|job| job.id.to_string());
                let servers_count = if rbac::check(&ctx.actor, Action::ServerList).is_ok() {
                    Some(ctx.state.storage.list_servers().await?.len())
                } else {
                    None
                };
                let readiness = ctx.engine_status.as_ref().map(|status| {
                    status.readiness(Timestamp::now(), Duration::from_secs(60))
                });

                let payload = json!({
                    "readiness": readiness.as_ref().map(|state| if state.ready { "ready" } else { "not_ready" }).unwrap_or("unknown"),
                    "readiness_reasons": readiness.map(|state| state.reasons),
                    "engine_stalled": ctx.engine_status.as_ref().map(|status| status.is_stalled()),
                    "workers": ctx.engine_status.as_ref().map(|status| status.workers()),
                    "ticks": ctx.engine_status.as_ref().map(|status| status.ticks()),
                    "storage_errors": ctx.engine_status.as_ref().map(|status| status.storage_errors()),
                    "apps_count": visible_apps,
                    "oldest_queued_job_in_recent_sample": oldest_queued,
                    "jobs_sampled_limit": 100,
                    "servers_count": servers_count,
                });
                Ok(ToolOutput::text(payload.to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_app_list",
        description: "List registered applications and their current deployment",
        input_schema: json!({
            "type": "object",
            "properties": {
                "include_previews": { "type": "boolean" }
            },
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let include_previews = args.get("include_previews").and_then(|v| v.as_bool()).unwrap_or(false);
                let apps = ctx.state.storage.list_apps(None).await?;
                let mut list = Vec::new();
                for a in apps {
                    if rbac::check_app_access(&ctx.actor, &a.owner).is_err() {
                        continue;
                    }
                    if !include_previews && a.name.contains("-pr-") {
                        continue;
                    }
                    let current = ctx.state.storage.get_current_deployment(a.id).await?;
                    let domains = ctx.state.storage.list_domains(a.id).await?;
                    list.push(json!({
                        "id": a.id.to_string(),
                        "name": a.name,
                        "env": a.env,
                        "deploy_mode": format!("{:?}", a.deploy_mode),
                        "domains": domains.iter().map(|domain| domain.hostname.as_str()).collect::<Vec<_>>(),
                        "current_deployment": current.map(|d| json!({
                            "id": d.id.to_string(),
                            "status": d.status.to_string(),
                            "image": d.image_ref,
                        })),
                    }));
                }
                Ok(ToolOutput::text(json!(list).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_app_show",
        description: "Get detailed information for a single application",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "description": "App name or UUID" }
            },
            "required": ["app"],
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let current = ctx.state.storage.get_current_deployment(app.id).await?;
                let domains = ctx.state.storage.list_domains(app.id).await?;

                let payload = json!({
                    "id": app.id.to_string(),
                    "name": app.name,
                    "env": app.env,
                    "deploy_mode": format!("{:?}", app.deploy_mode),
                    "domains": domains.iter().map(|d| &d.hostname).collect::<Vec<_>>(),
                    "current_deployment": current.map(|d| json!({
                        "id": d.id.to_string(),
                        "status": d.status.to_string(),
                        "image": d.image_ref,
                    })),
                });
                Ok(ToolOutput::text(payload.to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_deployment_list",
        description: "List recent deployments for an application",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
            },
            "required": ["app"],
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 100) as u32;
                let deps = ctx.state.storage.list_deployments(app.id, limit).await?;

                let res: Vec<_> = deps.into_iter().map(|d| json!({
                    "id": d.id.to_string(),
                    "status": d.status.to_string(),
                    "image": d.image_ref,
                    "strategy": format!("{:?}", d.strategy),
                    "started_at": d.started_at.0,
                    "finished_at": d.finished_at.map(|t| t.0),
                })).collect();

                Ok(ToolOutput::text(json!(res).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_deployment_show",
        description: "Get detailed information for a specific deployment",
        input_schema: json!({
            "type": "object",
            "properties": {
                "deployment_id": { "type": "string", "minLength": 36, "maxLength": 36 }
            },
            "required": ["deployment_id"],
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let dep_str = args["deployment_id"].as_str().ok_or_else(|| AppError::validation("missing deployment_id"))?;
                let dep_uuid = uuid::Uuid::parse_str(dep_str).map_err(|e| AppError::validation(format!("invalid deployment_id UUID: {e}")))?;
                let dep_id = sovereign_core::domain::DeploymentId::from(dep_uuid);

                let dep = match ctx.state.storage.get_deployment(dep_id).await? {
                    Some(d) => d,
                    None => return Ok(ToolOutput::error("deployment not found")),
                };

                let app = match ctx.state.storage.get_app(dep.app_id).await? {
                    Some(app) => app,
                    None => return Ok(ToolOutput::error("deployment app not found")),
                };
                check_app_access(ctx, &app)?;
                let res = json!({
                    "id": dep.id.to_string(),
                    "app_id": dep.app_id.to_string(),
                    "status": dep.status.to_string(),
                    "image": dep.image_ref,
                    "strategy": format!("{:?}", dep.strategy),
                    "started_at": dep.started_at.0,
                    "finished_at": dep.finished_at.map(|t| t.0),
                    "failure_report": safe_failure_report(dep.failure),
                });
                Ok(ToolOutput::text(res.to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_job_list",
        description: "List recent background jobs and their state",
        input_schema: json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
            },
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as i64;
                let jobs = if let Some(j) = &ctx.jobs {
                    j.list_jobs(None, None, limit).await?
                } else {
                    Vec::new()
                };
                let mut slice = Vec::new();
                for job in jobs {
                    if !can_read_job(ctx, &job).await? {
                        continue;
                    }
                    slice.push(json!({
                        "id": job.id.to_string(),
                        "kind": job.kind,
                        "state": job.state.as_str(),
                        "target_scope": job.target_scope,
                        "created_at": job.created_at.0,
                    }));
                }
                Ok(ToolOutput::text(json!(slice).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_job_show",
        description: "Get detailed information for a specific background job",
        input_schema: json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "minLength": 36, "maxLength": 36 }
            },
            "required": ["job_id"],
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let job_str = args["job_id"].as_str().ok_or_else(|| AppError::validation("missing job_id"))?;
                let uuid = uuid::Uuid::parse_str(job_str).map_err(|e| AppError::validation(format!("invalid job_id: {e}")))?;
                let job_id = JobId::from(uuid);

                let job = if let Some(j) = &ctx.jobs {
                    j.get_job(job_id).await?
                } else {
                    None
                };

                match job {
                    Some(j) => {
                        if !can_read_job(ctx, &j).await? {
                            return Ok(ToolOutput::error("job not found"));
                        }
                        Ok(ToolOutput::text(json!({
                            "id": j.id.to_string(),
                            "kind": j.kind,
                            "state": j.state.as_str(),
                            "target_scope": j.target_scope,
                            "checkpoint": { "available": j.progress().is_some(), "details": "redacted" },
                            "created_at": j.created_at.0,
                        }).to_string()))
                    }
                    None => Ok(ToolOutput::error("job not found")),
                }
            })
        },
    },
    ToolDef {
        name: "sovereign_logs_tail",
        description: "Read a tail of recent logs for an app (bounded and redacted)",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 },
                "tail": { "type": "integer", "minimum": 1, "maximum": 1000 }
            },
            "required": ["app"],
            "additionalProperties": false
        }),
        action: Action::AppLogs,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let tail = args.get("tail").and_then(|v| v.as_u64()).unwrap_or(100).clamp(1, 1000) as usize;
                let opts = LogOptions {
                    tail: (tail + 1).min(1001),
                    follow: false,
                    since: None,
                    grep: None,
                };

                let actor_str = ctx.actor.to_actor_string();
                let mut stream = sovereign_core::use_cases::logs::open_logs(&ctx.state, app.id, &actor_str, opts).await?;
                let mut lines = Vec::new();
                while let Some(item) = stream.next().await {
                    let line = item?;
                    lines.push(line.line);
                    if lines.len() >= tail + 1 {
                        break;
                    }
                }
                let truncated = lines.len() > tail;
                lines.truncate(tail);

                Ok(ToolOutput::text(json!({
                    "app": app.name,
                    "lines": lines,
                    "truncated": truncated,
                }).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_reconcile_status",
        description: "Get desired vs serving route generation per proxy",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, _args| {
            Box::pin(async move {
                let Some(route_state) = ctx.route_state.as_ref() else {
                    return Ok(ToolOutput::text(json!({
                        "state": "unavailable",
                        "reason": "durable proxy state is not attached to this transport",
                        "in_sync": null
                    }).to_string()));
                };
                let durable = route_state.load_route_state().await?;
                let Some(durable) = durable else {
                    return Ok(ToolOutput::text(json!({
                        "state": "uninitialized",
                        "desired_generation": null,
                        "serving_generation": null,
                        "live_route_count": null,
                        "in_sync": null
                    }).to_string()));
                };
                let Some(proxy) = ctx.state.proxy.as_ref() else {
                    return Ok(ToolOutput::text(json!({
                        "state": "unavailable",
                        "reason": "live proxy inspection is not attached to this transport",
                        "desired_generation": durable.generation,
                        "serving_generation": durable.applied_generation,
                        "in_sync": null
                    }).to_string()));
                };
                let snapshot = proxy.inspect().await?;
                let generation_match = durable.applied_generation == durable.generation;
                let routes_match = live_routes_match_desired(&durable.desired, &snapshot.routes);
                let in_sync = generation_match && routes_match;
                Ok(ToolOutput::text(json!({
                    "state": if in_sync { "in_sync" } else { "drift" },
                    "proxy": snapshot.engine.to_string(),
                    "desired_generation": durable.generation,
                    "serving_generation": durable.applied_generation,
                    "desired_route_count": durable.desired.len(),
                    "live_route_count": snapshot.routes.len(),
                    "generation_applied": generation_match,
                    "live_routes_match_desired": routes_match,
                    "in_sync": in_sync,
                    "verification_basis": "durable_applied_generation_and_exact_live_route_snapshot",
                }).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_backup_list",
        description: "List recorded backup sets and snapshots",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        action: Action::BackupList,
        mutating: false,
        handler: |ctx, _args| {
            Box::pin(async move {
                let backups = ctx.state.storage.list_backups(100).await?;
                let mut list = Vec::new();
                for backup in backups {
                    // Backup rows are global storage records. App-scoped
                    // callers may see only targets that resolve to an app
                    // they own; state/config/DR snapshots remain operator-only.
                    let app_name = backup.target
                        .strip_prefix("app:")
                        .or_else(|| backup.target.strip_prefix("postgres:"))
                        .or_else(|| backup.target.strip_prefix("volume:"))
                        .map(|target| target.split(':').next().unwrap_or_default());
                    let visible = if let Some(app_name) = app_name {
                        match ctx.state.storage.get_app_by_name(app_name).await? {
                            Some(app) => rbac::check_app_access(&ctx.actor, &app.owner).is_ok(),
                            None => false,
                        }
                    } else {
                        is_global_operator(ctx)
                    };
                    if visible {
                        list.push(json!({
                            "id": backup.id.to_string(),
                            "target": backup.target,
                            "state": backup.status.to_string(),
                            "size_bytes": backup.size_bytes,
                        }));
                    }
                }
                Ok(ToolOutput::text(json!(list).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_preview_list",
        description: "List active preview environments",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 }
            },
            "required": ["app"],
            "additionalProperties": false
        }),
        action: Action::AppList,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args.get("app").and_then(|v| v.as_str())
                    .ok_or_else(|| AppError::validation("app is required to list preview environments"))?;
                let app = if let Ok(u) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(u)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(app) => app,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;
                let previews = ctx.state.storage.list_previews(app.id).await?;

                let list: Vec<_> = previews.into_iter().map(|p| json!({
                    "id": p.id.to_string(),
                    "base_app_id": p.base_app_id.to_string(),
                    "pr_number": p.pr_number,
                    "url": p.url,
                    "status": p.status.as_str(),
                })).collect();

                Ok(ToolOutput::text(json!(list).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_secret_list",
        description: "List secret keys for an application (keys only, never plaintext values)",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 }
            },
            "required": ["app"],
            "additionalProperties": false
        }),
        action: Action::SecretRead,
        mutating: false,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let secrets = ctx.state.storage.list_secrets(app.id).await?;
                let keys: Vec<_> = secrets.into_iter().map(|s| s.key).collect();
                Ok(ToolOutput::text(json!({ "keys": keys }).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_server_list",
        description: "List servers in the fleet and their role and status",
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        action: Action::ServerList,
        mutating: false,
        handler: |ctx, _args| {
            Box::pin(async move {
                let servers = ctx.state.storage.list_servers().await?;
                let list: Vec<_> = servers.into_iter().map(|s| json!({
                    "hostname": s.hostname,
                    "role": format!("{:?}", s.role),
                    "status": format!("{:?}", s.status),
                    "joined_at": s.joined_at.0,
                })).collect();
                Ok(ToolOutput::text(json!(list).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_deploy",
        description: "Submit a new deployment job for an application",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 },
                "image_ref": { "type": "string", "minLength": 1, "maxLength": 2048 },
                "commit": { "type": "string", "minLength": 1, "maxLength": 256 },
                "confirm": { "type": "boolean" },
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "required": ["app", "confirm"],
            "additionalProperties": false
        }),
        action: Action::AppDeploy,
        mutating: true,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let idempotency_key = crate::mutation_idempotency_key(ctx, "sovereign_deploy", &args);

                let jobs = ctx.jobs.as_ref().ok_or_else(|| AppError::internal("jobs port not available"))?;
                let new_job = sovereign_core::domain::NewJob::new("deploy", ctx.actor.to_actor_string())
                    .scoped(format!("app:{}", app.id))
                    .params(json!({
                        "app_id": app.id.to_string(),
                        "image_ref": args.get("image_ref"),
                        "commit": args.get("commit"),
                    }))
                    .idempotent(idempotency_key);

                match jobs.submit_job(new_job).await {
                    Ok(job) => {
                        Ok(ToolOutput::text(json!({
                            "job_id": job.id.to_string(),
                            "status": "queued",
                            "app": app.name,
                        }).to_string()))
                    }
                    Err(e) => Err(e),
                }
            })
        },
    },
    ToolDef {
        name: "sovereign_rollback",
        description: "Submit a rollback job for an application",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 },
                "to": { "type": "string", "minLength": 1, "maxLength": 128 },
                "confirm": { "type": "boolean" },
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "required": ["app", "confirm"],
            "additionalProperties": false
        }),
        action: Action::AppRollback,
        mutating: true,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let idempotency_key = crate::mutation_idempotency_key(ctx, "sovereign_rollback", &args);

                let jobs = ctx.jobs.as_ref().ok_or_else(|| AppError::internal("jobs port not available"))?;
                let new_job = sovereign_core::domain::NewJob::new("rollback", ctx.actor.to_actor_string())
                    .scoped(format!("app:{}", app.id))
                    .params(json!({
                        "app_id": app.id.to_string(),
                        "to": args.get("to"),
                    }))
                    .idempotent(idempotency_key);

                match jobs.submit_job(new_job).await {
                    Ok(job) => Ok(ToolOutput::text(json!({
                        "job_id": job.id.to_string(),
                        "status": "queued",
                        "app": app.name,
                    }).to_string())),
                    Err(e) => Err(e),
                }
            })
        },
    },
    ToolDef {
        name: "sovereign_job_cancel",
        description: "Request cancellation of a running background job at the next checkpoint",
        input_schema: json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "minLength": 36, "maxLength": 36 },
                "confirm": { "type": "boolean" }
            },
            "required": ["job_id", "confirm"],
            "additionalProperties": false
        }),
        action: Action::AppDeploy,
        mutating: true,
        handler: |ctx, args| {
            Box::pin(async move {
                let job_str = args["job_id"].as_str().ok_or_else(|| AppError::validation("missing job_id"))?;
                let uuid = uuid::Uuid::parse_str(job_str).map_err(|e| AppError::validation(format!("invalid job_id: {e}")))?;
                let job_id = JobId::from(uuid);

                let jobs = ctx.jobs.as_ref().ok_or_else(|| AppError::internal("jobs port not available"))?;
                let job = match jobs.get_job(job_id).await? {
                    Some(job) => job,
                    None => return Ok(ToolOutput::error("job not found")),
                };
                if !can_read_job(ctx, &job).await? {
                    return Ok(ToolOutput::error(json!({"code":"forbidden","message":"job is outside the caller's app scope"}).to_string()));
                }
                match jobs.request_cancel(job_id, &ctx.actor.to_actor_string()).await {
                    Ok(state) => Ok(ToolOutput::text(json!({
                        "job_id": job_str,
                        "state": state.as_str(),
                        "cancel_requested": state != JobState::Cancelled,
                        "cancelled": state == JobState::Cancelled,
                    }).to_string())),
                    Err(e) => Err(e),
                }
            })
        },
    },
    ToolDef {
        name: "sovereign_preview_create",
        description: "Submit a job to create an ephemeral preview environment",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 },
                "pr_number": { "type": "integer", "minimum": 1, "maximum": 1000000 },
                "confirm": { "type": "boolean" },
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "required": ["app", "pr_number", "confirm"],
            "additionalProperties": false
        }),
        action: Action::PreviewCreate,
        mutating: true,
        handler: |ctx, args| {
            Box::pin(async move {
                let app_str = args["app"].as_str().ok_or_else(|| AppError::validation("missing app"))?;
                let app = if let Ok(uuid) = uuid::Uuid::parse_str(app_str) {
                    ctx.state.storage.get_app(AppId::from(uuid)).await?
                } else {
                    ctx.state.storage.get_app_by_name(app_str).await?
                };
                let app = match app {
                    Some(a) => a,
                    None => return Ok(ToolOutput::error("app not found")),
                };
                check_app_access(ctx, &app)?;

                let pr_num = args["pr_number"].as_u64().ok_or_else(|| AppError::validation("pr_number must be an integer"))?;
                let jobs = ctx.jobs.as_ref().ok_or_else(|| AppError::internal("jobs port not available"))?;
                let new_job = sovereign_core::domain::NewJob::new("preview.up", ctx.actor.to_actor_string())
                    .scoped(format!("app:{}", app.id))
                    .params(json!({
                        "parent_app_id": app.id.to_string(),
                        "pr_number": pr_num,
                    }))
                    .idempotent(crate::mutation_idempotency_key(ctx, "sovereign_preview_create", &args));
                let job = jobs.submit_job(new_job).await?;
                Ok(ToolOutput::text(json!({ "job_id": job.id.to_string(), "status": "queued" }).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_preview_destroy",
        description: "Submit a job to tear down an ephemeral preview environment",
        input_schema: json!({
            "type": "object",
            "properties": {
                "preview_id": { "type": "string", "minLength": 36, "maxLength": 36 },
                "confirm": { "type": "boolean" },
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "required": ["preview_id", "confirm"],
            "additionalProperties": false
        }),
        action: Action::PreviewDestroy,
        mutating: true,
        handler: |ctx, args| {
            Box::pin(async move {
                let prev_str = args["preview_id"].as_str().ok_or_else(|| AppError::validation("missing preview_id"))?;
                let uuid = uuid::Uuid::parse_str(prev_str).map_err(|e| AppError::validation(format!("invalid preview_id: {e}")))?;
                let preview_id = PreviewId::from(uuid);

                let preview = match ctx.state.storage.get_preview(preview_id).await? {
                    Some(p) => p,
                    None => return Ok(ToolOutput::error("preview environment not found")),
                };
                let parent_app = match ctx.state.storage.get_app(preview.base_app_id).await? {
                    Some(app) => app,
                    None => return Ok(ToolOutput::error("preview parent app not found")),
                };
                check_app_access(ctx, &parent_app)?;

                let jobs = ctx.jobs.as_ref().ok_or_else(|| AppError::internal("jobs port not available"))?;
                let new_job = sovereign_core::domain::NewJob::new("preview.down", ctx.actor.to_actor_string())
                    .scoped(format!("app:{}", preview.base_app_id))
                    .params(json!({
                        "preview_id": preview.id.to_string(),
                    }))
                    .idempotent(crate::mutation_idempotency_key(ctx, "sovereign_preview_destroy", &args));
                let job = jobs.submit_job(new_job).await?;
                Ok(ToolOutput::text(json!({ "job_id": job.id.to_string(), "status": "queued" }).to_string()))
            })
        },
    },
    ToolDef {
        name: "sovereign_backup_create",
        description: "Submit a job to create a backup snapshot",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app": { "type": "string", "minLength": 1, "maxLength": 255 },
                "confirm": { "type": "boolean" },
                "idempotency_key": { "type": "string", "minLength": 1, "maxLength": 128 }
            },
            "required": ["confirm"],
            "additionalProperties": false
        }),
        action: Action::BackupCreate,
        mutating: true,
        handler: |ctx, args| {
            Box::pin(async move {
                if let Some(app_str) = args.get("app").and_then(|v| v.as_str()) {
                    let app = if let Ok(u) = uuid::Uuid::parse_str(app_str) {
                        ctx.state.storage.get_app(AppId::from(u)).await?
                    } else {
                        ctx.state.storage.get_app_by_name(app_str).await?
                    };
                    let app = match app {
                        Some(app) => app,
                        None => return Ok(ToolOutput::error("app not found")),
                    };
                    check_app_access(ctx, &app)?;
                } else if !is_global_operator(ctx) {
                    return Ok(ToolOutput::error(json!({"code":"forbidden","message":"global backups require Owner or Admin"}).to_string()));
                }
                // There is no registered `backup.create` JobHandler in the
                // daemon orchestrator. Creating a queue row here would leave
                // a permanently unclaimable job and falsely report success.
                Ok(ToolOutput::error(json!({
                    "code": "unsupported",
                    "message": "backup.create has no registered durable worker; use the supported backup command until the job handler is implemented"
                }).to_string()))
            })
        },
    },
]);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_names_are_stable() {
        let names: Vec<_> = REGISTRY.iter().map(|t| t.name).collect();
        assert!(names.contains(&"sovereign_status"));
        assert!(names.contains(&"sovereign_app_list"));
        assert!(names.contains(&"sovereign_deploy"));
        assert!(names.contains(&"sovereign_rollback"));
    }

    #[test]
    fn excluded_tools_are_absent() {
        let names: Vec<_> = REGISTRY.iter().map(|t| t.name).collect();
        assert!(!names.contains(&"sovereign_exec"));
        assert!(!names.contains(&"secret_set"));
        assert!(!names.contains(&"service_restart"));
        assert!(!names.contains(&"server_remove"));
        assert!(!names.contains(&"update_apply"));
    }

    #[test]
    fn reconcile_status_compares_exact_live_routes_not_only_database_generation() {
        let desired = vec![DesiredRoute::new("api.example.test", 8080).with_policy(
            Some(30),
            Some(sovereign_core::ports::RateLimit { rps: 100, burst: 20 }),
        )];
        let matching = vec![RouteObservation {
            host: "api.example.test".to_string(),
            upstream: Some("127.0.0.1:8080".to_string()),
            timeout_secs: Some(30),
            limit: Some(sovereign_core::ports::RateLimit { rps: 100, burst: 20 }),
        }];
        assert!(live_routes_match_desired(&desired, &matching));

        let wrong_upstream = vec![RouteObservation {
            upstream: Some("127.0.0.1:8081".to_string()),
            ..matching[0].clone()
        }];
        assert!(!live_routes_match_desired(&desired, &wrong_upstream));
        assert!(!live_routes_match_desired(&desired, &[]));
    }
}
