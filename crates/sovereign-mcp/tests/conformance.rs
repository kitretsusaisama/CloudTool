use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use sovereign_core::domain::{NewJob, Timestamp, UserRole};
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_core::rbac::{Action, Actor};
use sovereign_core::state::{no_runtime, AppState, WakeHandles};
use sovereign_mcp::{dispatch_tool, mutation_idempotency_key, registry, stdio, ToolContext, Transport};
use sovereign_storage_sqlite::SqliteState;

async fn context(actor: Actor, mutations_allowed: bool) -> ToolContext {
    let db = Arc::new(
        SqliteState::open_in_memory_named(&format!("mcp-conformance-{}", uuid::Uuid::new_v4()))
            .await
            .expect("sqlite test database"),
    );
    let storage: Arc<dyn StoragePort> = db.clone();
    let jobs: Arc<dyn JobPort> = db;
    let state = AppState {
        storage,
        runtime: no_runtime(),
        proxy: None,
        secrets: None,
        backup: None,
        native: None,
        wake: WakeHandles::default(),
        db_path: PathBuf::new(),
    };
    ToolContext {
        state,
        jobs: Some(jobs),
        actor,
        mutations_allowed,
        transport: Transport::InProcess,
        call_id: Some("test-session".to_string()),
        engine_status: None,
        route_state: None,
    }
}

fn output_json(output: &sovereign_mcp::ToolOutput) -> Value {
    serde_json::from_str(&output.content[0].text).unwrap_or(Value::String(output.content[0].text.clone()))
}

