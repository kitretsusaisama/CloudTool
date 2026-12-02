# P11.25a / P11.25b — Step identity and worker deployment primitives

**Increment:** Slices 21–22  
**Date:** 2026-11-22  
**Status:** P11.25a identity substrate and P11.25b worker handlers implemented; static/SQLite verification complete; Rust qualification pending.  
**Production status:** Not production-qualified. The control plane still does not dispatch remote deployment steps.

## Purpose

P11 deployment needs multiple ordered agent operations under one job attempt: image pull, container create, start, health verification, and potentially compensation. The previous durable command natural key `(job_id, fencing_token)` permitted only one command in a fencing epoch. P11.25a adds a workflow-step dimension without changing historical command identities.

## Implemented

1. `AgentCommand` now carries a `step_key`. Valid keys are 1–64 lowercase ASCII characters, begin and end with an alphanumeric character, and otherwise contain only `.`, `_`, and `-`.
2. `derive_step_command_id(job, fence, step)` derives deterministic UUIDv5 identities for new steps. The `legacy` namespace delegates to the original `derive_command_id(job, fence)` function to preserve deployed command IDs.
3. Migration `0051_agent_command_step_key.sql` rebuilds the table with uniqueness on `(job_id, fencing_token, step_key)`, carries every existing row forward with `step_key='legacy'`, and preserves delivery lease/count fields and indexes.
4. SQLite enqueue validates the supplied deterministic identity and treats the step payload as immutable. Re-enqueueing the same tuple is idempotent; changing server, command kind, or parameter JSON for that tuple returns a conflict.
5. `RemoteAgentCommandHandler::new_with_step_key` lets the workflow-step identifier differ from the command kind. The existing constructor retains the command-kind-as-step-key behavior for compatibility with current one-command operations. Invalid configured step keys fail permanently before command persistence.
6. Local agent markers persist command ID, fencing token, step key, command kind and SHA-256 over the exact `params_json` bytes. Redelivery checks the identity metadata before refusing to replay a previously marked effect. Recovery checks the authoritative remote command's ID, step key, kind and parameter digest before replaying an acknowledgement.

## Validation evidence

| Gate | Result |
|---|---|
| P09 static source invariants | 49 passed |
| P10 static source invariants | 51 passed |
| P11 core static invariants | 113 passed |
| P11 deployment-saga contracts | 25 passed |
| P11 remote-upstream contracts | 73 passed |
| P11 proxy-ownership contracts | 35 passed |
| P11.24 runtime-observation contracts | 16 passed |
| P11.25a step-command contracts | 15 passed |
| P11.25b worker-deploy contracts | 27 passed |
| P11 SQLite migration and failure-boundary exercises | Passed |
| P11.25 migration compatibility exercises | Passed |
| Python verifier bytecode compilation | Passed |
| Rust formatting / compilation / unit and integration tests / Clippy | Not run: `cargo`, `rustc`, and `rustfmt` are absent |

The complete `scripts/verify-runtime-p11.sh` gate runs all available static and SQLite stages, then exits at its explicit Rust-toolchain prerequisite with `cargo is required`. The captured validation log records that exit. Static source contracts and SQLite exercises are not substitutes for Rust qualification.

## Safety and compatibility properties

- Historical command IDs do not change. Old rows and old serialized `AgentCommand` payloads map to the `legacy` namespace.
- Two different step keys may coexist under the same job/fencing token, but the same key cannot be rebound to different immutable parameters.
- Changing the job fence changes the command identity.
- A local execution marker does not authorize replay. In-flight restart outcomes remain ambiguous; recovery only reconciles the acknowledgement after checking the remote command's identity.
- This increment does not introduce a deploy command handler or authorize external runtime side effects.

## P11.25b worker deployment primitives

P11.25b adds four typed worker command kinds: `deploy.image_pull`, `deploy.container_create`, `deploy.container_start`, and `deploy.health_verify`. Each command uses strict parameter schemas, validates the canonical deployment-spec digest, and binds the spec server and fence to the authenticated agent-command envelope. Image pull requires a repository-qualified SHA-256 digest and refuses repository changes or a changed explicitly pinned digest.

Container creation derives the canonical app/deployment name, uses an ephemeral loopback host binding, applies reserved ownership labels, rejects foreign or unsafe pre-existing containers, and reads back the exact ID/image/name/labels/state/binding after creation. Repeated create commands can adopt the exact already-created or already-running container without issuing another create. Start only acts on a `created` container and verifies exact ID, running state, host binding and restart count after the call. Health verification uses the spec's bounded timeout/path, checks the exact running container before and after the probe, and refuses a health receipt if identity, restart count or binding changes. Runtime operations have independent deadlines; timeouts on mutating calls are ambiguous and require inspection before retry.

These are worker-side primitives, **not** a completed deploy workflow. The control plane still parks `deploy.remote` and never dispatches them. Their receipts are command results, not yet durable saga-step evidence: control-plane sequencing, persistence and reinspection after a lost acknowledgement, caller-approved resource limits, compensation semantics and live two-host qualification remain required.

## Remaining work before full P11 completion

P11.25 remains incomplete. The next work is the durable control-plane step dispatcher: create one immutable command per named step under the job fence, persist and validate the exact result receipt before advancing the saga, and reconcile ambiguous outcomes by inspecting the exact host/container identity rather than blindly replaying side effects. Add an authoritative runtime resource profile to the deployment contract and enforce it at the agent. Then implement agent-side mTLS gateway and proxy prepare/commit/readback, traffic promotion, verified rollback/compensation, crash/network-partition recovery, decommissioning, operational limits and live Linux multi-host G3 acceptance.

After the worker executor, P11 still requires fleet identity/certificate lifecycle, agent-side authenticated gateway, Caddy/Nginx remote prepare/commit/readback, deployment promotion, effect-verified rollback/compensation, crash/network-partition recovery, drain/decommission, rate/quota controls, and live Linux multi-host G3 acceptance.

**Verdict:** P11.25a/b provides the command identity foundation and isolated worker-side deployment primitives. It is not an orchestrated remote deployment feature and does not make P11 production-ready.
