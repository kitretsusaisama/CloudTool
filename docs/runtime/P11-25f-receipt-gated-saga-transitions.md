# P11.25f — Receipt-gated deployment saga transitions

**Slice:** 26  
**Date:** 2026-11-22  
**Status:** Source implementation and SQLite/static qualification complete; Rust qualification pending.  
**Activation:** `deploy.remote` remains parked before external effects.

## Problem

P11.25d persisted append-only receipts for acknowledged agent steps, but the
saga transition API did not yet require those receipts before recording the
corresponding external effect phases. A caller could attempt to advance a saga
by supplying phase fields alone. That made the receipt ledger useful for audit,
but not yet an authorization boundary for saga state.

## Implementation

1. `advance_remote_deployment_saga` now reads the canonical receipt in the same
   SQLite write transaction as the phase compare-and-set and event append.
2. Before any phase update, the storage transaction reserves the SQLite
   writer and requires the deployment's current job ID, exact job fence,
   `running`/`inspecting` state and unexpired lease. The same rule is enforced
   by a database trigger. A valid old receipt can be reused by a new attempt,
   but the old attempt cannot advance saga state.
3. `ImageResolved` and `ImagePulled` require the `deploy.image_pull` receipt;
   `ContainerCreated`, `ContainerStarted`, and `HealthVerified` require their
   respective exact worker step receipts.
4. Receipt checks bind app, deployment, server, immutable deployment fence,
   specification digest, canonical operation kind and canonical step key.
5. Result validation binds the receipt to the exact pinned repository/digest,
   container ID/name/host port/image, start result, or bounded health result.
   Health evidence cannot claim a different latency or health path from the
   worker result.
6. Migration `0053_remote_deployment_receipt_phase_guard.sql` independently
   enforces effect-phase receipt matching for direct SQL callers and rejects
   noncanonical receipt step keys. The existing `(deployment_id, step_key)`
   primary key supplies one receipt per canonical operation kind. No
   migration-time deduplication or rewrite of historical receipt rows is
   attempted.
7. Rust integration regression tests prove that a caller
   supplied image digest cannot advance `ImageResolved` without an
   acknowledged worker receipt.
8. SQLite adversarial exercises cover missing receipts, wrong digest, create
   without receipt, exact create/start identity, wrong health latency, valid
   health evidence, noncanonical step keys, cross-attempt receipt reuse,
   command-step mismatch, expired lease, and append-only receipt retention.

## Invariants established

- An effect phase cannot be advanced using caller-supplied fields alone.
- The receipt must be for the same immutable deployment identity and current
  spec digest.
- One canonical logical operation kind maps to one receipt key per deployment.
- A receipt is accepted only when backed by an acknowledged command, matching
  job attempt, current live lease and exact result.
- Retried attempts may reuse the first matching semantic receipt but cannot
  rewrite its provenance or result.
- Compensation/operator-hold paths do not require a success receipt because
  they are valid responses to failed or ambiguous external effects; they still
  require the current live orchestration-job lease to advance the saga.

## Validation

- P09 static invariants: 49.
- P10 static invariants: 51.
- P11 baseline static invariants: 113.
- P11 deployment-saga source invariants: 25, including receipt-gated phase
  checks and the deliberate absence of deployment command dispatch.
- Deployment identity/receipt SQLite exercise: all cases passed.
- P11 deployment-saga SQLite migration/failure-boundary exercise: passed.
- Python and shell syntax checks: passed where run.
- Full P11 static/SQLite gate: passed through the explicit Rust toolchain
  prerequisite.

The environment has no `cargo`, `rustc`, or `rustfmt`. Therefore Rust
formatting, compilation, unit/integration tests and Clippy are **not verified**.
No live agent, Docker/Podman engine, registry, mTLS exchange, Caddy/Nginx
activation, external probe, rollback or multi-host G3 test was run.

## Remaining work

P11.25f does not implement the dispatcher and does not enable remote execution.
The `RemoteDeployHandler` deliberately remains fail-closed before external
effects. Remaining blockers include trusted image attestation, encrypted
secret transfer, host-mount authorization, fleet identity/rotation/revocation,
agent-side mTLS gateway, proxy prepare/commit/readback, external reachability,
verified compensation/rollback, crash-safe distributed recovery, drain and
decommission, rate limits/quotas, and full Rust/Linux G3 qualification.

**Verdict:** P11.25f closes the receipt-to-saga authorization gap at the
storage and SQLite database layers. It is not an end-to-end deployment or
production acceptance milestone.
