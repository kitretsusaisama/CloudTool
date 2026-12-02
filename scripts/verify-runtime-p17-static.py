#!/usr/bin/env python3
"""Static contract checks for the P17 MCP increment.

This is intentionally not a substitute for cargo check/test, HTTP integration,
or MCP client conformance. It verifies security-sensitive source contracts
that should remain reviewable in the repository's normal CI pipeline.
"""
from __future__ import annotations

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
checks: list[str] = []


def read(path: str) -> str:
    target = ROOT / path
    if not target.is_file():
        raise AssertionError(f"missing required file: {path}")
    return target.read_text(encoding="utf-8")


def require(condition: bool, description: str) -> None:
    if not condition:
        raise AssertionError(description)
    checks.append(description)


def ordered(source: str, needles: list[str], description: str) -> None:
    positions = [source.find(needle) for needle in needles]
    require(all(pos >= 0 for pos in positions) and positions == sorted(positions), description)


mcp_lib = read("crates/sovereign-mcp/src/lib.rs")
stdio = read("crates/sovereign-mcp/src/stdio.rs")
tools = read("crates/sovereign-mcp/src/tools.rs")
nginx_proxy = read("crates/sovereign-proxy-nginx/src/lib.rs")
daemon = read("crates/sovereign/src/daemon.rs")
rbac = read("crates/sovereign-core/src/rbac.rs")
token_cmd = read("crates/sovereign/src/commands_token.rs")
conformance = read("crates/sovereign-mcp/tests/conformance.rs")
ci = read(".github/workflows/ci.yml")
openapi = json.loads(read("crates/sovereign/openapi.json"))
doc = read("docs/mcp.md")
llms = read("crates/sovereign/llms.txt")

# Registry and public tool contract.
names = re.findall(r'ToolDef\s*\{\s*name:\s*"([^"]+)"', tools)
snapshot = json.loads(read("crates/sovereign-mcp/tools.snapshot.json"))
require(len(names) == 19, "registry contains exactly 19 declared tools")
require(names == snapshot, "registry names exactly match reviewed snapshot order")
require(all(name.startswith("sovereign_") and re.fullmatch(r"[a-z0-9_]+", name) for name in names), "all tool names are namespaced snake_case")
require(all(f'name: "{name}"' in tools for name in names), "every snapshot tool has a source definition")
for forbidden in ("sovereign_exec", "secret_set", "service_restart", "server_remove", "update_apply"):
    require(forbidden not in snapshot, f"excluded agent capability remains absent: {forbidden}")
require(tools.count('"additionalProperties": false') == len(names), "every MCP tool schema rejects additional properties")
require("validate_schema_value(&def.input_schema, &args" in mcp_lib, "shared dispatcher validates tool schemas before handlers")
ordered(mcp_lib, [
    "validate_schema_value(&def.input_schema, &args",
    "rbac::check(&ctx.actor, def.action)",
    "def.mutating && !ctx.mutations_allowed",
    "args.get(\"confirm\")",
    "(def.handler)(ctx, args).await",
], "dispatcher order is schema -> RBAC -> mutation kill switch -> confirmation -> handler")
require("additionalProperties" in mcp_lib and "unknown property" in mcp_lib, "schema validator enforces closed object properties")
require("internal operation failed" in mcp_lib and "AppError::Storage(_) | AppError::Internal(_)" in mcp_lib, "opaque storage/internal error details are sanitized")
require("internal_and_storage_errors_do_not_leak_details_to_tool_clients" in mcp_lib, "storage/internal error redaction has a regression test")

# Token scope rule (M1).
require("validate_scopes_within_role" in rbac and "role_actions.intersection(scopes)" in rbac, "token scopes intersect role permissions and cannot widen them")
require('"scope_exceeds_role"' in token_cmd, "token creation returns stable scope-exceeds-role code")
require("token_scope_subset_validation_accepts_narrowing_and_rejects_widening" in rbac, "role-scope narrowing/widening has a regression test")

# Per-tool ownership and data-minimization guardrails.
require("fn check_app_access" in tools and "rbac::check_app_access(&ctx.actor, &app.owner)" in tools, "app-owned tools share tenant ownership enforcement")
require("async fn can_read_job" in tools and "can_read_job(ctx, &job).await?" in tools, "job visibility is filtered by app ownership")
require("oldest_queued_job_in_recent_sample" in tools and "jobs_sampled_limit" in tools, "status labels the oldest queued job as a bounded recent sample")
require('"cancel_requested": state != JobState::Cancelled' in tools and '"cancelled": state == JobState::Cancelled' in tools, "job cancellation distinguishes pending request from terminal cancellation")
require("job_cancel_distinguishes_immediate_cancel_from_requested_cancellation" in conformance, "job cancellation has running/queued state regression coverage")
require('"checkpoint": { "available": j.progress().is_some(), "details": "redacted" }' in tools, "job-show never exposes raw checkpoint payload")
require('"upstream": null' in tools and '"upstream_redacted": report.upstream.is_some()' in tools, "failure report suppresses upstream internals")
require('"keys": keys' in tools, "secret listing returns key names only")
require('"truncated": truncated' in tools and '"tail": { "type": "integer", "minimum": 1, "maximum": 1000 }' in tools, "logs tool is explicitly bounded and reports truncation")
require('"state": "unavailable"' in tools, "missing proxy inspection is reported as unavailable rather than in-sync")
require("live_routes_match_desired" in tools and "exact_live_route_snapshot" in tools, "reconcile status compares the complete live route snapshot against desired state")
require("parse_nginx_routes(&config.body)" in nginx_proxy, "Nginx inspect returns observations parsed from live config, not desired-route records")
require("backup.create has no registered durable worker" in tools, "backup-create does not queue a permanently unclaimable job")
require("backup_create_fails_closed_without_a_registered_worker" in conformance, "unimplemented backup worker has a no-job regression test")

