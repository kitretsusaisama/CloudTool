# P11.25d — Immutable deployment identity and durable step receipts

**Slice:** 24  
**Scope:** separate deployment identity from job-attempt ownership and persist exact acknowledged worker effects  
**Status:** implemented at source/SQLite-contract level; Rust qualification and command orchestration remain pending

## Problem

The deployment specification previously overloaded one `fencing_token` for two different lifetimes:

- the deployment's runtime ownership identity, which must remain stable across retries; and
- the control-plane job lease fence, which advances when an attempt is reclaimed.

Binding both to one value prevents a later legitimate attempt from recognizing the exact container created by an earlier attempt. Conversely, accepting stale job work merely because the deployment identity is stable would permit a prior attempt to produce new effects.

A second gap existed after an agent acknowledged a worker command: the command row was durable, but there was no immutable deployment-step receipt tying the acknowledgement to the exact logical step, immutable specification, server and current live job lease.

## Identity model

Schema-v2 `RemoteDeploySpec` now carries `deployment_fence`, an immutable positive identity value. Its legacy `fencing_token` field is zero and omitted from canonical JSON. Schema-v1 specs remain readable and map their historical `fencing_token` to the legacy deployment identity value.

The saga row stores two independent values:

- `deployment_fence`: immutable for the deployment lifetime and included in worker receipts and container ownership labels;
- `fencing_token`: mutable, monotonic job-owner fence used by the control-plane saga and current attempt.

The agent command envelope continues to carry its job-attempt fencing token. For schema v2, the agent validates a positive command fence and exact authenticated server identity but does not require the attempt fence to equal the immutable deployment fence. Schema-v1 compatibility retains the old equality rule.

Migration 0052 backfills pre-existing rows from their original saga `fencing_token` before installing the immutability trigger. The migration temporarily replaces the transition guard for this one-time column backfill and restores the exact transition predicate afterward. Because SQLite appends the new column to the physical row layout, every SQLx saga/receipt reader uses an explicit projection ordered to the corresponding Rust `FromRow` model; wildcard projections are prohibited for these records.

## Durable step receipts

`remote_deployment_step_receipt` permits one append-only receipt per `(deployment_id, step_key)`. Each row binds:

- app, deployment and server identity;
- immutable deployment fence and canonical specification SHA-256;
- workflow step key and typed command kind;
- canonical command-parameter SHA-256;
- first accepted command ID, job ID and job-attempt fence;
- bounded result JSON, result SHA-256 and record timestamp.

The storage transaction first reserves SQLite's writer and verifies that the job is still `running` or `inspecting`, has the exact current fencing token, and has an unexpired lease. It verifies the deployment row points to that job, that the saga identity matches, and that the exact command is acknowledged for the same server, job, fence, step key and kind with matching parameters and result.

A database trigger independently rejects receipt inserts unless the referenced job still owns a live lease, the deployment is attached to that job, and the exact command is acknowledged for the same server/job/fence/step/kind. Receipt rows cannot be updated or deleted.

On a reclaimed attempt, a new command ID may be generated for the same logical step. If the specification, server, deployment fence, step key, kind, parameter digest and result are identical, the storage layer reuses the first immutable receipt. A changed semantic identity or result is a conflict and must not be treated as success.

## Worker and handler behavior

The generic remote command handler now has the receipt persistence/readback path for the four deployment command kinds. It checks for an existing receipt before enqueue, and after an acknowledged result it persists the receipt before returning success. The inspection path first checks the durable receipt and otherwise only settles the exact attempt's command; pending or dispatched commands remain ambiguous and are not replayed.

This is plumbing, not yet live deployment orchestration. The `deploy.remote` saga handler remains fail-closed and parks before external effects. The deployment worker command kinds are not connected into the deployment saga's step progression in this slice.

## Validation and limits

The P11.25d SQLite verifier exercises:

- legacy-v1 fence backfill and immutability;
- distinct deployment and job-attempt fences;
- acknowledged-command, exact-step, job-link and live-lease constraints;
- semantic receipt reuse across a reclaimed attempt;
- rejection of wrong-step and expired-lease receipts;
- append-only receipt retention;
- all three saga and both receipt readers use explicit, model-ordered SQL projections after the additive migration.

Source contracts additionally inspect command-step equality and semantic conflict checks. These are not Rust compile, unit, SQLx runtime, live agent, Docker/Podman, proxy, rollback, or G3 evidence. The environment has no `cargo`, `rustc` or `rustfmt`; those checks remain unrun.

P11 remains incomplete. The control-plane saga still does not enqueue these deployment steps, and P11.26–P11.34 remain outstanding in the end-to-end completion plan.