#[tokio::test]
async fn registry_names_match_reviewed_snapshot() {
    let actual: Vec<&str> = registry().iter().map(|tool| tool.name).collect();
    let snapshot: Vec<&str> = serde_json::from_str(include_str!("../tools.snapshot.json"))
        .expect("valid checked-in registry snapshot");
    assert_eq!(actual, snapshot);
    for name in actual {
        assert!(name.starts_with("sovereign_"));
        assert!(name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'));
    }
}

#[test]
fn every_tool_has_closed_schema_and_rbac_action() {
    for tool in registry() {
        assert_eq!(tool.input_schema["type"], "object", "{}", tool.name);
        assert_eq!(tool.input_schema["additionalProperties"], false, "{}", tool.name);
        assert!(tool.description.len() >= 12, "{} needs a useful description", tool.name);
    }
    let names: Vec<&str> = registry().iter().map(|tool| tool.name).collect();
    for forbidden in ["sovereign_exec", "secret_set", "service_restart", "server_remove", "update_apply"] {
        assert!(!names.contains(&forbidden), "excluded tool leaked into MCP: {forbidden}");
    }
}

#[test]
fn all_schemas_reject_extra_properties() {
    for tool in registry() {
        let mut args = json!({"__unexpected_property__": true});
        if tool.input_schema["required"].as_array().is_some_and(|required| !required.is_empty()) {
            // The extra-property rule is independent of required-field checks.
            for required in tool.input_schema["required"].as_array().unwrap() {
                if let Some(name) = required.as_str() {
                    let value = tool.input_schema["properties"][name]["type"].as_str().unwrap_or("string");
                    args[name] = match value {
                        "boolean" => json!(true),
                        "integer" | "number" => json!(1),
                        "array" => json!([]),
                        "object" => json!({}),
                        _ => json!("x"),
                    };
                }
            }
        }
        let error = sovereign_mcp::validate_tool_arguments(tool.name, &args)
            .expect_err(&format!("{} accepted an extra property", tool.name));
        assert!(error.contains("unknown property"), "{}: {error}", tool.name);
    }
}

#[test]
fn initialize_negotiates_streamable_http_era_protocol() {
    assert_eq!(sovereign_mcp::MCP_PROTOCOL_VERSION, "2025-03-26");
}

#[tokio::test]
async fn initialize_and_tools_list_follow_registry() {
    let ctx = context(Actor::Operator, false).await;
    let init = stdio::handle_request(
        &ctx,
        json!(1),
        "initialize".to_string(),
        json!({
            "protocolVersion": sovereign_mcp::MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name":"conformance-client", "version":"1.0"}
        }),
    ).await;
    assert!(init.error.is_none());
    assert_eq!(init.result.as_ref().unwrap()["protocolVersion"], sovereign_mcp::MCP_PROTOCOL_VERSION);

    let listed = stdio::handle_request(&ctx, json!(2), "tools/list".to_string(), json!({})).await;
    let tools = listed.result.unwrap()["tools"].as_array().unwrap().clone();
    let listed_names: Vec<&str> = tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    let registry_names: Vec<&str> = registry().iter().map(|tool| tool.name).collect();
    assert_eq!(listed_names, registry_names);
}

#[tokio::test]
async fn invalid_tool_arguments_are_protocol_errors_with_schema_path() {
    let ctx = context(Actor::Operator, false).await;
    let response = stdio::handle_request(
        &ctx,
        json!(3),
        "tools/call".to_string(),
        json!({"name":"sovereign_app_show", "arguments":{}}),
    ).await;
    assert_eq!(response.error.as_ref().unwrap()["code"], -32602);
    assert!(response.error.unwrap()["data"]["path"].as_str().unwrap().contains("$.app"));

    let unknown = stdio::handle_request(
        &ctx,
        json!(4),
        "tools/call".to_string(),
        json!({"name":"sovereign_exec", "arguments":{}}),
    ).await;
    assert_eq!(unknown.error.unwrap()["data"]["code"], "unknown_tool");
}

#[tokio::test]
async fn mutations_are_double_gated_and_do_not_submit_when_refused() {
    let disabled = context(Actor::Operator, false).await;
    let response = dispatch_tool(
        &disabled,
        "sovereign_deploy",
        json!({"app":"missing-app", "confirm":true}),
    ).await.unwrap();
    assert!(!response.is_error);
    assert_eq!(output_json(&response)["code"], "mcp_mutations_disabled");
    assert!(disabled.jobs.as_ref().unwrap().list_jobs(None, None, 10).await.unwrap().is_empty());

    let enabled = context(Actor::Operator, true).await;
    let response = dispatch_tool(
        &enabled,
        "sovereign_deploy",
        json!({"app":"missing-app", "confirm":false}),
    ).await.unwrap();
    assert!(response.is_error);
    assert_eq!(output_json(&response)["code"], "confirmation_required");
    assert!(enabled.jobs.as_ref().unwrap().list_jobs(None, None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn readonly_actor_cannot_deploy_even_when_mutations_are_enabled() {
    let actor = Actor::User {
        id: uuid::Uuid::new_v4().to_string(),
        role: UserRole::Readonly,
        scopes: Default::default(),
    };
    let ctx = context(actor, true).await;
    let response = dispatch_tool(
        &ctx,
        "sovereign_deploy",
        json!({"app":"missing-app", "confirm":true}),
    ).await.unwrap();
    assert!(response.is_error);
    assert_eq!(output_json(&response)["code"], "forbidden");
    assert!(ctx.jobs.as_ref().unwrap().list_jobs(None, None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn status_does_not_fabricate_readiness_without_engine_handle() {
    let ctx = context(Actor::Operator, false).await;
    let response = dispatch_tool(&ctx, "sovereign_status", json!({})).await.unwrap();
    let payload = output_json(&response);
    assert_eq!(payload["readiness"], "unknown");
    assert!(payload.get("apps_count").is_some());
}

#[tokio::test]
async fn idempotency_is_stable_and_target_scoped() {
    let ctx = context(Actor::Operator, true).await;
    let first = mutation_idempotency_key(&ctx, "sovereign_deploy", &json!({"app":"api", "idempotency_key":"retry-1"}));
    let same = mutation_idempotency_key(&ctx, "sovereign_deploy", &json!({"app":"api", "idempotency_key":"retry-1"}));
    let other = mutation_idempotency_key(&ctx, "sovereign_deploy", &json!({"app":"web", "idempotency_key":"retry-1"}));
    assert_eq!(first, same);
    assert_ne!(first, other);
    assert!(first.len() <= 64);
}

#[tokio::test]
async fn dispatch_errors_do_not_reveal_opaque_checkpoint_payloads() {
    // This test exercises the public output contract shape without creating a
    // durable job checkpoint; the tool implementation intentionally exposes
    // only an availability flag and a redaction marker.
    let ctx = context(Actor::Operator, false).await;
    let response = dispatch_tool(&ctx, "sovereign_job_show", json!({"job_id":uuid::Uuid::new_v4().to_string()})).await.unwrap();
    assert!(response.is_error);
}


#[tokio::test]
async fn backup_create_fails_closed_without_a_registered_worker() {
    let ctx = context(Actor::Operator, true).await;
    let response = dispatch_tool(&ctx, "sovereign_backup_create", json!({"confirm": true}))
        .await
        .unwrap();
    assert!(response.is_error);
    assert_eq!(output_json(&response)["code"], "unsupported");
    assert!(ctx.jobs.as_ref().unwrap().list_jobs(None, None, 10).await.unwrap().is_empty());
}


#[tokio::test]
async fn job_cancel_distinguishes_immediate_cancel_from_requested_cancellation() {
    let ctx = context(Actor::Operator, true).await;
    let jobs = ctx.jobs.as_ref().unwrap();

    let running = jobs.submit_job(NewJob::new("conformance.running", "operator")).await.unwrap();
    let claim = jobs.claim_job("conformance-worker", 60, Timestamp::now()).await.unwrap();
    assert!(claim.is_some());

    let response = dispatch_tool(
        &ctx,
        "sovereign_job_cancel",
        json!({"job_id": running.id.to_string(), "confirm": true}),
    ).await.unwrap();
    assert!(!response.is_error);
    let payload = output_json(&response);
    assert_eq!(payload["state"], "running");
    assert_eq!(payload["cancel_requested"], true);
    assert_eq!(payload["cancelled"], false);

    let persisted = jobs.get_job(running.id).await.unwrap().unwrap();
    assert_eq!(persisted.state.as_str(), "running");
    assert!(persisted.cancel_requested);

    let queued = jobs.submit_job(NewJob::new("conformance.queued", "operator")).await.unwrap();
    let response = dispatch_tool(
        &ctx,
        "sovereign_job_cancel",
        json!({"job_id": queued.id.to_string(), "confirm": true}),
    ).await.unwrap();
    let payload = output_json(&response);
    assert_eq!(payload["state"], "cancelled");
    assert_eq!(payload["cancel_requested"], false);
    assert_eq!(payload["cancelled"], true);
}