# Stdio request path and per-request idempotency identity.
require("request id is required" in stdio, "stdio rejects non-notification requests without JSON-RPC IDs")
require("format!(\"{prefix}:{}\", id)" in stdio and "unwrap_or_else(|| id.to_string())" in stdio, "stdio derives idempotency identity from each request ID")
require("validate_tool_arguments(name, &args)" in stdio, "stdio validates tool args before dispatch")

# Legacy Streamable HTTP trust boundary.
require("async fn authenticate_mcp" in daemon, "daemon has dedicated MCP authentication middleware")
require("SOVEREIGN_MCP_ALLOWED_ORIGINS" in daemon and "forbidden origin" in daemon, "browser Origins use exact explicit allow-list")
require("SOVEREIGN_MCP_ALLOWED_HOSTS" in daemon and "fn mcp_host_allowed" in daemon, "Host validation has explicit public-host allow-list")
require("authority.parse::<std::net::Ipv6Addr>()" in daemon or "ipv6.parse::<std::net::Ipv6Addr>()" in daemon, "IPv6 Host authority is structurally validated")
require("[::1]:not-a-port" in daemon and "host_validation_accepts_only_well_formed_loopback_authorities_by_default" in daemon, "malformed Host authority cases are covered by tests")
require("token_fingerprint: sovereign_auth::token::hash_token(raw)" in daemon or "token_fingerprint,\n    });" in daemon, "HTTP session binding uses a token fingerprint rather than a raw token")
require("MCP_MAX_SESSIONS: usize = 64" in daemon and "MCP_SESSION_IDLE" in daemon, "legacy HTTP sessions are bounded and expire idle sessions")
require("session.token_fingerprint != auth.token_fingerprint" in daemon, "legacy sessions are bound to the authenticating bearer token")
require("mcp_protocol_header_matches" in daemon and "post_initialize_protocol_version_header_is_mandatory_and_exact" in daemon, "legacy post-initialize requests require exact negotiated protocol metadata")
require("req_body.id.is_none() && !is_notification" in daemon, "HTTP rejects ID-less non-notification requests")
require("64 * 1024" in daemon, "legacy MCP POST body is bounded to 64 KiB")
require('metrics::counter!("sovereign_mcp_tool_calls_total"' in daemon, "tool telemetry uses a fixed metric family")
require('"tool" => tool_name' in daemon and '"outcome" => outcome' in daemon, "tool telemetry uses bounded tool/outcome labels")

# Docs and automated qualification hook.
require("docs/mcp.md" in llms, "llms.txt links the MCP operator guide")
require(openapi.get("x-protocol-endpoints", [{}])[0].get("path") == "/mcp" and openapi["x-protocol-endpoints"][0].get("openapi_operation") is False, "OpenAPI records /mcp as a protocol endpoint, not a REST operation")
require("2026-07-28" in doc and "not conformant" in doc, "operator docs state the current-spec compatibility gap")
require("19" in doc and all(f"`{name}`" in doc for name in names), "operator guide documents all 19 tools")
require("backup.create" in doc and "**not** enqueue" in doc, "operator guide discloses unsupported backup worker")
require("verify-runtime-p17-static.py" in ci, "P17 static qualification is wired into CI")
require("cargo test --workspace --locked" in ci and "cargo clippy --workspace" in ci, "CI includes full Rust test and lint gates")

# Deliberately visible incomplete dependencies: do not turn these into PASS claims.
crate_manifest = read("crates/sovereign-mcp/Cargo.toml")
lock = read("Cargo.lock")
pending = []
if 'rmcp' not in crate_manifest and '\nname = "rmcp"\n' not in lock:
    pending.append("official rmcp SDK migration and current 2026-07-28 Streamable HTTP conformance")
if "backup.create has no registered durable worker" in tools:
    pending.append("durable backup.create worker integration")
pending.append("Rust build/test/fmt/clippy and live MCP Inspector qualification (requires Rust toolchain and running daemon)")

print(f"P17 static checks: {len(checks)}/{len(checks)} PASS")
for item in checks:
    print(f"PASS  {item}")
print("PENDING release gates:")
for item in pending:
    print(f"PENDING  {item}")
