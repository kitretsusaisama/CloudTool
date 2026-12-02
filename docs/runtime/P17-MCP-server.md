# P17 — MCP server implementation and release status

**Assessment date:** 2026-11-24  
**Phase:** P17 / F21 — MCP server  
**Test family:** T19  
**Overall state:** Source implementation increment delivered; **not production accepted**.

## Delivered source changes

- Added a shared registry of 19 agent tools used by the stdio and daemon transport paths.
- Added bounded JSON Schema argument validation before RBAC and handler execution. Tool schemas reject unknown properties.
- Enforced role/token-scope intersection and rejected token scopes that widen the user's role.
- Added app ownership checks, app-scoped job visibility, opaque checkpoint redaction, upstream-failure sanitization, and bounded log output.
- Kept mutation handling behind the independent mutation switch, explicit `confirm: true`, and target-scoped idempotency.
- Corrected job cancellation reporting: queued work can become cancelled immediately; leased/running work reports a cancellation request until the worker observes it.
- Corrected reconcile reporting to compare durable generation state and the live route set. Nginx readback parses observations from the generated live config.
- Hardened the legacy HTTP endpoint with bearer-token-bound sessions, exact Origin allow-list checks, parsed Host authority validation, body/session bounds, and protocol-version header checks after initialization.
- Added registry snapshot, conformance tests, operator documentation, OpenAPI protocol metadata, and static CI checks.

## Verification executed

| Check | Result | Scope |
|---|---:|---|
| P12 static verifier | 55/55 PASS | Source contracts |
| P12 SQLite verifier | 5/5 PASS | Migration and credential/audit exercises |
| P13 static qualification | PASS | Metrics inventory, benchmark/release gates and source checks |
| P14 static qualification | 57/57 PASS | Deployment progress, error contracts, CI wiring, source checks |
| P16 static contract | 38/38 PASS | Logs/exec source contracts and security checks |
| P17 static contract | 55/55 PASS | Registry, schemas, RBAC, tenant checks, transport boundary, docs and CI wiring |
| OpenAPI JSON | PASS | Valid JSON parse |

The verifier commands are in `scripts/verify-runtime-p12-static.py`, `scripts/verify-runtime-p12-sqlite.py`, `scripts/verify-runtime-p13-static.py`, `scripts/verify-runtime-p14-static.py`, `scripts/verify-runtime-p16-static.py`, and `scripts/verify-runtime-p17-static.py`.

## Release blockers — must remain visible

1. **Current MCP protocol compatibility:** the server still implements a custom legacy `2025-03-26` transport and has no official `rmcp` dependency. The current MCP `2026-07-28` revision changes the HTTP lifecycle and per-request metadata/routing contract. Migrate to the official Rust SDK/current protocol and qualify using a real MCP client/Inspector before calling the transport conformant.
2. **Backup mutation capability:** `sovereign_backup_create` fails closed with `unsupported` because no durable `backup.create` worker handler is registered. It deliberately does not enqueue a permanently unclaimable job. Implement and register the durable worker or remove this tool from the public registry until then.
3. **Rust build and live qualification:** `cargo`, `rustc`, and `rustfmt` are not installed in this implementation environment. No locked workspace compile, Rust unit/integration tests, formatting, Clippy, live daemon HTTP test, MCP Inspector test, Docker-backed end-to-end flow, or token-revocation-in-session test was executed.

## Acceptance statement

P17 has useful source-level implementation and regression coverage, but the requested end-to-end production acceptance is **not achieved**. Do not mark G4/T19 complete and do not describe the server as current-spec MCP compliant until all three release blockers have evidence. The current operator guide is `docs/mcp.md`; the phase plan records the status in section 10 of `docs/plans/features/17-mcp-server.md`.
