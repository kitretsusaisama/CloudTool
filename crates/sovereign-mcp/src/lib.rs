// sovereign-mcp: Model Context Protocol (MCP) server for Sovereign.

pub mod stdio;
pub mod tools;

/// The newest handshake-era protocol revision implemented by this crate.
/// Streamable HTTP starts with 2025-03-26; 2024-11-05 is the older HTTP+SSE
/// transport and must not be advertised as Streamable HTTP.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

use std::sync::Arc;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sovereign_core::error::AppError;
use sovereign_core::ports::JobPort;
use sovereign_core::rbac::{self, Action, Actor};
use sovereign_core::state::AppState;
use sovereign_core::ports::ProxyStatePort;
use sovereign_core::use_cases::orchestrator::EngineStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Stdio,
    Http,
    InProcess,
}

#[derive(Clone)]
pub struct ToolContext {
    pub state: AppState,
    pub jobs: Option<Arc<dyn JobPort>>,
    pub actor: Actor,
    pub mutations_allowed: bool,
    pub transport: Transport,
    /// JSON-RPC request id, used as the default idempotency key for mutations.
    pub call_id: Option<String>,
    /// Live engine health handle; absent in CLI/test contexts without a daemon loop.
    pub engine_status: Option<Arc<EngineStatus>>,
    /// Durable proxy generation state, supplied only by the daemon.
    pub route_state: Option<Arc<dyn ProxyStatePort>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<ToolContent>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolContent {
    #[serde(rename = "type")]
    pub content_type: String,
    pub text: String,
}

impl ToolOutput {
    pub fn text(t: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent {
                content_type: "text".to_string(),
                text: t.into(),
            }],
            is_error: false,
        }
    }

    pub fn error(t: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent {
                content_type: "text".to_string(),
                text: t.into(),
            }],
            is_error: true,
        }
    }
}

pub type ToolHandler =
    fn(&ToolContext, serde_json::Value) -> BoxFuture<'_, Result<ToolOutput, AppError>>;

pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: serde_json::Value,
    pub action: Action,
    pub mutating: bool,
    pub handler: ToolHandler,
}

pub fn registry() -> &'static [ToolDef] {
    &tools::REGISTRY
}

/// Build a stable, actor- and tool-bound idempotency key. Caller-provided
/// keys are preferred; otherwise the JSON-RPC request id is used. A fresh
/// UUID is only a fallback for direct in-process callers that have no request
/// id, never a shared constant across mutations.
pub fn mutation_idempotency_key(
    ctx: &ToolContext,
    tool: &str,
    args: &serde_json::Value,
) -> String {
    let caller_key = args
        .get("idempotency_key")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| ctx.call_id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let target = ["app", "preview_id", "job_id"]
        .iter()
        .find_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
        .unwrap_or("global");
    // Keep the durable key bounded and scoped to the exact target. The raw
    // caller key and resource name are never written into the idempotency
    // index, and reusing one key for a different app cannot collide.
    let material = format!("{}:{tool}:{target}:{caller_key}", ctx.actor.id_str());
    let digest = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, material.as_bytes());
    format!("mcp:{digest}")
}

/// Validate the arguments against the deliberately bounded JSON-Schema
/// subset used by this registry. The registry currently uses object schemas,
/// primitive properties, required fields, and `additionalProperties:false`.
/// Reject unsupported schema constructs rather than silently treating them
/// as valid.
pub fn validate_tool_arguments(
    name: &str,
    args: &serde_json::Value,
) -> Result<(), String> {
    let def = registry()
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| format!("unknown_tool: {name}"))?;
    validate_schema_value(&def.input_schema, args, "$", 0)
}

