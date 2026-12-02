// MCP stdio transport: line-delimited JSON-RPC 2.0 over stdin/stdout.

use std::io::{BufRead, Write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{dispatch_tool, registry, ToolContext};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

pub async fn run_stdio(ctx: ToolContext) -> Result<(), anyhow::Error> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    let lines = stdin.lock().lines();

    for line_res in lines {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {e}")
                    }
                });
                writeln!(stdout, "{}", serde_json::to_string(&err_resp)?)?;
                stdout.flush()?;
                continue;
            }
        };

        if req.jsonrpc != "2.0" {
            let invalid = json!({
                "jsonrpc": "2.0",
                "id": req.id.unwrap_or(Value::Null),
                "error": { "code": -32600, "message": "Invalid Request: jsonrpc must be 2.0" }
            });
            writeln!(stdout, "{}", serde_json::to_string(&invalid)?)?;
            stdout.flush()?;
            continue;
        }

        // Only protocol notifications are intentionally response-free. A
        // request method without an id is malformed and must not disappear.
        let id = match req.id {
            Some(id) => id,
            None if req.method.starts_with("notifications/") || req.method.starts_with("$/") => {
                tracing::debug!(method = %req.method, "received notification");
                continue;
            }
            None => {
                let invalid = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32600, "message": "Invalid Request: request id is required" }
                });
                writeln!(stdout, "{}", serde_json::to_string(&invalid)?)?;
                stdout.flush()?;
                continue;
            }
        };

        let response = handle_request(&ctx, id, req.method, req.params.unwrap_or(json!({}))).await;
        writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
        stdout.flush()?;
    }

    Ok(())
}

pub async fn handle_request(
    ctx: &ToolContext,
    id: Value,
    method: String,
    params: Value,
) -> JsonRpcResponse {
    match method.as_str() {
        "ping" => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(json!({})),
            error: None,
        },
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let client_info_ok = params.get("clientInfo").is_some_and(Value::is_object);
            let capabilities_ok = params.get("capabilities").is_some_and(Value::is_object);
            if requested != Some(crate::MCP_PROTOCOL_VERSION) || !client_info_ok || !capabilities_ok {
                return JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: None,
                    error: Some(json!({
                        "code": -32602,
                        "message": "Invalid initialize parameters",
                        "data": {
                            "supportedProtocolVersion": crate::MCP_PROTOCOL_VERSION,
                            "required": ["protocolVersion", "capabilities", "clientInfo"]
                        }
                    })),
                };
            }
            let res = json!({
                "protocolVersion": crate::MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "sovereign",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(res),
                error: None,
            }
        }
        "tools/list" => {
            let tools: Vec<_> = registry()
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema
                    })
                })
                .collect();

            JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(json!({ "tools": tools })),
                error: None,
            }
        }
        "tools/call" => {
            let name = match params.get("name").and_then(|v| v.as_str()) {
                Some(n) => n,
                None => {
                    return JsonRpcResponse {
                        jsonrpc: "2.0".to_string(),
                        id,
                        result: None,
                        error: Some(json!({
                            "code": -32602,
                            "message": "Missing 'name' parameter in tools/call"
                        })),
                    };
                }
            };

            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match crate::validate_tool_arguments(name, &args) {
                Err(message) if message.starts_with("unknown_tool:") => {
                    return JsonRpcResponse {
                        jsonrpc: "2.0".to_string(),
                        id,
                        result: None,
                        error: Some(json!({
                            "code": -32602,
                            "message": "Unknown tool",
                            "data": { "code": "unknown_tool", "detail": message }
                        })),
                    };
                }
                Err(message) => {
                    return JsonRpcResponse {
                        jsonrpc: "2.0".to_string(),
                        id,
                        result: None,
                        error: Some(json!({
                            "code": -32602,
                            "message": "Invalid tool arguments",
                            "data": { "code": "invalid_arguments", "path": message }
                        })),
                    };
                }
                Ok(()) => {}
            }

            let invocation_ctx = crate::ToolContext {
                state: ctx.state.clone(),
                jobs: ctx.jobs.clone(),
                actor: ctx.actor.clone(),
                mutations_allowed: ctx.mutations_allowed,
                transport: ctx.transport,
                call_id: Some(ctx.call_id.as_ref()
                    .map(|prefix| format!("{prefix}:{}", id))
                    .unwrap_or_else(|| id.to_string())),
                engine_status: ctx.engine_status.clone(),
                route_state: ctx.route_state.clone(),
            };
            match dispatch_tool(&invocation_ctx, name, args).await {
                Ok(out) => JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: Some(json!({
                        "content": out.content,
                        "isError": out.is_error,
                    })),
                    error: None,
                },
                Err(e) => JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id,
                    result: None,
                    error: Some(json!({
                        "code": -32603,
                        "message": format!("Tool execution error: {e}")
                    })),
                },
            }
        }
        _ => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(json!({
                "code": -32601,
                "message": format!("Method not found: {method}")
            })),
        },
    }
}

