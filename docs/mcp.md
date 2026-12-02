# Sovereign MCP server

Status: **implemented legacy MCP 2025-03-26 transport; not current-spec production qualified**.

This document describes the implementation present in this repository. Do not infer support for newer MCP revisions from the endpoint name.

## Compatibility warning

The Rust crate currently implements a hand-written JSON-RPC/Streamable HTTP transport for protocol revision `2025-03-26`. It does **not** use the official `rmcp` SDK. The current MCP specification published on 2026-07-28 changes the HTTP lifecycle: it removes the initialize/session handshake and standalone GET/DELETE session lifecycle, uses stateless POST requests, carries protocol/client metadata in each request `_meta`, requires `Mcp-Method` and `Mcp-Name` routing headers, and introduces `server/discover`. Therefore this server is **not conformant to the 2026-07-28 specification**. A migration to the compatible official Rust SDK and an Inspector/client conformance run are release blockers, not optional cleanup.

References:

- [MCP Streamable HTTP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports)
- [Official Rust SDK (`rmcp`)](https://github.com/modelcontextprotocol/rust-sdk) — the current 3.x SDK line documents stable `2026-07-28` support.

## Transports and startup

### Local stdio

```bash
sovereign mcp serve --stdio
```

The process reads one JSON-RPC message per line from stdin and writes only JSON-RPC responses to stdout. Diagnostics are emitted through tracing. The effective actor defaults to `operator`; supply `--actor` to use another valid actor string. Mutations are disabled unless explicitly enabled:

```bash
sovereign mcp serve --stdio --allow-mutations
```

`--allow-mutations` is an independent kill switch, not an authorization grant. RBAC and `confirm: true` are still required for every mutating tool.

### Daemon HTTP (legacy 2025-03-26 lifecycle)

The daemon mounts `POST`, `GET`, and `DELETE /mcp` on its existing listener. Every request requires a valid bearer token. The route validates `Host` before token authentication. By default only loopback Host authorities are accepted; public hosts must be listed in `SOVEREIGN_MCP_ALLOWED_HOSTS` (comma-separated exact hostnames/authorities). Browser `Origin` values are denied unless listed exactly in `SOVEREIGN_MCP_ALLOWED_ORIGINS`; an empty list means no browser origins are allowed.

The current legacy implementation has a 64 KiB POST body limit, at most 64 active sessions, 30-minute session idle expiry, and 15-second SSE keep-alives. A session is bound to a hash of the bearer token; raw bearer tokens are not stored in the session map. Tokens are authenticated again on each request, so revocation takes effect on the next request. Post-initialize requests require the negotiated `MCP-Protocol-Version` header.

Mutations are enabled on the daemon only when `SOVEREIGN_MCP_MUTATIONS=1`. The authenticated user's role and token scopes are checked independently for each tool.

Example initialize request for the legacy transport:

```http
POST /mcp HTTP/1.1
Host: localhost:8787
Authorization: Bearer <token>
Content-Type: application/json
Accept: application/json, text/event-stream

{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"example-client","version":"1.0"}}}
```

The response includes `Mcp-Session-Id`; the client must send `notifications/initialized` before using tools and include the session ID and `MCP-Protocol-Version: 2025-03-26` on later requests. The session model is retained only for the declared legacy compatibility target.

## Tool security contract

- A single static registry backs `tools/list` and `tools/call` on both transports.
- Every schema is an object schema with `additionalProperties: false`. The dispatcher validates required fields, primitive types, enum/range/length constraints supported by the local schema validator, and bounded nesting before authorization or handler execution.
- Each tool maps to a specific RBAC `Action`. Token scopes narrow the assigned role; they never add permissions outside it.
- Mutations require the daemon/CLI mutation switch **and** `confirm: true`.
- Mutations use a target-scoped key derived from the explicit `idempotency_key` or JSON-RPC request ID. A caller-supplied key must be reused only for retries of the same intended operation.
- App-owned data is checked against the authenticated actor's app access. Global jobs and global backup listing require an Owner/Admin/operator/system actor.
- Secret tools return key names only. Job checkpoints are represented by availability plus a redaction marker. Failure-report upstream details are redacted. Logs flow through the P16 redaction use case and are bounded to 1,000 lines.
- Typed storage/internal errors are reduced to a generic failure message. Tool names in metrics are restricted to the registry; application names, arguments, and secret values are not metric labels.

## Tool catalogue and examples

The registry currently exposes 19 tools. All examples below show the `arguments` object for `tools/call`; the result is returned as text content containing JSON unless stated otherwise. IDs and values are illustrative.

| Tool | Arguments example | Result shape / notes |
|---|---|---|
| `sovereign_status` | `{}` | `{"readiness":"unknown","apps_count":3,"oldest_queued_job_in_recent_sample":null,"jobs_sampled_limit":100,"servers_count":null}`; readiness is `unknown` when no live engine handle is attached. |
| `sovereign_app_list` | `{"include_previews":false}` | Array of visible apps with `id`, `name`, `env`, `deploy_mode`, `domains`, and optional `current_deployment`. |
| `sovereign_app_show` | `{"app":"api"}` | One app with domains and current deployment; app name or UUID accepted. |
| `sovereign_deployment_list` | `{"app":"api","limit":20}` | Array of deployment summaries; `limit` is optional and constrained to 1–100. |
| `sovereign_deployment_show` | `{"deployment_id":"00000000-0000-4000-8000-000000000001"}` | Deployment state and a shaped failure report; upstream detail is redacted. |
| `sovereign_job_list` | `{"limit":20}` | Array of visible jobs with ID, kind, state, target scope, and creation time. Global jobs are restricted to global operators. |
| `sovereign_job_show` | `{"job_id":"00000000-0000-4000-8000-000000000002"}` | Job metadata; checkpoint data is never returned, only `{ "available": true|false, "details": "redacted" }`. |
| `sovereign_logs_tail` | `{"app":"api","tail":100}` | `{ "app": "api", "lines": [...], "truncated": false }`; tail is 1–1,000 lines and passes through the redacted logs use case. |
| `sovereign_reconcile_status` | `{}` | Reports `unavailable`, `uninitialized`, `in_sync`, or `drift`; `in_sync` requires both the durable applied generation and exact live route host/upstream/timeout/rate-limit set to match. |
| `sovereign_backup_list` | `{}` | Array of visible backup metadata; backup paths and internal errors are not exposed. |
| `sovereign_preview_list` | `{"app":"api"}` | Array of previews for the named app including ID, PR number, URL, and status. |
| `sovereign_secret_list` | `{"app":"api"}` | `{ "keys": ["DATABASE_URL", "REDIS_URL"] }`; values are never returned. |
| `sovereign_server_list` | `{}` | Array of server hostname, role, status, and join time; requires `ServerList`. |
| `sovereign_deploy` | `{"app":"api","image_ref":"ghcr.io/acme/api:v42","confirm":true,"idempotency_key":"deploy-api-v42"}` | Queues deploy and returns `job_id`, `status`, and app. Requires `AppDeploy`, mutation switch, and confirmation. |
| `sovereign_rollback` | `{"app":"api","to":"<deployment-id-or-revision>","confirm":true}` | Queues rollback and returns job metadata. `to` is optional. |
| `sovereign_job_cancel` | `{"job_id":"00000000-0000-4000-8000-000000000002","confirm":true}` | Reports both `state` and `cancel_requested`; queued work may transition immediately to `cancelled`, while leased work remains in its current state until the worker observes the request. |
| `sovereign_preview_create` | `{"app":"api","pr_number":42,"confirm":true}` | Queues `preview.up` and returns the job ID. |
| `sovereign_preview_destroy` | `{"preview_id":"00000000-0000-4000-8000-000000000003","confirm":true}` | Queues `preview.down` after checking access to the preview's parent app. |
| `sovereign_backup_create` | `{"app":"api","confirm":true}` | Currently returns `unsupported`: there is no registered durable `backup.create` worker. It does **not** enqueue a job. This is a known incomplete P17 capability. |

### Example tool call

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "tools/call",
  "params": {
    "name": "sovereign_app_show",
    "arguments": { "app": "api" }
  }
}
```

A successful response has the MCP tool-result envelope:

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "result": {
    "content": [{ "type": "text", "text": "{\"id\":\"...\",\"name\":\"api\",\"domains\":[]}" }],
    "isError": false
  }
}
```

## Explicitly excluded tools

These names must not appear in `tools/list`: `sovereign_exec`, `secret_set`, `service_restart`, `server_remove`, and `update_apply`. Remote command execution, credential mutation, service restart, server removal, and update application remain outside the MCP agent tool surface.

## Conformance and qualification status

The checked-in conformance tests cover the registry snapshot, closed schemas, protocol handshake, tool listing, invalid arguments, mutation kill switch, explicit confirmation, readonly RBAC, readiness honesty, idempotency key scoping, and redacted job output. The daemon contains Host/Origin and token/session-boundary checks.

**Not yet verified in this delivery:** Rust compilation/tests, rustfmt/clippy, a live daemon/client handshake, revocation during an active session, browser-origin rejection over a real listener, Docker-backed log/deploy behavior, and Inspector conformance. The available execution environment has no Rust toolchain.

**Release blockers:**

1. Replace the custom legacy `2025-03-26` transport with the official Rust SDK and qualify against the current `2026-07-28` MCP lifecycle.
2. Implement/register the durable `backup.create` worker or remove the tool from the exposed registry until it exists.
3. Run the complete locked workspace build/test/clippy/format checks and live transport conformance in CI or a Rust-enabled environment.