fn validate_schema_value(
    schema: &serde_json::Value,
    value: &serde_json::Value,
    path: &str,
    depth: usize,
) -> Result<(), String> {
    if depth > 16 {
        return Err(format!("{path}: schema nesting limit exceeded"));
    }
    let kind = schema
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{path}: registry schema has no supported type"))?;
    let valid_type = match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        other => return Err(format!("{path}: unsupported schema type `{other}`")),
    };
    if !valid_type {
        return Err(format!("{path}: expected {kind}"));
    }

    if let Some(enum_values) = schema.get("enum").and_then(serde_json::Value::as_array) {
        if !enum_values.iter().any(|candidate| candidate == value) {
            return Err(format!("{path}: value is not one of the allowed enum values"));
        }
    }

    if let Some(array) = value.as_array() {
        if let Some(item_schema) = schema.get("items") {
            for (index, item) in array.iter().enumerate() {
                validate_schema_value(item_schema, item, &format!("{path}[{index}]"), depth + 1)?;
            }
        }
        if let Some(max_items) = schema.get("maxItems").and_then(serde_json::Value::as_u64) {
            if array.len() as u64 > max_items {
                return Err(format!("{path}: array exceeds maxItems {max_items}"));
            }
        }
        if let Some(min_items) = schema.get("minItems").and_then(serde_json::Value::as_u64) {
            if (array.len() as u64) < min_items {
                return Err(format!("{path}: array is shorter than minItems {min_items}"));
            }
        }
    }

    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(serde_json::Value::as_array) {
            for field in required {
                let field = field.as_str().ok_or_else(|| format!("{path}: invalid required-field schema"))?;
                if !object.contains_key(field) {
                    return Err(format!("{path}.{field}: required property is missing"));
                }
            }
        }
        let properties = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| format!("{path}: object schema must define properties"))?;
        let reject_unknown = schema
            .get("additionalProperties")
            .and_then(serde_json::Value::as_bool)
            .is_some_and(|allow| !allow);
        for (key, child) in object {
            let child_path = format!("{path}.{key}");
            match properties.get(key) {
                Some(child_schema) => validate_schema_value(child_schema, child, &child_path, depth + 1)?,
                None if reject_unknown => return Err(format!("{child_path}: unknown property")),
                None => {}
            }
        }
    }

    if let Some(text) = value.as_str() {
        if let Some(min) = schema.get("minLength").and_then(serde_json::Value::as_u64) {
            if text.chars().count() < min as usize {
                return Err(format!("{path}: string is shorter than minLength {min}"));
            }
        }
        if let Some(max) = schema.get("maxLength").and_then(serde_json::Value::as_u64) {
            if text.chars().count() > max as usize {
                return Err(format!("{path}: string exceeds maxLength {max}"));
            }
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(serde_json::Value::as_f64) {
            if number < min { return Err(format!("{path}: number is below minimum {min}")); }
        }
        if let Some(max) = schema.get("maximum").and_then(serde_json::Value::as_f64) {
            if number > max { return Err(format!("{path}: number exceeds maximum {max}")); }
        }
    }
    Ok(())
}

fn safe_tool_error(error: AppError) -> ToolOutput {
    let code = error.code();
    let retryable = error.retryable();
    let status = error.http_status();
    let message = match &error {
        AppError::NotFound(_) => "resource not found".to_string(),
        AppError::Conflict(_, _) | AppError::ConflictMessage { .. } => "resource conflict".to_string(),
        AppError::DeploymentInProgress(app) => format!("{app} already has a deployment in progress"),
        AppError::InvalidTransition(_, from, to) => format!("invalid state transition: {from} -> {to}"),
        AppError::Validation(_) => error.to_string(),
        AppError::Upstream(_) => "an upstream dependency failed".to_string(),
        AppError::Unauthorized(_) => "forbidden".to_string(),
        AppError::Unauthenticated(_) => "authentication required".to_string(),
        AppError::Audit(_) => "the audit policy rejected the operation".to_string(),
        AppError::Unsupported(message) => message.clone(),
        AppError::Coded { message, .. } => message.clone(),
        AppError::Overloaded { retry_after_secs, .. } => format!("service overloaded; retry after {retry_after_secs}s"),
        AppError::RateLimited { retry_after_secs } => format!("rate limited; retry after {retry_after_secs}s"),
        AppError::SchemaTooNew { .. } => "database schema is newer than this binary supports".to_string(),
        AppError::Storage(_) | AppError::Internal(_) => "internal operation failed".to_string(),
    };
    ToolOutput::error(serde_json::json!({
        "code": code,
        "message": message,
        "retryable": retryable,
        "http_status": status,
    }).to_string())
}

pub async fn dispatch_tool(
    ctx: &ToolContext,
    name: &str,
    args: serde_json::Value,
) -> Result<ToolOutput, AppError> {
    let def = match registry().iter().find(|t| t.name == name) {
        Some(d) => d,
        None => {
            return Ok(ToolOutput::error(
                serde_json::json!({
                    "code": "unknown_tool",
                    "message": format!("unknown tool: {name}"),
                })
                .to_string(),
            ));
        }
    };

    if let Err(message) = validate_schema_value(&def.input_schema, &args, "$", 0) {
        return Ok(ToolOutput::error(
            serde_json::json!({
                "code": "invalid_arguments",
                "message": message,
            })
            .to_string(),
        ));
    }

    // 1. Tool-level RBAC, before the handler can read or mutate data.
    if let Err(e) = rbac::check(&ctx.actor, def.action) {
        return Ok(ToolOutput::error(
            serde_json::json!({
                "code": "forbidden",
                "message": format!("forbidden: {e}"),
            })
            .to_string(),
        ));
    }

    // 2. Independent mutation kill switch.
    if def.mutating && !ctx.mutations_allowed {
        return Ok(ToolOutput::text(
            serde_json::json!({
                "code": "mcp_mutations_disabled",
                "message": "mutations are disabled on this MCP server",
                "tool": name,
                "plan": args,
            })
            .to_string(),
        ));
    }

    // 3. Explicit human confirmation is mandatory for every mutation.
    if def.mutating && args.get("confirm").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(ToolOutput::error(
            serde_json::json!({
                "code": "confirmation_required",
                "message": format!("tool {name} is mutating and requires confirm: true"),
            })
            .to_string(),
        ));
    }

    match (def.handler)(ctx, args).await {
        Ok(output) => Ok(output),
        Err(error) => Ok(safe_tool_error(error)),
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn every_registry_schema_is_closed_and_object_shaped() {
        for tool in registry() {
            assert_eq!(tool.input_schema.get("type").and_then(|v| v.as_str()), Some("object"), "{}", tool.name);
            assert_eq!(tool.input_schema.get("additionalProperties").and_then(|v| v.as_bool()), Some(false), "{}", tool.name);
        }
    }

    #[test]
    fn schema_validation_rejects_missing_and_unknown_properties() {
        assert!(validate_tool_arguments("sovereign_app_show", &serde_json::json!({})).unwrap_err().contains("$.app"));
        assert!(validate_tool_arguments("sovereign_status", &serde_json::json!({"typo": true})).unwrap_err().contains("unknown property"));
        assert!(validate_tool_arguments("sovereign_app_list", &serde_json::json!({"include_previews": "yes"})).unwrap_err().contains("expected boolean"));
    }

    #[test]
    fn unknown_tool_has_stable_code() {
        assert!(validate_tool_arguments("sovereign_unknown", &serde_json::json!({})).unwrap_err().starts_with("unknown_tool:"));
    }

    #[test]
    fn internal_and_storage_errors_do_not_leak_details_to_tool_clients() {
        for error in [
            AppError::Internal("private database password=secret-value".to_string()),
            AppError::Storage("sqlite path /srv/private/data.db failed".to_string()),
        ] {
            let output = safe_tool_error(error);
            assert!(output.is_error);
            let payload: serde_json::Value = serde_json::from_str(&output.content[0].text).unwrap();
            assert_eq!(payload["message"], "internal operation failed");
            assert!(!output.content[0].text.contains("secret-value"));
            assert!(!output.content[0].text.contains("/srv/private"));
        }
    }
}
